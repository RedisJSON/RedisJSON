/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! Compiled Draft 2020-12 checks for RedisJSON documents and prepared writes.

pub(crate) mod commands;
mod refs;
mod registry;
pub use registry::{HasSchemaRegistry, SchemaRegistry};
#[cfg(test)]
mod tests;
mod value;

use ijson::IValue;
use json_path::json_path::PTrackerElement;
use std::{collections::HashMap, rc::Rc, sync::Arc};

use jsonschema::{paths::Location, Draft, Retrieve, ValidationError, ValidationOptions, Validator};

use redis_module::{RedisError, RedisResult};
use refs::{Lookup, NodeIndex};
use registry::{NamedSchema, ValidationPolicy};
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
    Violation(ValidationError<'a>, String),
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
    incremental_array: bool,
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

/// One final outcome per resolved path. Paths and values stay owned by the writer.
pub(crate) struct Edit<'a, V = IValue> {
    pub path: &'a [PTrackerElement],
    pub change: Change<'a, V>,
}

impl<V> Copy for Edit<'_, V> {}
impl<V> Clone for Edit<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}

pub(crate) enum Change<'a, V = IValue> {
    Replace(&'a V),
    Insert { value: &'a V, final_len: usize },
    Remove { final_len: usize },
    Array(&'a ArrayDelta<'a, V>),
}

/// Two retained ranges of the original array with borrowed operands between
/// them. Repeated matches can append the same operands more than once.
pub(crate) struct ArrayDelta<'a, V = IValue> {
    pub before: std::ops::Range<usize>,
    pub values: &'a [V],
    pub repeats: usize,
    pub after: std::ops::Range<usize>,
}

// Changes only borrow operands, even when V itself isn't Copy.
impl<V> Copy for Change<'_, V> {}
impl<V> Clone for Change<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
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
    fn can_validate_delta(&self, delta: &ArrayDelta<'_, V>, edits: &[Edit<'_, V>]) -> bool {
        // Descendant edits may move or disappear. Check the projected array in that case.
        if !self.incremental_array
            || edits
                .get(1)
                .is_some_and(|next| next.path.starts_with(edits[0].path))
        {
            return false;
        }
        // Delegate failing bounds to the full validator for the usual error and path.
        self.local_rules.as_ref().is_none_or(|rules| {
            if delta.values.is_empty() {
                delta.len() as u64 >= rules.min_items
            } else {
                delta.len() as u64 <= rules.max_items
            }
        })
    }

    /// Return the first structural keyword violated by an edit to a direct child.
    fn parent_violation(
        &self,
        child: &PTrackerElement,
        change: Change<'_, V>,
    ) -> Option<&'static str> {
        use PTrackerElement::{Index, Key};

        let rules = self.local_rules.as_deref()?;
        match (child, change) {
            (Key(_), Change::Insert { final_len, .. })
                if final_len as u64 > rules.max_properties =>
            {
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
            (Index(_), Change::Insert { final_len, .. }) if final_len as u64 > rules.max_items => {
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
            // Only uniform item constraints and size bounds can be checked independently.
            incremental_array: schema.as_object().is_some_and(|fields| {
                fields.iter().all(|(key, value)| match key.as_str() {
                    "type" => {
                        value == "array"
                            || value
                                .as_array()
                                .is_some_and(|types| types.iter().any(|t| t == "array"))
                    }
                    "items" | "minItems" | "maxItems" | "$schema" | "$defs" | "title"
                    | "description" => true,
                    _ => false,
                })
            }),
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

    pub(crate) fn validate<'a>(&self, document: &'a V) -> Result<(), ValidationError<'a>> {
        self.root().validator.validate(view(document))
    }

    fn validate_edit<'a>(
        &self,
        document: Option<&'a V>,
        edits: &'a [Edit<'a, V>],
        position: usize,
    ) -> Result<(), CheckError<'a>> {
        let Edit { path, change } = edits[position];
        let root = || {
            document
                .map(|v| view(v).with_updates(edits))
                .ok_or(CheckError::MissingValue)
        };
        let mut cursor = None;
        let mut descend = |node: &SchemaNode<V>, index: usize| {
            let step = &path[index];
            for rule in node
                .rules
                .iter()
                .filter(|rule| rule.dependencies.affected_by(step))
            {
                // All edits under this parent are adjacent. A rule already checked
                // for a previous affected child saw the same final state.
                if edits[..position]
                    .iter()
                    .rev()
                    .take_while(|prior| prior.path.starts_with(&path[..index]))
                    .any(|prior| {
                        prior
                            .path
                            .get(index)
                            .is_some_and(|s| rule.dependencies.affected_by(s))
                    })
                {
                    continue;
                }
                // Resume at the last checked ancestor instead of walking from the root again.
                let (depth, mut parent) = match cursor.take() {
                    Some(previous) => previous,
                    None => (0, root()?),
                };
                for segment in &path[depth..index] {
                    parent = parent.child(segment).ok_or(CheckError::MissingValue)?;
                }
                parent.validate(&rule.validator, &path[..index])?;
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
            let target = match change {
                Change::Remove { .. } => return Ok(()),
                Change::Replace(v) | Change::Insert { value: v, .. } => view(v),
                Change::Array(delta) if node.can_validate_delta(delta, &edits[position..]) => {
                    if let Some(items) = node.items {
                        // Repeated matches insert the same operands at each occurrence.
                        for (offset, value) in delta.values.iter().enumerate() {
                            let item = view(value);
                            self[items]
                                .validator
                                .validate(item.clone())
                                .map_err(|error| {
                                    let mut base = path.to_vec();
                                    base.push(PTrackerElement::Index(delta.before.len() + offset));
                                    let path =
                                        item.error_path(&base, error.instance_path().as_str());
                                    CheckError::Violation(error, path)
                                })?;
                        }
                    }
                    return Ok(());
                }
                Change::Array(_) => path
                    .iter()
                    .try_fold(root()?, |node, step| node.child(step))
                    .ok_or(CheckError::MissingValue)?,
            };
            target.validate(&node.validator, path)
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
        change: Change<'_, V>,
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

/// Ordered bindings for a single destination. One matching schema fits inline.
#[derive(Default)]
pub(crate) struct Rules(SmallVec<[(Rc<NamedSchema<IValue>>, ValidationPolicy); 1]>);

impl Rules {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn validate_document(&self, document: &IValue) -> RedisResult<()> {
        for (i, (schema, _)) in self.0.iter().enumerate() {
            if self.0[..i]
                .iter()
                .any(|(previous, _)| Rc::ptr_eq(previous, schema))
            {
                continue;
            }
            schema.compiled.validate(document).map_err(|error| {
                let path = view(document).error_path(&[], error.instance_path().as_str());
                violation(&schema.name, &path, error)
            })?;
        }
        Ok(())
    }

    /// Sort only the borrowed edits, preserving the writer's mutation and reply order.
    pub(crate) fn validate<'a>(
        &self,
        document: &IValue,
        edits: impl IntoIterator<Item = Edit<'a>>,
    ) -> RedisResult<()> {
        if self.is_empty() {
            return Ok(());
        }
        let mut sorted: SmallVec<[_; 4]> = edits.into_iter().collect();
        sorted.sort_unstable_by_key(|edit| edit.path);
        self.validate_sorted(document, &sorted)
    }

    pub(crate) fn validate_sorted(&self, document: &IValue, edits: &[Edit<'_>]) -> RedisResult<()> {
        if edits.is_empty() {
            return Ok(());
        }
        debug_assert!(edits.windows(2).all(|w| w[0].path < w[1].path));
        if let [Edit {
            path: [],
            change: Change::Replace(value),
        }] = edits
        {
            return self.validate_document(value);
        }
        for (schema, policy) in &self.0 {
            let name = &schema.name;
            match policy {
                ValidationPolicy::Always => {
                    let result = view(document)
                        .with_updates(edits)
                        .validate(&schema.compiled.root().validator, &[]);
                    check_result(name, document, &[], result)?;
                }
                ValidationPolicy::ModifiedOnly => {
                    let mut i = 0;
                    while let Some(edit) = edits.get(i) {
                        let result = schema.compiled.validate_edit(Some(document), edits, i);
                        check_result(name, document, edit.path, result)?;
                        i += 1;
                        // The projected array includes its retained descendants.
                        // Their original indices may now be shifted or gone.
                        if matches!(edit.change, Change::Array(_)) {
                            i += edits[i..]
                                .partition_point(|child| child.path.starts_with(edit.path));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn violation(name: &str, path: &str, error: impl std::fmt::Display) -> RedisError {
    RedisError::String(format!("ERR Schema '{name}' failed at {path}: {error}"))
}

fn check_result(
    name: &str,
    document: &IValue,
    path: &[PTrackerElement],
    result: Result<(), CheckError<'_>>,
) -> RedisResult<()> {
    match result {
        Ok(()) | Err(CheckError::UnknownSchemaPath) => Ok(()),
        Err(CheckError::Violation(error, path)) => Err(violation(name, &path, error)),
        Err(CheckError::ParentViolation(keyword)) => {
            let parent = view(document).error_path(&path[..path.len().saturating_sub(1)], "");
            Err(violation(name, &parent, keyword))
        }
        Err(CheckError::MissingValue) => Err(RedisError::Str("ERR missing schema change value")),
    }
}
