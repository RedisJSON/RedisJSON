/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::{DefinitionError, Schema};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct SchemaRegistry {
    databases: HashMap<i32, HashMap<Box<str>, SchemaEntry>>,
}

pub(crate) struct SchemaEntry {
    /// Keep the original JSON so the compiled schema can be rebuilt on load.
    pub(crate) definition: Box<[u8]>,
    pub(crate) compiled: Schema,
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

#[derive(Debug)]
pub(crate) enum RegistryError {
    AlreadyExists,
    NotFound,
    Definition(DefinitionError),
}

impl SchemaEntry {
    fn bind(&mut self, prefix: &[u8], policy: ValidationPolicy) {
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
    }
}

impl SchemaRegistry {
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

        let compiled = Schema::compile(definition).map_err(RegistryError::Definition)?;
        let mut entry = SchemaEntry {
            definition: definition.into(),
            compiled,
            bindings: Vec::with_capacity(bindings.len()),
        };
        for &(prefix, policy) in bindings {
            entry.bind(prefix, policy);
        }
        self.databases
            .entry(db)
            .or_default()
            .insert(name.into(), entry);
        Ok(())
    }

    pub(crate) fn get(&self, db: i32, name: &str) -> Option<&SchemaEntry> {
        self.databases.get(&db)?.get(name)
    }

    fn get_mut(&mut self, db: i32, name: &str) -> Result<&mut SchemaEntry, RegistryError> {
        self.databases
            .get_mut(&db)
            .and_then(|schemas| schemas.get_mut(name))
            .ok_or(RegistryError::NotFound)
    }

    pub(crate) fn list(&self, db: i32) -> impl Iterator<Item = &str> {
        self.databases
            .get(&db)
            .into_iter()
            .flat_map(|schemas| schemas.keys().map(Box::as_ref))
    }

    /// Deleting a schema also drops its prefix bindings.
    pub(crate) fn delete(&mut self, db: i32, name: &str) -> Result<(), RegistryError> {
        let schemas = self.databases.get_mut(&db).ok_or(RegistryError::NotFound)?;
        schemas.remove(name).ok_or(RegistryError::NotFound)?;
        if schemas.is_empty() {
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
        self.get_mut(db, name)?.bind(prefix, policy);
        Ok(())
    }

    /// Returns whether the prefix was bound.
    pub(crate) fn unbind(
        &mut self,
        db: i32,
        name: &str,
        prefix: &[u8],
    ) -> Result<bool, RegistryError> {
        let bindings = &mut self.get_mut(db, name)?.bindings;
        let Some(index) = bindings.iter().position(|b| b.prefix.as_ref() == prefix) else {
            return Ok(false);
        };
        bindings.swap_remove(index);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{ValidationPolicy::*, *};

    #[test]
    fn same_schema_name_in_different_databases() {
        let mut registry = SchemaRegistry::default();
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
        assert!(first.compiled.validate(&ijson::IValue::NULL).is_ok());
        assert!(second.compiled.validate(&ijson::IValue::NULL).is_err());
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
}
