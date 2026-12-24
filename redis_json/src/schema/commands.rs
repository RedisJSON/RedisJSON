/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::registry::{with_registry, ValidationPolicy};
use crate::manager::{err_syntax, Manager};
use redis_module::{Context, NextArg, RedisError, RedisResult, RedisString, RedisValue, REDIS_OK};

#[macro_export]
macro_rules! json_schema_create_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.create",
            flags: [Write, DenyOOM],
            acl_categories: [Write, Dangerous, Single("json")],
            arity: -3,
            summary: "Register a JSON schema with optional key prefix bindings",
            complexity: "Schema compilation plus the cost of registering each prefix",
            since: "99.99.99",
            tips: "request_policy:all_shards response_policy:all_succeeded",
            key_spec: [],
            args: [
                { name: "name", arg_type: String },
                { name: "schema", arg_type: String },
                {
                    name: "bindings", token: "PREFIX", arg_type: Block, flags: [Optional],
                    subargs: [
                        { name: "count", arg_type: Integer },
                        { name: "prefix", arg_type: String, flags: [Multiple] },
                        {
                            name: "policy", token: "POLICY", arg_type: OneOf, flags: [Optional],
                            subargs: [
                                { name: "modified_only", arg_type: PureToken, token: "MODIFIED_ONLY" },
                                { name: "always", arg_type: PureToken, token: "ALWAYS" }
                            ]
                        }
                    ]
                }
            ]
        })]
        $item
    };
}

pub fn json_schema_create_command_impl<M: Manager>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter();
    args.next_arg()?; // Command name
    let name = args.next_arg()?;
    let name = name.try_as_str()?;
    let definition = args.next_arg()?;
    let bindings = match args.as_slice() {
        [] => Vec::new(),
        [keyword, count, rest @ ..] if keyword.eq_ignore_ascii_case(b"PREFIX") => {
            let count = usize::try_from(count.parse_integer()?).map_err(|_| err_syntax())?;
            if count == 0 {
                return Err(err_syntax());
            }
            let (prefixes, options) = rest.split_at_checked(count).ok_or_else(err_syntax)?;
            let policy = match options {
                [] => ValidationPolicy::default(),
                [token, value] if token.eq_ignore_ascii_case(b"POLICY") => {
                    if value.eq_ignore_ascii_case(b"ALWAYS") {
                        ValidationPolicy::Always
                    } else if value.eq_ignore_ascii_case(b"MODIFIED_ONLY") {
                        ValidationPolicy::ModifiedOnly
                    } else {
                        return Err(RedisError::Str("ERR Unknown schema validation policy"));
                    }
                }
                _ => return Err(err_syntax()),
            };
            prefixes.iter().map(|p| (p.as_slice(), policy)).collect()
        }
        _ => return Err(err_syntax()),
    };
    with_registry(ctx, |registry, db| {
        registry.create(db, name, definition.as_slice(), &bindings)
    })?;
    ctx.replicate_verbatim();
    REDIS_OK
}

#[macro_export]
macro_rules! json_schema_get_command {
    ($item:item) => {
        #[::redis_module_macros::command({
                    name: "json.schema.get",
                    flags: [ReadOnly],
                    acl_categories: [Read, Single("json")],
                    arity: 2,
                    summary: "Return the original JSON schema definition by name",
                    complexity: "O(N) where N is the size of the schema definition",
                    since: "99.99.99",
                    key_spec: [],
                    args: [{ name: "name", arg_type: String }]
                })]
        $item
    };
}

pub fn json_schema_get_command_impl<M: Manager>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    Ok(with_registry(ctx, |registry, db| {
        registry.get(db, name).map_or(RedisValue::Null, |entry| {
            RedisValue::StringBuffer(entry.definition.to_vec())
        })
    }))
}

#[macro_export]
macro_rules! json_schema_del_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.del",
            flags: [Write],
            acl_categories: [Write, Dangerous, Single("json")],
            arity: 2,
            summary: "Delete a JSON schema and its prefix bindings without deleting documents",
            complexity: "Depends on the schema size and the bindings on its prefixes",
            since: "99.99.99",
            tips: "request_policy:all_shards response_policy:all_succeeded",
            key_spec: [],
            args: [
                { name: "name", arg_type: String }
            ]
        })]
        $item
    };
}

pub fn json_schema_del_command_impl<M: Manager>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    with_registry(ctx, |registry, db| registry.delete(db, name))?;
    ctx.replicate_verbatim();
    REDIS_OK
}
