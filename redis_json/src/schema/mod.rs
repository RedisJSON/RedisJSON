/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

// MOD-13942: Only tests use the engine until the schema commands are wired up.
#![cfg_attr(not(test), expect(dead_code))]

//! Compiled Draft 2020-12 checks for RedisJSON values. Policy and path selection
//! belong to the caller, which knows the proposed edit and its document path.

pub(crate) mod commands;
mod refs;
mod registry;
pub use registry::{HasSchemaRegistry, SchemaRegistry};
#[cfg(test)]
mod tests;
mod value;

use std::{collections::HashMap, sync::Arc};

use json_path::json_path::PTrackerElement;
use jsonschema::{paths::Location, Draft, Retrieve, ValidationError, ValidationOptions, Validator};
use refs::{Lookup, NodeIndex};
use serde_json::Value;
use smallvec::{smallvec, SmallVec};
use value::{view, Model, SchemaValue};

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

/// Stop formatting at the byte limit instead of building an unbounded error first.
fn validation_message(error: impl std::fmt::Display) -> String {
    use std::fmt::{self, Write};

    const LIMIT: usize = 512;
    struct Message(String);

    impl Write for Message {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let remaining = LIMIT - self.0.len();
            if text.len() <= remaining {
                self.0.push_str(text);
                return Ok(());
            }
            self.0
                .push_str(&text[..text.floor_char_boundary(remaining)]);
            Err(fmt::Error)
        }
    }

    let mut message = Message(String::new());
    if write!(message, "{error}").is_err() {
        message.0.truncate(message.0.floor_char_boundary(LIMIT - 3));
        message.0.push_str("...");
    }
    message.0
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DefinitionError {
    #[error("Invalid schema JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unsupported schema keyword at #{0}")]
    UnsupportedKeyword(Location),
    #[error("Unsupported schema dialect at #{0}")]
    UnsupportedDialect(Location),
    #[error("Invalid schema at #{path}: {reason}")]
    Invalid { path: String, reason: String },
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckError<'a> {
    #[error("path not covered by schema")]
    UnknownSchemaPath,
    #[error("missing value")]
    MissingValue,
    #[error("violates {0}")]
    ParentViolation(&'static str),
    #[error("{}", .0.masked())]
    Violation(ValidationError<'a>),
}

// thiserror's #[from] requires a 'static source, but violations borrow the document.
impl<'a> From<ValidationError<'a>> for CheckError<'a> {
    fn from(error: ValidationError<'a>) -> Self {
        Self::Violation(error)
    }
}

/// Child and reference edges are indices, so recursive schemas have no ownership cycles.
pub(crate) struct Schema<V: SchemaValue> {
    nodes: Box<[SchemaNode<V>]>,
}

// One-based IDs keep an optional edge the size of a single machine word.
type NodeId = std::num::NonZeroUsize;

impl<V: SchemaValue> std::ops::Index<NodeId> for Schema<V> {
    type Output = SchemaNode<V>;

    fn index(&self, id: NodeId) -> &Self::Output {
        &self.nodes[id.get() - 1]
    }
}

pub(crate) struct SchemaNode<V: SchemaValue> {
    validator: Validator<Model<V>>,
    properties: HashMap<Box<str>, NodeId>,
    items: Option<NodeId>,
    additional_properties: Option<NodeId>,
    reference: Option<NodeId>,
    local_rules: Option<Box<LocalRules>>,
    rules: Box<[Rule<V>]>,
}

struct Rule<V: SchemaValue> {
    dependencies: Dependencies,
    validator: Validator<Model<V>>,
}

/// Direct children whose edits can affect a rule on this node.
enum Dependencies {
    Fields(Box<[Box<str>]>),
    AnyChild,
}

impl Dependencies {
    fn affected_by(&self, step: &PTrackerElement) -> bool {
        match (self, step) {
            (Self::AnyChild, _) => true,
            (Self::Fields(fields), PTrackerElement::Key(name)) => fields
                .binary_search_by(|field| field.as_ref().cmp(name.as_str()))
                .is_ok(),
            (Self::Fields(_), PTrackerElement::Index(_)) => false,
        }
    }

    fn for_conditional<'a>(schema: &'a Value, lookup: &Lookup<'a>) -> Option<Self> {
        schema.get("if")?;
        let mut pending: SmallVec<[_; 3]> = refs::branches(schema).collect();
        let mut fields = Vec::new();
        let mut visited = std::collections::HashSet::new();
        while let Some(branch) = pending.pop() {
            let Some(object) = branch.as_object() else {
                continue;
            };
            for (keyword, value) in object {
                match keyword.as_str() {
                    "properties" => {
                        if let Some(properties) = value.as_object() {
                            fields.extend(properties.keys().map(String::as_str));
                        }
                    }
                    "required" => {
                        if let Some(required) = value.as_array() {
                            fields.extend(required.iter().filter_map(Value::as_str));
                        }
                    }
                    "$ref" => {
                        if let Some(target) = lookup(branch) {
                            if visited.insert(std::ptr::from_ref(target)) {
                                pending.push(target);
                            }
                        }
                    }
                    "if" => pending.extend(refs::branches(branch)),
                    "then" | "else" | "$defs" | "$schema" | "title" | "description" | "type"
                    | "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                    | "multipleOf" | "minLength" | "maxLength" => {}
                    _ => return Some(Self::AnyChild),
                }
            }
        }
        if fields.is_empty() {
            return None;
        }
        fields.sort_unstable();
        fields.dedup();
        Some(Self::Fields(fields.into_iter().map(Box::from).collect()))
    }
}

/// The final length is the parent container's size after the proposed change.
#[derive(Clone, Copy)]
pub(crate) enum Change {
    Replace,
    Insert { final_len: usize },
    Remove { final_len: usize },
}

struct LocalRules {
    required: Box<[Box<str>]>,
    min_properties: u64,
    max_properties: u64,
    min_items: u64,
    max_items: u64,
}

impl LocalRules {
    fn from_schema(schema: &Value) -> Option<Box<Self>> {
        let object = schema.as_object()?;
        // The validator has checked the bounds. Draft 2020-12 also accepts 2.0.
        let bound = |key: &str, default| {
            object
                .get(key)
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|n| n as u64)))
                .unwrap_or(default)
        };
        let min_properties = bound("minProperties", 0);
        let max_properties = bound("maxProperties", u64::MAX);
        let min_items = bound("minItems", 0);
        let max_items = bound("maxItems", u64::MAX);
        let required = object.get("required").and_then(Value::as_array);
        if required.is_none_or(Vec::is_empty)
            && min_properties == 0
            && max_properties == u64::MAX
            && min_items == 0
            && max_items == u64::MAX
        {
            return None;
        }

        Some(Box::new(Self {
            required: required
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(Box::from)
                .collect(),
            min_properties,
            max_properties,
            min_items,
            max_items,
        }))
    }
}

impl<V: SchemaValue> SchemaNode<V> {
    /// Return the first structural keyword violated by an edit to a direct child.
    fn parent_violation(&self, child: &PTrackerElement, change: Change) -> Option<&'static str> {
        use PTrackerElement::{Index, Key};

        let rules = self.local_rules.as_deref()?;
        match (child, change) {
            (Key(_), Change::Insert { final_len }) if final_len as u64 > rules.max_properties => {
                Some("maxProperties")
            }
            (Key(name), Change::Remove { .. })
                if rules.required.iter().any(|key| key.as_ref() == name) =>
            {
                Some("required")
            }
            (Key(_), Change::Remove { final_len }) if (final_len as u64) < rules.min_properties => {
                Some("minProperties")
            }
            (Index(_), Change::Insert { final_len }) if final_len as u64 > rules.max_items => {
                Some("maxItems")
            }
            (Index(_), Change::Remove { final_len }) if (final_len as u64) < rules.min_items => {
                Some("minItems")
            }
            _ => None,
        }
    }

    fn build<'a>(
        schema: &'a Value,
        options: &ValidationOptions<'_, Arc<dyn Retrieve>, Model<V>>,
        index: &mut NodeIndex<'a>,
        lookup: &Lookup<'a>,
    ) -> Result<Self, DefinitionError> {
        let compile = |fragment: &Value| {
            options
                .build(fragment)
                .map_err(|err| DefinitionError::Invalid {
                    path: err.instance_path().to_string(),
                    reason: err.masked().to_string(),
                })
        };
        let validator = compile(schema)?;
        // Keep whole-value comparisons separate from field-specific conditions.
        let compile_rule = |keywords: &[&str], dependencies| {
            let fragment = Value::Object(
                keywords
                    .iter()
                    .filter_map(|&key| schema.get(key).map(|v| (key.into(), v.clone())))
                    .collect(),
            );
            compile(&fragment).map(|validator| Rule {
                dependencies,
                validator,
            })
        };
        let has_literals = schema.get("const").is_some() || schema.get("enum").is_some();
        let conditional = Dependencies::for_conditional(schema, lookup);
        let mut rules =
            Vec::with_capacity(usize::from(has_literals) + usize::from(conditional.is_some()));
        if has_literals {
            rules.push(compile_rule(&["const", "enum"], Dependencies::AnyChild)?);
        }
        if let Some(dependencies) = conditional {
            rules.push(compile_rule(&["if", "then", "else"], dependencies)?);
        }

        let mut properties = HashMap::new();
        if let Some(fields) = schema.get("properties").and_then(Value::as_object) {
            properties.reserve(fields.len());
            for (name, child) in fields {
                properties.insert(name.as_str().into(), index.intern(child, lookup));
            }
        }
        let mut child = |keyword: &str| schema.get(keyword).map(|node| index.intern(node, lookup));
        Ok(Self {
            validator,
            properties,
            items: child("items"),
            additional_properties: child("additionalProperties"),
            reference: lookup(schema).map(|node| index.intern(node, lookup)),
            local_rules: LocalRules::from_schema(schema),
            rules: rules.into_boxed_slice(),
        })
    }
}

impl<V: SchemaValue> Schema<V> {
    fn root(&self) -> &SchemaNode<V> {
        &self.nodes[0]
    }

    pub(crate) fn validate<'a>(&self, document: &'a V) -> Result<(), CheckError<'a>> {
        self.root().validator.validate(view(document))?;
        Ok(())
    }

    /// Only affected ancestor rules read the document. For resolved object paths,
    /// pass the original document. Array paths still require the post-edit document.
    pub(crate) fn validate_at<'a>(
        &self,
        path: &'a [PTrackerElement],
        change: Change,
        value: Option<&'a V>,
        document: Option<&'a V>,
    ) -> Result<(), CheckError<'a>> {
        let mut cursor = None;
        let mut descend = |node: &SchemaNode<V>, index: usize| {
            let step = &path[index];
            for rule in node
                .rules
                .iter()
                .filter(|rule| rule.dependencies.affected_by(step))
            {
                // Resume at the last checked ancestor instead of walking from the root again.
                let (depth, mut parent) = match cursor.take() {
                    Some(previous) => previous,
                    None => {
                        let mut root = view(document.ok_or(CheckError::MissingValue)?);
                        if path
                            .iter()
                            .all(|step| matches!(step, PTrackerElement::Key(_)))
                        {
                            let proposed = match change {
                                Change::Remove { .. } => None,
                                _ => Some(value.ok_or(CheckError::MissingValue)?),
                            };
                            root = root.with_edit(path, change, proposed);
                        }
                        (0, root)
                    }
                };
                for segment in &path[depth..index] {
                    parent = parent.child(segment).ok_or(CheckError::MissingValue)?;
                }
                rule.validator.validate(parent.clone())?;
                cursor = Some((index, parent));
            }
            if index + 1 == path.len() {
                if let Some(keyword) = node.parent_violation(step, change) {
                    return Err(CheckError::ParentViolation(keyword));
                }
                if matches!(change, Change::Remove { .. }) {
                    return Ok(None);
                }
            }
            Ok(match step {
                PTrackerElement::Key(name) => node
                    .properties
                    .get(name.as_str())
                    .copied()
                    .or(node.additional_properties),
                PTrackerElement::Index(_) => node.items,
            })
        };
        let finish = |node: &SchemaNode<V>| {
            if matches!(change, Change::Remove { .. }) {
                return Ok(());
            }
            node.validator
                .validate(view(value.ok_or(CheckError::MissingValue)?))?;
            Ok(())
        };

        // Plain references are already direct edges. Only a $ref with sibling
        // constraints can require multiple validators at one document path.
        let mut id = NodeId::MIN;
        for index in 0..path.len() {
            let node = &self[id];
            if node.reference.is_some() {
                return self.validate_siblings(id, index..path.len(), change, descend, finish);
            }
            let child = descend(node, index)?;
            if index + 1 == path.len() && matches!(change, Change::Remove { .. }) {
                return Ok(());
            }
            id = child.ok_or(CheckError::UnknownSchemaPath)?;
        }
        finish(&self[id])
    }

    fn validate_siblings<'a>(
        &self,
        start: NodeId,
        steps: std::ops::Range<usize>,
        change: Change,
        mut descend: impl FnMut(&SchemaNode<V>, usize) -> Result<Option<NodeId>, CheckError<'a>>,
        finish: impl Fn(&SchemaNode<V>) -> Result<(), CheckError<'a>>,
    ) -> Result<(), CheckError<'a>> {
        let mut current: SmallVec<[NodeId; 2]> = smallvec![start];
        let mut next = SmallVec::new();
        let end = steps.end;
        for index in steps {
            let mut pos = 0;
            while pos < current.len() {
                let node = &self[current[pos]];
                pos += 1;
                if let Some(target) = node.reference {
                    if !current.contains(&target) {
                        current.push(target);
                    }
                }
                if let Some(child) = descend(node, index)? {
                    if !next.contains(&child) {
                        next.push(child);
                    }
                }
            }
            if index + 1 == end && matches!(change, Change::Remove { .. }) {
                return Ok(());
            }
            if next.is_empty() {
                return Err(CheckError::UnknownSchemaPath);
            }
            std::mem::swap(&mut current, &mut next);
            next.clear();
        }
        for id in current {
            finish(&self[id])?;
        }
        Ok(())
    }

    pub(crate) fn errors<'a>(
        &'a self,
        document: &'a V,
    ) -> impl Iterator<Item = ValidationError<'a>> + 'a {
        self.root().validator.iter_errors(view(document))
    }
}
