/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use super::{
    DefinitionError, Draft, HashMap, Location, NodeId, Schema, SchemaNode, Value, DIALECT,
};
use jsonschema::{uri, Registry};
use std::ptr::from_ref;

const MAX_SCHEMA_REFS: usize = 128;
const BASE: &str = "urn:redisjson:schema";
pub(super) type Lookup<'a> = dyn Fn(&Value) -> Option<&'a Value> + 'a;

fn invalid(path: &Location, reason: &str) -> DefinitionError {
    DefinitionError::Invalid {
        path: path.join("$ref").to_string(),
        reason: reason.into(),
    }
}

// Reuse the same table for legal target positions, cycle checking and IDs.
// The document stays fixed. Addresses are identity keys, never dereferenced.
#[derive(Clone, Copy)]
enum State {
    Unvisited,
    Visiting,
    Checked,
    Indexed(NodeId),
}

#[derive(Default)]
pub(super) struct NodeIndex<'a> {
    ids: HashMap<*const Value, State>,
    pending: Vec<&'a Value>,
}

impl<'a> NodeIndex<'a> {
    fn enqueue(&mut self, schema: &'a Value) -> NodeId {
        self.pending.push(schema);
        NodeId::new(self.pending.len()).expect("just pushed a node")
    }

    pub(super) fn intern(&mut self, mut schema: &'a Value, lookup: &Lookup<'a>) -> NodeId {
        if self.ids.is_empty() {
            return self.enqueue(schema);
        }
        // Cache the whole alias chain under one ID. A reference with sibling
        // constraints keeps its own node and an edge to the referenced rules.
        let mut chain = smallvec::SmallVec::<[_; 2]>::new();
        let id = loop {
            let key = from_ref(schema);
            if let Some(State::Indexed(id)) = self.ids.get(&key) {
                break *id;
            }
            if !is_alias(schema) {
                let id = self.enqueue(schema);
                self.ids.insert(key, State::Indexed(id));
                break id;
            }
            chain.push(key);
            schema = lookup(schema).expect("checked local reference");
        };
        for key in chain {
            self.ids.insert(key, State::Indexed(id));
        }
        id
    }

    // A property or array step consumes a child. Only $ref and conditional
    // edges can form a cycle while evaluating the same instance.
    fn check_cycles(
        &mut self,
        root: &'a Value,
        sources: &[Location],
        lookup: &Lookup<'a>,
    ) -> Result<(), DefinitionError> {
        let mut stack = Vec::new();
        for source in sources {
            stack.push((
                root.pointer(source.as_str()).expect("schema location"),
                false,
            ));
            while let Some((node, exiting)) = stack.pop() {
                let state = self
                    .ids
                    .get_mut(&from_ref(node))
                    .ok_or_else(|| invalid(source, "reference does not target a schema"))?;
                if exiting {
                    *state = State::Checked;
                    continue;
                }
                match state {
                    State::Checked => continue,
                    State::Visiting => {
                        return Err(invalid(source, "reference cycle without a child step"))
                    }
                    State::Unvisited => *state = State::Visiting,
                    State::Indexed(_) => unreachable!("references checked before indexing"),
                }
                stack.push((node, true));
                if node.get("$ref").is_some() {
                    let target = lookup(node)
                        .ok_or_else(|| invalid(source, "unresolved local schema reference"))?;
                    stack.push((target, false));
                }
                stack.extend(branches(node).map(|child| (child, false)));
            }
        }
        Ok(())
    }
}

impl<V: super::SchemaValue> Schema<V> {
    pub(crate) fn compile(input: &[u8]) -> Result<Self, DefinitionError> {
        let mut schema: Value = serde_json::from_slice(input)?;
        let mut index = NodeIndex::default();
        let mut sources = Vec::new();
        let mut locations = Vec::new();
        check_keywords(&mut schema, Location::new(), &mut locations, &mut sources)?;
        let mut options =
            jsonschema::options_for::<super::Model<V>>().with_draft(Draft::Draft202012);
        let registry;
        let resolver = if sources.is_empty() {
            None
        } else {
            // Schemas without references never need a registry or an identity map.
            index
                .ids
                .extend(locations.drain(..).map(|key| (key, State::Unvisited)));
            registry = Registry::new()
                .add(BASE, Draft::Draft202012.create_resource_ref(&schema))
                .and_then(|builder| builder.prepare())
                .map_err(|e| invalid(&Location::new(), &e.to_string()))?;
            options = options.with_registry(&registry);
            Some(registry.resolver(uri::from_str(BASE).expect("valid schema base URI")))
        };
        drop(locations);
        let lookup = |node: &Value| {
            let uri = node.get("$ref")?.as_str()?;
            resolver
                .as_ref()?
                .lookup(uri)
                .ok()
                .map(|target| target.contents())
        };
        index.check_cycles(&schema, &sources, &lookup)?;
        drop(sources);
        if is_alias(&schema) {
            // Building only the target skips the root's unused definitions.
            jsonschema::draft202012::meta::validate(&schema).map_err(|err| {
                DefinitionError::Invalid {
                    path: err.instance_path().to_string(),
                    reason: err.masked().to_string(),
                }
            })?;
        }
        index.intern(&schema, &lookup);
        let mut nodes = Vec::new();
        while let Some(&node) = index.pending.get(nodes.len()) {
            nodes.push(SchemaNode::build(node, &options, &mut index, &lookup)?);
        }
        Ok(Self {
            nodes: nodes.into_boxed_slice(),
        })
    }
}

pub(super) fn branches(schema: &Value) -> impl Iterator<Item = &Value> {
    let active = schema.get("if").is_some()
        && (schema.get("then").is_some() || schema.get("else").is_some());
    ["if", "then", "else"]
        .into_iter()
        .filter(move |_| active)
        .filter_map(move |key| schema.get(key))
}

fn is_alias(schema: &Value) -> bool {
    schema.get("$ref").is_some()
        && schema.as_object().is_some_and(|o| {
            o.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "$ref" | "$defs" | "$schema" | "description" | "title"
                )
            })
        })
}

fn check_keywords(
    schema: &mut Value,
    path: Location,
    locations: &mut Vec<*const Value>,
    sources: &mut Vec<Location>,
) -> Result<(), DefinitionError> {
    locations.push(from_ref(schema));
    // The library checks keyword types and boolean schemas during compilation.
    let Some(object) = schema.as_object_mut() else {
        return Ok(());
    };
    for (key, value) in object {
        match key.as_str() {
            "$schema" if value != DIALECT => {
                return Err(DefinitionError::UnsupportedDialect(path.join("$schema")))
            }
            "$ref" => {
                let Value::String(uri) = value else {
                    return Err(invalid(&path, "expected a local reference"));
                };
                if !uri.starts_with('#') {
                    return Err(DefinitionError::UnsupportedKeyword(path.join("$ref")));
                }
                if sources.len() >= MAX_SCHEMA_REFS {
                    return Err(invalid(
                        &path,
                        &format!("schema exceeds the limit of {MAX_SCHEMA_REFS} $ref keywords"),
                    ));
                }
                sources.push(path.clone());
                // Compiling a child or an isolated conditional changes its base URI.
                // Keep every reference relative to the original document.
                uri.insert_str(0, BASE);
            }
            "properties" | "$defs" => {
                if let Some(properties) = value.as_object_mut() {
                    let parent = path.join(key.as_str());
                    for (name, child) in properties {
                        check_keywords(child, parent.join(name.as_str()), locations, sources)?;
                    }
                }
            }
            "items" | "additionalProperties" | "if" | "then" | "else" => {
                check_keywords(value, path.join(key.as_str()), locations, sources)?
            }
            "$schema" | "title" | "description" | "type" | "required" | "minProperties"
            | "maxProperties" | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
            | "multipleOf" | "minLength" | "maxLength" | "enum" | "const" | "minItems"
            | "maxItems" => {}
            _ => return Err(DefinitionError::UnsupportedKeyword(path.join(key.as_str()))),
        }
    }
    Ok(())
}
