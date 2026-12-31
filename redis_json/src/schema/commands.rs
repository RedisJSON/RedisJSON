/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::registry::{with_registry, HasSchemaRegistry, RegistryError, ValidationPolicy};
use super::value::view;
use crate::manager::{err_syntax, Manager, ReadHolder};
use redis_module::{Context, NextArg, RedisError, RedisResult, RedisString, RedisValue, REDIS_OK};
use std::collections::HashSet;

// Parse the entire PREFIX block before changing any bindings.
fn parse_prefixes(args: &[RedisString]) -> RedisResult<(&[RedisString], &[RedisString])> {
    let [keyword, count, rest @ ..] = args else {
        return Err(err_syntax());
    };
    if !keyword.eq_ignore_ascii_case(b"PREFIX") {
        return Err(err_syntax());
    }
    let count = usize::try_from(count.parse_integer()?).map_err(|_| err_syntax())?;
    if count == 0 {
        return Err(err_syntax());
    }
    rest.split_at_checked(count).ok_or_else(err_syntax)
}

fn parse_policy(options: &[RedisString]) -> RedisResult<ValidationPolicy> {
    match options {
        [] => Ok(ValidationPolicy::default()),
        [token, value] if token.eq_ignore_ascii_case(b"POLICY") => {
            if value.eq_ignore_ascii_case(b"ALWAYS") {
                Ok(ValidationPolicy::Always)
            } else if value.eq_ignore_ascii_case(b"MODIFIED_ONLY") {
                Ok(ValidationPolicy::ModifiedOnly)
            } else {
                Err(RedisError::Str("ERR Unknown schema validation policy"))
            }
        }
        _ => Err(err_syntax()),
    }
}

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

pub fn json_schema_create_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter();
    args.next_arg()?; // Command name
    let name = args.next_arg()?;
    let name = name.try_as_str()?;
    let definition = args.next_arg()?;
    let bindings = if args.as_slice().is_empty() {
        Vec::new()
    } else {
        let (prefixes, options) = parse_prefixes(args.as_slice())?;
        let policy = parse_policy(options)?;
        prefixes.iter().map(|p| (p.as_slice(), policy)).collect()
    };
    with_registry::<M::V, _>(ctx, |registry, db| {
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

pub fn json_schema_get_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    Ok(with_registry::<M::V, _>(ctx, |registry, db| {
        registry.get(db, name).map_or(RedisValue::Null, |entry| {
            RedisValue::StringBuffer(entry.definition.to_vec())
        })
    }))
}

#[macro_export]
macro_rules! json_schema_list_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.list",
            flags: [ReadOnly],
            acl_categories: [Read, Single("json")],
            arity: 1,
            summary: "List all JSON schema names in the selected database in unspecified order",
            complexity: "O(N) where N is the total size of the schema names",
            since: "99.99.99",
            key_spec: [],
            args: []
        })]
        $item
    };
}

pub fn json_schema_list_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    if args.len() != 1 {
        return Err(RedisError::WrongArity);
    }
    Ok(with_registry::<M::V, _>(ctx, |registry, db| {
        RedisValue::Array(
            registry
                .list(db)
                .map(|name| RedisValue::BulkString(name.to_owned()))
                .collect(),
        )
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

pub fn json_schema_del_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    with_registry::<M::V, _>(ctx, |registry, db| registry.delete(db, name))?;
    ctx.replicate_verbatim();
    REDIS_OK
}

#[macro_export]
macro_rules! json_schema_binds_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.binds",
            flags: [ReadOnly],
            acl_categories: [Read, Single("json")],
            arity: 2,
            summary: "Return the prefixes and validation policies bound to a JSON schema",
            complexity: "O(N) where N is the number of bindings for the schema",
            since: "99.99.99",
            key_spec: [],
            args: [
                { name: "name", arg_type: String }
            ]
        })]
        $item
    };
}

pub fn json_schema_binds_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    with_registry::<M::V, _>(ctx, |registry, db| {
        let entry = registry.get(db, name).ok_or(RegistryError::NotFound)?;
        let bindings = entry
            .bindings
            .iter()
            .map(|(prefix, policy)| {
                let policy = match policy {
                    ValidationPolicy::Always => "ALWAYS",
                    ValidationPolicy::ModifiedOnly => "MODIFIED_ONLY",
                };
                RedisValue::Array(vec![
                    RedisValue::StringBuffer(prefix.to_vec()),
                    RedisValue::SimpleStringStatic(policy),
                ])
            })
            .collect();
        Ok(RedisValue::Array(bindings))
    })
}

#[macro_export]
macro_rules! json_schema_bind_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.bind",
            flags: [Write, DenyOOM],
            acl_categories: [Write, Dangerous, Single("json")],
            arity: -5,
            summary: "Bind key prefixes to a JSON schema or update their validation policy",
            complexity: "Depends on the number of prefixes and existing bindings",
            since: "99.99.99",
            tips: "request_policy:all_shards response_policy:all_succeeded",
            key_spec: [],
            args: [
                { name: "name", arg_type: String },
                {
                    name: "bindings", token: "PREFIX", arg_type: Block,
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

pub fn json_schema_bind_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name, options @ ..] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    let (prefixes, options) = parse_prefixes(options)?;
    let policy = parse_policy(options)?;
    with_registry::<M::V, _>(ctx, |registry, db| {
        prefixes
            .iter()
            .try_for_each(|prefix| registry.bind(db, name, prefix.as_slice(), policy))
    })?;
    ctx.replicate_verbatim();
    REDIS_OK
}

#[macro_export]
macro_rules! json_schema_unbind_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.unbind",
            flags: [Write],
            acl_categories: [Write, Dangerous, Single("json")],
            arity: -5,
            summary: "Remove key prefix bindings from a JSON schema and return the number removed",
            complexity: "Depends on the number of prefixes and existing bindings",
            since: "99.99.99",
            tips: "request_policy:all_shards response_policy:all_succeeded",
            key_spec: [],
            args: [
                { name: "name", arg_type: String },
                {
                    name: "bindings", token: "PREFIX", arg_type: Block,
                    subargs: [
                        { name: "count", arg_type: Integer },
                        { name: "prefix", arg_type: String, flags: [Multiple] }
                    ]
                }
            ]
        })]
        $item
    };
}

pub fn json_schema_unbind_command_impl<M: Manager<V: HasSchemaRegistry>>(
    _manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, name, options @ ..] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let name = name.try_as_str()?;
    let (prefixes, trailing) = parse_prefixes(options)?;
    if !trailing.is_empty() {
        return Err(err_syntax());
    }
    let removed = with_registry::<M::V, _>(ctx, |registry, db| {
        prefixes.iter().try_fold(0_i64, |count, prefix| {
            registry
                .unbind(db, name, prefix.as_slice())
                .map(|removed| count + i64::from(removed))
        })
    })?;
    if removed > 0 {
        ctx.replicate_verbatim();
    }
    Ok(RedisValue::Integer(removed))
}

#[macro_export]
macro_rules! json_schema_validate_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.schema.validate",
            flags: [ReadOnly],
            acl_categories: [Read, Single("json")],
            arity: 2,
            summary: "Return all violations of the full JSON document against matching schemas",
            complexity: "Depends on the document size and the rules in each matching schema",
            since: "99.99.99",
            key_spec: [
                {
                    flags: [ReadOnly],
                    begin_search: Index({ index: 1 }),
                    find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                }
            ],
            args: [
                { name: "key", arg_type: Key, key_spec_index: 0 }
            ]
        })]
        $item
    };
}

pub fn json_schema_validate_command_impl<M: Manager<V: HasSchemaRegistry>>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let [_, key] = args.as_slice() else {
        return Err(RedisError::WrongArity);
    };
    let holder = manager.open_key_read(ctx, key)?;
    let document = holder
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    Ok(with_registry::<M::V, _>(ctx, |registry, db| {
        let mut violations = Vec::new();
        let mut seen = HashSet::new();
        for (name, schema, _) in registry.matching_schemas(db, key.as_slice()) {
            // Overlapping prefixes may bind the same schema with different write policies.
            if !seen.insert(name) {
                continue;
            }
            for error in schema.errors(document) {
                let path = view(document).error_path(&[], error.instance_path().as_str());
                violations.push(RedisValue::Array(vec![
                    RedisValue::BulkString(name.to_owned()),
                    RedisValue::BulkString(path),
                    RedisValue::BulkString(super::validation_message(error.masked())),
                ]));
            }
        }
        RedisValue::Array(violations)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::registry::SchemaRegistry;

    #[test]
    fn omitted_policy_resets_existing_binding_in_both_indexes() {
        let mut registry = SchemaRegistry::<ijson::IValue>::default();
        registry
            .create(0, "account", b"true", &[(b"user:", ValidationPolicy::Always)])
            .unwrap();
        let policy = parse_policy(&[]).unwrap();
        registry.bind(0, "account", b"user:", policy).unwrap();

        let bindings = &registry.get(0, "account").unwrap().bindings;
        assert_eq!(bindings.len(), 1);
        assert_eq!(
            bindings[b"user:".as_slice()],
            ValidationPolicy::ModifiedOnly
        );
        assert!(registry
            .matching_schemas(0, b"user:1")
            .map(|(_, _, policy)| policy)
            .eq([ValidationPolicy::ModifiedOnly]));
    }
}
