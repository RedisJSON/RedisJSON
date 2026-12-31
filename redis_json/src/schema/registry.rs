/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::{DefinitionError, Rules, Schema, SchemaValue};
use lazy_static::lazy_static;
use radix_trie::Trie;
use redis_module::{raw, Context, ContextFlags, RedisGILGuard};
use std::{collections::HashMap, sync::Arc};

#[derive(Default)]
pub struct SchemaRegistry<V: SchemaValue> {
    databases: HashMap<i32, Database<V>>,
}

/// Managers using the same JSON representation share one registry.
pub trait HasSchemaRegistry: SchemaValue {
    fn schema_registry() -> &'static RedisGILGuard<SchemaRegistry<Self>>;
}

macro_rules! impl_schema_registry {
    ($value:ty) => {
        impl HasSchemaRegistry for $value {
            fn schema_registry() -> &'static RedisGILGuard<SchemaRegistry<Self>> {
                lazy_static! {
                    static ref REGISTRY: RedisGILGuard<SchemaRegistry<$value>> =
                        RedisGILGuard::default();
                }
                &REGISTRY
            }
        }
    };
}

impl_schema_registry!(ijson::IValue);
impl_schema_registry!(serde_json::Value);

pub(crate) unsafe extern "C" fn flush_event<V: HasSchemaRegistry>(
    ctx: *mut raw::RedisModuleCtx,
    _event: raw::RedisModuleEvent,
    subevent: u64,
    data: *mut std::ffi::c_void,
) {
    if subevent != raw::REDISMODULE_SUBEVENT_FLUSHDB_END {
        return;
    }
    // SAFETY: Redis supplies FlushInfo v1 for the duration of this callback.
    let db = unsafe { (*data.cast::<raw::RedisModuleFlushInfo>()).dbnum };
    let ctx = Context::new(ctx);
    let mut registry = V::schema_registry().lock(&ctx);
    if db == -1 {
        registry.databases.clear();
    } else {
        registry.databases.remove(&db);
    }
}

pub(crate) unsafe extern "C" fn swapdb_event<V: HasSchemaRegistry>(
    ctx: *mut raw::RedisModuleCtx,
    _event: raw::RedisModuleEvent,
    _subevent: u64,
    data: *mut std::ffi::c_void,
) {
    // SAFETY: Redis supplies SwapDbInfo v1 for the duration of this callback.
    let info = unsafe { &*data.cast::<raw::RedisModuleSwapDbInfo>() };
    let (a, b) = (info.dbnum_first, info.dbnum_second);
    if a == b {
        return;
    }
    let ctx = Context::new(ctx);
    let mut registry = V::schema_registry().lock(&ctx);
    let first = registry.databases.remove(&a);
    if let Some(second) = registry.databases.remove(&b) {
        registry.databases.insert(a, second);
    }
    if let Some(first) = first {
        registry.databases.insert(b, first);
    }
}

/// Run a registry operation in the calling client's database. Release the
/// guard before calling back into Redis or returning a command reply.
pub(crate) fn with_registry<V: HasSchemaRegistry, T>(
    ctx: &Context,
    op: impl FnOnce(&mut SchemaRegistry<V>, i32) -> T,
) -> T {
    // SAFETY: Redis initializes this API before invoking commands and the
    // command context remains valid throughout the call.
    let db =
        unsafe { raw::RedisModule_GetSelectedDb.expect("the module API is initialized")(ctx.ctx) };
    op(&mut V::schema_registry().lock(ctx), db)
}

#[derive(Default)]
struct Database<V: SchemaValue> {
    schemas: HashMap<Arc<str>, SchemaEntry<V>>,
    prefixes: PrefixIndex<V>,
}

type PrefixIndex<V> = Trie<Vec<u8>, Vec<IndexedBinding<V>>>;

struct IndexedBinding<V: SchemaValue> {
    schema: Arc<NamedSchema<V>>,
    policy: ValidationPolicy,
}

pub(crate) struct NamedSchema<V: SchemaValue> {
    pub(crate) name: Arc<str>,
    pub(crate) compiled: Schema<V>,
}

pub(crate) struct SchemaEntry<V: SchemaValue> {
    /// Keep the original JSON so the compiled schema can be rebuilt on load.
    pub(crate) definition: Box<[u8]>,
    pub(crate) schema: Arc<NamedSchema<V>>,
    pub(crate) bindings: Vec<PrefixBinding>,
}

pub(crate) struct PrefixBinding {
    pub(crate) prefix: Box<[u8]>,
    pub(crate) policy: ValidationPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ValidationPolicy {
    #[default]
    ModifiedOnly,
    Always,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RegistryError {
    #[error("Schema already exists")]
    AlreadyExists,
    #[error("Schema not found")]
    NotFound,
    #[error(transparent)]
    Definition(#[from] DefinitionError),
}

impl<V: SchemaValue> SchemaEntry<V> {
    fn bind(&mut self, prefixes: &mut PrefixIndex<V>, prefix: &[u8], policy: ValidationPolicy) {
        if let Some(binding) = self
            .bindings
            .iter_mut()
            .find(|b| b.prefix.as_ref() == prefix)
        {
            binding.policy = policy;
        } else {
            self.bindings.push(PrefixBinding {
                prefix: prefix.into(),
                policy,
            });
        }

        let schema = &self.schema;
        let binding = IndexedBinding {
            schema: Arc::clone(schema),
            policy,
        };
        if let Some(matches) = prefixes.get_mut(prefix) {
            if let Some(existing) = matches.iter_mut().find(|b| Arc::ptr_eq(&b.schema, schema)) {
                existing.policy = policy;
            } else {
                matches.push(binding);
            }
        } else {
            prefixes.insert(prefix.to_vec(), vec![binding]);
        }
    }
}

impl<V: SchemaValue> Database<V> {
    fn remove_binding(&mut self, name: &str, prefix: &[u8]) {
        if let Some(matches) = self.prefixes.get_mut(prefix) {
            matches.retain(|b| b.schema.name.as_ref() != name);
            if matches.is_empty() {
                self.prefixes.remove(prefix);
            }
        }
    }
}

impl<V: HasSchemaRegistry> Rules<V> {
    /// Retain compiled schemas, never the registry guard, while planning a write.
    pub(crate) fn for_key(ctx: &Context, key: &[u8]) -> Self {
        let mut rules = Self::default();
        if !ctx
            .get_flags()
            .intersects(ContextFlags::REPLICATED | ContextFlags::LOADING)
        {
            with_registry::<V, _>(ctx, |registry, db| {
                for binding in registry.bindings(db, key) {
                    if !rules.0.iter().any(|(schema, policy)| {
                        Arc::ptr_eq(schema, &binding.schema) && *policy == binding.policy
                    }) {
                        rules.0.push((Arc::clone(&binding.schema), binding.policy));
                    }
                }
            });
        }
        rules
    }
}

impl<V: SchemaValue> SchemaRegistry<V> {
    pub(super) fn databases(
        &self,
    ) -> impl ExactSizeIterator<Item = (i32, impl ExactSizeIterator<Item = &SchemaEntry<V>>)> {
        self.databases
            .iter()
            .map(|(&db, data)| (db, data.schemas.values()))
    }

    fn bindings<'a>(
        &'a self,
        db: i32,
        key: &'a [u8],
    ) -> impl Iterator<Item = &'a IndexedBinding<V>> {
        self.databases
            .get(&db)
            .into_iter()
            .flat_map(move |database| database.prefixes.get_all_ancestor_values_bytes(key))
            .flatten()
    }

    /// Yield each matching binding, shortest prefix first. Overlapping bindings
    /// on the same schema may have different policies.
    pub(crate) fn matching_schemas<'a>(
        &'a self,
        db: i32,
        key: &'a [u8],
    ) -> impl Iterator<Item = (&'a str, &'a Schema<V>, ValidationPolicy)> + 'a {
        self.bindings(db, key)
            .map(|b| (b.schema.name.as_ref(), &b.schema.compiled, b.policy))
    }

    /// Compile before publishing. For repeated prefixes the last policy wins.
    pub(crate) fn create(
        &mut self,
        db: i32,
        name: &str,
        definition: &[u8],
        bindings: &[(&[u8], ValidationPolicy)],
    ) -> Result<(), RegistryError> {
        if self.get(db, name).is_some() {
            return Err(RegistryError::AlreadyExists);
        }

        let compiled = Schema::compile(definition)?;
        let name: Arc<str> = name.into();
        let mut entry = SchemaEntry {
            definition: definition.into(),
            schema: Arc::new(NamedSchema {
                name: Arc::clone(&name),
                compiled,
            }),
            bindings: Vec::with_capacity(bindings.len()),
        };
        let database = self.databases.entry(db).or_default();
        for &(prefix, policy) in bindings {
            entry.bind(&mut database.prefixes, prefix, policy);
        }
        database.schemas.insert(name, entry);
        Ok(())
    }

    pub(crate) fn get(&self, db: i32, name: &str) -> Option<&SchemaEntry<V>> {
        self.databases.get(&db)?.schemas.get(name)
    }

    pub(crate) fn list(&self, db: i32) -> impl Iterator<Item = &str> {
        self.databases
            .get(&db)
            .into_iter()
            .flat_map(|database| database.schemas.keys().map(Arc::as_ref))
    }

    /// Deleting a schema also drops its prefix bindings.
    pub(crate) fn delete(&mut self, db: i32, name: &str) -> Result<(), RegistryError> {
        let database = self.databases.get_mut(&db).ok_or(RegistryError::NotFound)?;
        let entry = database
            .schemas
            .remove(name)
            .ok_or(RegistryError::NotFound)?;
        for binding in entry.bindings {
            database.remove_binding(name, &binding.prefix);
        }
        if database.schemas.is_empty() {
            self.databases.remove(&db);
        }
        Ok(())
    }

    pub(crate) fn bind(
        &mut self,
        db: i32,
        name: &str,
        prefix: &[u8],
        policy: ValidationPolicy,
    ) -> Result<(), RegistryError> {
        let database = self.databases.get_mut(&db).ok_or(RegistryError::NotFound)?;
        database
            .schemas
            .get_mut(name)
            .ok_or(RegistryError::NotFound)?
            .bind(&mut database.prefixes, prefix, policy);
        Ok(())
    }

    /// Returns whether the prefix was bound.
    pub(crate) fn unbind(
        &mut self,
        db: i32,
        name: &str,
        prefix: &[u8],
    ) -> Result<bool, RegistryError> {
        let database = self.databases.get_mut(&db).ok_or(RegistryError::NotFound)?;
        let bindings = &mut database
            .schemas
            .get_mut(name)
            .ok_or(RegistryError::NotFound)?
            .bindings;
        let Some(index) = bindings.iter().position(|b| b.prefix.as_ref() == prefix) else {
            return Ok(false);
        };
        bindings.swap_remove(index);
        database.remove_binding(name, prefix);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{ValidationPolicy::*, *};
    use redis_module::RedisError;

    type SchemaRegistry = super::SchemaRegistry<ijson::IValue>;

    #[test]
    fn same_schema_name_in_different_databases() {
        check_database_isolation(&ijson::IValue::NULL);
        check_database_isolation(&serde_json::Value::Null);
    }

    fn check_database_isolation<V: SchemaValue>(null: &V) {
        let mut registry = super::SchemaRegistry::<V>::default();
        registry
            .create(
                0,
                "account",
                b"true",
                &[(b"user:", ValidationPolicy::default()), (b"test:", Always)],
            )
            .unwrap();
        registry
            .create(1, "account", b"false", &[(b"user:", Always)])
            .unwrap();

        let first = registry.get(0, "account").unwrap();
        let second = registry.get(1, "account").unwrap();
        assert_eq!(&*first.definition, b"true");
        assert!(first.schema.compiled.validate(null).is_ok());
        assert!(second.schema.compiled.validate(null).is_err());
        assert_eq!(&*first.bindings[0].prefix, b"user:");
        assert_eq!(first.bindings[0].policy, ModifiedOnly);
        assert_eq!(first.bindings[1].policy, Always);
        assert_eq!(second.bindings[0].policy, Always);

        registry.delete(0, "account").unwrap();
        assert!(registry.list(0).next().is_none());
        assert!(registry.list(1).eq(["account"]));
    }

    #[test]
    fn duplicate_name_never_replaces_or_adds_bindings() {
        let mut registry = SchemaRegistry::default();
        registry.create(0, "account", b"true", &[]).unwrap();
        for definition in [b"true".as_slice(), b"false", b"{"] {
            assert!(matches!(
                registry.create(0, "account", definition, &[(b"user:", Always)]),
                Err(RegistryError::AlreadyExists)
            ));
        }
        let entry = registry.get(0, "account").unwrap();
        assert_eq!(&*entry.definition, b"true");
        assert!(entry.bindings.is_empty());
    }

    #[test]
    fn invalid_definition_and_missing_schema_leave_registry_empty() {
        let mut registry = SchemaRegistry::default();
        assert!(matches!(
            registry.create(0, "bad", b"{", &[(b"user:", Always)]),
            Err(RegistryError::Definition(DefinitionError::Json(_)))
        ));
        assert!(matches!(
            registry.bind(0, "bad", b"user:", Always),
            Err(RegistryError::NotFound)
        ));
        assert!(matches!(
            registry.unbind(0, "bad", b"user:"),
            Err(RegistryError::NotFound)
        ));
        assert!(matches!(
            registry.delete(0, "bad"),
            Err(RegistryError::NotFound)
        ));
        assert!(registry.databases.is_empty());
    }

    #[test]
    fn binding_updates_and_removal_affect_only_the_exact_prefix() {
        let mut registry = SchemaRegistry::default();
        registry
            .create(
                0,
                "account",
                b"true",
                &[(b"user:", Always), (b"user:", ModifiedOnly)],
            )
            .unwrap();
        let entry = registry.get(0, "account").unwrap();
        assert_eq!(entry.bindings.len(), 1);
        assert_eq!(entry.bindings[0].policy, ModifiedOnly);
        registry.bind(0, "account", b"user:", Always).unwrap();
        registry
            .bind(0, "account", b"user:\xff", ModifiedOnly)
            .unwrap();
        let entry = registry.get(0, "account").unwrap();
        assert_eq!(entry.bindings.len(), 2);
        assert_eq!(entry.bindings[0].policy, Always);
        assert!(registry.unbind(0, "account", b"user:").unwrap());
        assert!(!registry.unbind(0, "account", b"user:").unwrap());
        let entry = registry.get(0, "account").unwrap();
        assert_eq!(entry.bindings.len(), 1);
        assert_eq!(&*entry.bindings[0].prefix, b"user:\xff");
    }

    #[test]
    fn overlapping_prefixes_keep_each_policy_and_share_the_validator() {
        let mut registry = SchemaRegistry::default();
        registry
            .create(
                0,
                "account",
                b"true",
                &[(b"user:", ModifiedOnly), (b"user:premium:", Always)],
            )
            .unwrap();
        registry
            .create(0, "other", b"false", &[(b"user:premium:extra", Always)])
            .unwrap();
        let mut matches = registry.matching_schemas(0, b"user:premium:42");
        let (name, first, policy) = matches.next().unwrap();
        assert_eq!((name, policy), ("account", ModifiedOnly));
        let (name, second, policy) = matches.next().unwrap();
        assert_eq!((name, policy), ("account", Always));
        assert!(std::ptr::eq(first, second));
        assert!(matches.next().is_none());
        assert_eq!(registry.matching_schemas(0, b"user:prem").count(), 1);
        assert_eq!(registry.matching_schemas(0, b"order:42").count(), 0);
    }

    #[test]
    fn shared_prefix_tracks_policy_changes_unbind_delete_and_recreate() {
        let mut registry = SchemaRegistry::default();
        registry
            .create(0, "a", b"true", &[(b"x", Always), (b"x", ModifiedOnly)])
            .unwrap();
        registry.create(0, "b", b"true", &[]).unwrap();
        registry.bind(0, "b", b"x", Always).unwrap();
        assert!(registry
            .matching_schemas(0, b"x")
            .map(|(n, _, p)| (n, p))
            .eq([("a", ModifiedOnly), ("b", Always)]));
        registry.bind(0, "a", b"x", Always).unwrap();
        registry.unbind(0, "b", b"x").unwrap();
        assert!(registry
            .matching_schemas(0, b"xy")
            .map(|(n, _, p)| (n, p))
            .eq([("a", Always)]));
        registry.bind(0, "b", b"x", ModifiedOnly).unwrap();
        registry.bind(0, "a", b"xy", Always).unwrap();
        registry.delete(0, "a").unwrap();
        registry.create(0, "a", b"false", &[]).unwrap();
        assert!(registry
            .matching_schemas(0, b"xyz")
            .map(|(n, _, p)| (n, p))
            .eq([("b", ModifiedOnly)]));
        registry.unbind(0, "b", b"x").unwrap();
        assert!(registry.databases[&0]
            .prefixes
            .get(b"x".as_slice())
            .is_none());
        assert_eq!(registry.matching_schemas(0, b"xyz").count(), 0);
    }

    #[test]
    fn binary_and_empty_prefixes_are_isolated_by_database() {
        let mut registry = SchemaRegistry::default();
        registry
            .create(0, "a", b"true", &[(b"", Always), (b"\0\xff", ModifiedOnly)])
            .unwrap();
        registry
            .create(1, "a", b"false", &[(b"\0\xff", Always)])
            .unwrap();
        assert_eq!(registry.matching_schemas(0, b"").count(), 1);
        assert_eq!(registry.matching_schemas(0, b"\0\xff1").count(), 2);
        assert_eq!(registry.matching_schemas(1, b"\0").count(), 0);
        assert_eq!(registry.matching_schemas(2, b"\0\xff1").count(), 0);
        registry.delete(0, "a").unwrap();
        assert_eq!(registry.matching_schemas(0, b"\0\xff1").count(), 0);
        let (_, schema, policy) = registry.matching_schemas(1, b"\0\xff1").next().unwrap();
        assert_eq!(policy, Always);
        assert!(schema.validate(&ijson::IValue::NULL).is_err());
    }

    #[test]
    fn registry_is_shared_across_calls_and_uses_the_selected_db() {
        unsafe extern "C" fn selected_db(_: *mut raw::RedisModuleCtx) -> i32 {
            7
        }

        let ctx = Context::dummy();
        // SAFETY: This is the only unit test using GetSelectedDb. The stub
        // ignores the dummy context and the original hook is restored below.
        let previous = unsafe {
            let previous = raw::RedisModule_GetSelectedDb;
            raw::RedisModule_GetSelectedDb = Some(selected_db);
            previous
        };
        let created = with_registry::<ijson::IValue, _>(&ctx, |registry, db| {
            registry.create(db, "account", b"true", &[])
        });
        let other = with_registry::<serde_json::Value, _>(&ctx, |registry, db| {
            registry.get(db, "account").is_some()
        });
        let found = with_registry::<ijson::IValue, _>(&ctx, |registry, db| {
            (
                db,
                registry.get(7, "account").is_some(),
                registry.get(0, "account").is_none(),
            )
        });
        let removed =
            with_registry::<ijson::IValue, _>(&ctx, |registry, db| registry.delete(db, "account"));
        // SAFETY: Restore the original hook before checking the results.
        unsafe { raw::RedisModule_GetSelectedDb = previous };
        created.unwrap();
        assert!(!other);
        assert_eq!(found, (7, true, true));
        removed.unwrap();
    }

    #[test]
    fn registry_errors_are_redis_errors() {
        let mut registry = SchemaRegistry::default();
        let mut create = |definition: &[u8]| -> Result<(), RedisError> {
            registry.create(0, "account", definition, &[])?;
            Ok(())
        };
        for (definition, message) in [
            ("{", "ERR Invalid schema JSON:"),
            (
                r#"{"unknown":true}"#,
                "ERR Unsupported schema keyword at #/unknown",
            ),
            (
                r#"{"$schema":"other"}"#,
                "ERR Unsupported schema dialect at #/$schema",
            ),
            (r#"{"type":"unknown"}"#, "ERR Invalid schema at #/type:"),
        ] {
            let err = create(definition.as_bytes()).unwrap_err().to_string();
            assert!(err.starts_with(message), "{err}");
        }
        create(b"true").unwrap();
        assert_eq!(
            create(b"true").unwrap_err().to_string(),
            "ERR Schema already exists"
        );
        assert_eq!(
            RedisError::from(RegistryError::NotFound).to_string(),
            "ERR Schema not found"
        );
    }
}
