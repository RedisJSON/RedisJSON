/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! RDB auxiliary data for schema definitions and prefix bindings across all databases.

use super::{HasSchemaRegistry, SchemaRegistry, SchemaValue, ValidationPolicy};
use redis_module::{raw, RedisLockIndicator, Status};
use std::ffi::c_int;

// First RedisJSON encoding that can contain schema AUX records.
const SCHEMA_MIN_ENCVER: c_int = 5;
const FORMAT_VERSION: u64 = 1;

// SAFETY: Redis runs AUX callbacks under its lock or in the isolated save child.
struct AuxLock;
unsafe impl RedisLockIndicator for AuxLock {}

pub(crate) unsafe extern "C" fn save<V: HasSchemaRegistry>(io: *mut raw::RedisModuleIO, _: c_int) {
    V::schema_registry().lock(&AuxLock).save_rdb(io);
}

pub(crate) unsafe extern "C" fn load<V: HasSchemaRegistry>(
    io: *mut raw::RedisModuleIO,
    encver: c_int,
    _: c_int,
) -> c_int {
    if !(SCHEMA_MIN_ENCVER..=crate::REDIS_JSON_TYPE_VERSION).contains(&encver) {
        return Status::Err as c_int;
    }
    // Publish only after every schema has compiled and all bindings are restored.
    let Some(registry) = SchemaRegistry::<V>::load_rdb(io) else {
        return Status::Err as c_int;
    };
    *V::schema_registry().lock(&AuxLock) = registry;
    Status::Ok as c_int
}

impl<V: SchemaValue> SchemaRegistry<V> {
    pub(crate) fn save_rdb(&self, io: *mut raw::RedisModuleIO) {
        let databases = self.databases();
        // aux_save2 omits the entire record if we write nothing.
        if databases.len() == 0 {
            return;
        }

        raw::save_unsigned(io, FORMAT_VERSION);
        raw::save_unsigned(io, databases.len() as u64);
        for (db, schemas) in databases {
            raw::save_unsigned(io, db as u64);
            raw::save_unsigned(io, schemas.len() as u64);
            for entry in schemas {
                raw::save_string(io, &entry.schema.name);
                raw::save_slice(io, &entry.definition);
                raw::save_unsigned(io, entry.bindings.len() as u64);
                for binding in &entry.bindings {
                    raw::save_slice(io, &binding.prefix);
                    // Keep the wire format independent of enum declaration order.
                    raw::save_unsigned(
                        io,
                        match binding.policy {
                            ValidationPolicy::ModifiedOnly => 0,
                            ValidationPolicy::Always => 1,
                        },
                    );
                }
            }
        }
    }

    pub(crate) fn load_rdb(io: *mut raw::RedisModuleIO) -> Option<Self> {
        if raw::load_unsigned(io).ok()? != FORMAT_VERSION {
            return None;
        }
        let mut registry = Self::default();
        for _ in 0..raw::load_unsigned(io).ok()? {
            let db = i32::try_from(raw::load_unsigned(io).ok()?).ok()?;
            for _ in 0..raw::load_unsigned(io).ok()? {
                let name = raw::load_string_buffer(io).ok()?;
                let name = std::str::from_utf8(name.as_ref()).ok()?;
                let definition = raw::load_string_buffer(io).ok()?;
                registry.create(db, name, definition.as_ref(), &[]).ok()?;
                for _ in 0..raw::load_unsigned(io).ok()? {
                    let prefix = raw::load_string_buffer(io).ok()?;
                    let policy = match raw::load_unsigned(io).ok()? {
                        0 => ValidationPolicy::ModifiedOnly,
                        1 => ValidationPolicy::Always,
                        _ => return None,
                    };
                    registry.bind(db, name, prefix.as_ref(), policy).ok()?;
                }
            }
        }
        Some(registry)
    }
}
