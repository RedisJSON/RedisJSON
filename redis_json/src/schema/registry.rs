/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::Schema;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct SchemaRegistry {
    databases: HashMap<i32, HashMap<Box<str>, SchemaEntry>>,
}

struct SchemaEntry {
    /// Keep the original JSON so the compiled schema can be rebuilt on load.
    definition: Box<[u8]>,
    compiled: Schema,
    bindings: Vec<PrefixBinding>,
}

struct PrefixBinding {
    prefix: Box<[u8]>,
    policy: ValidationPolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ValidationPolicy {
    #[default]
    ModifiedOnly,
    Always,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_schema_name_in_different_databases() {
        use ValidationPolicy::*;
        let mut registry = SchemaRegistry::default();
        for (db, definition, policies) in [
            (0, b"true".as_slice(), [ValidationPolicy::default(), Always]),
            (1, b"false".as_slice(), [Always, ModifiedOnly]),
        ] {
            let entry = SchemaEntry {
                definition: definition.into(),
                compiled: Schema::compile(definition).unwrap(),
                bindings: [b"user:", b"test:"]
                    .into_iter()
                    .zip(policies)
                    .map(|(prefix, policy)| PrefixBinding {
                        prefix: prefix.as_slice().into(),
                        policy,
                    })
                    .collect(),
            };
            registry
                .databases
                .entry(db)
                .or_default()
                .insert("account".into(), entry);
        }

        let first = &registry.databases[&0]["account"];
        let second = &registry.databases[&1]["account"];
        assert_eq!(&*first.definition, b"true");
        assert!(first.compiled.validate(&ijson::IValue::NULL).is_ok());
        assert!(second.compiled.validate(&ijson::IValue::NULL).is_err());
        assert_eq!(&*first.bindings[0].prefix, b"user:");
        assert_eq!(first.bindings[0].policy, ModifiedOnly);
        assert_eq!(first.bindings[1].policy, Always);
        assert_eq!(second.bindings[0].policy, Always);
    }
}
