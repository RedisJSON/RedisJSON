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
use redis_module::{raw, RedisLockIndicator};
use std::ffi::c_int;

const FORMAT_VERSION: u64 = 1;

pub(crate) unsafe extern "C" fn save<V: HasSchemaRegistry>(io: *mut raw::RedisModuleIO, _: c_int) {
    // SAFETY: Redis invokes AUX save under its lock or in the isolated fork child.
    struct SaveLock;
    unsafe impl RedisLockIndicator for SaveLock {}

    V::schema_registry().lock(&SaveLock).save_rdb(io);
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
}
