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
#[cfg(test)]
mod tests;
mod value;

use std::{collections::HashMap, sync::Arc};

use crate::manager::TypedUpdate;
use ijson::IValue;
use itertools::Itertools;
use json_path::json_path::PTrackerElement;
use jsonschema::{paths::Location, Draft, Retrieve, ValidationError, ValidationOptions, Validator};
use redis_module::{Context, ContextFlags, RedisError, RedisResult};
use refs::{Lookup, NodeIndex};
use serde_json::Value;
use smallvec::{smallvec, SmallVec};
use value::{view, Model};

const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

#[derive(Debug)]
pub(crate) enum DefinitionError {
    Json(serde_json::Error),
    UnsupportedKeyword(Location),
    UnsupportedDialect(Location),
    Invalid { path: String, reason: String },
}

#[derive(Debug)]
pub(crate) enum CheckError<'a> {
    UnknownSchemaPath,
    MissingValue,
    ParentViolation(&'static str),
    Violation(ValidationError<'a>, String),
}

/// Child and reference edges are indices, so recursive schemas have no ownership cycles.
pub(crate) struct Schema {
    nodes: Box<[SchemaNode]>,
}

// One-based IDs keep an optional edge the size of a single machine word.
type NodeId = std::num::NonZeroUsize;

impl std::ops::Index<NodeId> for Schema {
    type Output = SchemaNode;

    fn index(&self, id: NodeId) -> &Self::Output {
        &self.nodes[id.get() - 1]
    }
}

pub(crate) struct SchemaNode {
    validator: Validator<Model>,
    properties: HashMap<Box<str>, NodeId>,
    items: Option<NodeId>,
    additional_properties: Option<NodeId>,
    reference: Option<NodeId>,
    local_rules: Option<Box<LocalRules>>,
    rules: Box<[Rule]>,
}

struct Rule {
    dependencies: Dependencies,
    validator: Validator<Model>,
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

impl SchemaNode {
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
        options: &ValidationOptions<'_, Arc<dyn Retrieve>, Model>,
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

impl Schema {
    fn root(&self) -> &SchemaNode {
        &self.nodes[0]
    }

    pub(crate) fn validate<'a>(&self, document: &'a IValue) -> Result<(), ValidationError<'a>> {
        self.root().validator.validate(view(document))
    }

    /// Only affected ancestor rules read the document. For resolved object paths,
    /// pass the original document. Array paths still require the post-edit document.
    pub(crate) fn validate_at<'a>(
        &self,
        path: &'a [PTrackerElement],
        change: Change,
        value: Option<&'a IValue>,
        document: Option<&'a IValue>,
    ) -> Result<(), CheckError<'a>> {
        self.validate_at_with_view(path, change, value, || {
            let root = view(document.ok_or(CheckError::MissingValue)?);
            if path
                .iter()
                .any(|step| matches!(step, PTrackerElement::Index(_)))
            {
                return Ok(root);
            }
            let proposed = match change {
                Change::Remove { .. } => None,
                _ => Some(value.ok_or(CheckError::MissingValue)?),
            };
            Ok(root.with_edit(path, change, proposed))
        })
    }

    fn validate_at_with_view<'a>(
        &self,
        path: &'a [PTrackerElement],
        change: Change,
        value: Option<&'a IValue>,
        root: impl Fn() -> Result<value::NodeRef<'a>, CheckError<'a>>,
    ) -> Result<(), CheckError<'a>> {
        let mut cursor = None;
        let mut descend = |node: &SchemaNode, index: usize| {
            let step = &path[index];
            for rule in node
                .rules
                .iter()
                .filter(|rule| rule.dependencies.affected_by(step))
            {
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
        let finish = |node: &SchemaNode| {
            if matches!(change, Change::Remove { .. }) {
                return Ok(());
            }
            view(value.ok_or(CheckError::MissingValue)?).validate(&node.validator, path)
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
        mut descend: impl FnMut(&SchemaNode, usize) -> Result<Option<NodeId>, CheckError<'a>>,
        finish: impl Fn(&SchemaNode) -> Result<(), CheckError<'a>>,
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
        document: &'a IValue,
    ) -> impl Iterator<Item = ValidationError<'a>> + 'a {
        self.root().validator.iter_errors(view(document))
    }
}

fn replaying(ctx: &Context) -> bool {
    ctx.get_flags()
        .intersects(ContextFlags::REPLICATED | ContextFlags::LOADING)
}

pub(crate) fn validate_document(ctx: &Context, key: &[u8], document: &IValue) -> RedisResult<()> {
    // Replayed writes have already been accepted by the primary.
    if replaying(ctx) {
        return Ok(());
    }
    registry::with_registry(ctx, |registry, db| {
        for (name, schema) in registry.distinct_schemas(db, key) {
            schema.validate(document).map_err(|error| {
                let path = view(document).error_path(&[], error.instance_path().as_str());
                violation(name, &path, error)
            })?;
        }
        Ok(())
    })
}

fn violation(name: &str, path: &str, error: impl std::fmt::Display) -> RedisError {
    RedisError::String(format!("ERR Schema '{name}' failed at {path}: {error}"))
}

/// Validate a single object-field update or a batch of replacements before JSON.SET.
pub(crate) fn validate_change(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    updates: &[TypedUpdate],
    value: &IValue,
) -> RedisResult<()> {
    if updates.is_empty() || replaying(ctx) {
        return Ok(());
    }
    registry::with_registry(ctx, |registry, db| {
        let bindings = registry.matching_schemas(db, key);
        match updates {
            [update] => validate_single_change(bindings, document, update, value),
            _ => validate_multiple_replacements(bindings, document, updates, value),
        }
    })
}

type Binding<'a> = (&'a str, &'a Schema, registry::ValidationPolicy);

fn validate_single_change<'a>(
    bindings: impl Iterator<Item = Binding<'a>>,
    document: &IValue,
    update: &TypedUpdate,
    value: &IValue,
) -> RedisResult<()> {
    let (path, change) = match update {
        TypedUpdate::Set(update) => (&update.path, Change::Replace),
        TypedUpdate::Add(update) => {
            let Some(len) = update.final_len else {
                return Ok(());
            };
            (
                &update.path,
                Change::Insert {
                    final_len: len.get(),
                },
            )
        }
    };
    let path = path.elements.as_slice();
    if path.is_empty() {
        return Err(RedisError::Str("ERR invalid schema change"));
    }
    if path
        .iter()
        .any(|step| matches!(step, PTrackerElement::Index(_)))
    {
        return Ok(());
    }
    for binding in bindings {
        validate_binding(binding, document, path, change, Some(value))?;
    }
    Ok(())
}

fn validate_multiple_replacements<'a>(
    bindings: impl Iterator<Item = Binding<'a>>,
    document: &IValue,
    updates: &[TypedUpdate],
    value: &IValue,
) -> RedisResult<()> {
    use registry::ValidationPolicy::{Always, ModifiedOnly};
    let mut bindings = bindings.peekable();
    if bindings.peek().is_none() {
        return Ok(());
    }

    let mut paths = SmallVec::<[&[PTrackerElement]; 4]>::with_capacity(updates.len());
    for update in updates {
        let TypedUpdate::Set(update) = update else {
            return Ok(());
        };
        paths.push(&update.path.elements);
    }
    value::sort_replacement_paths(&mut paths);
    let Some(projected) = view(document).with_replacements(&paths, value) else {
        return Ok(()); // Array paths are not supported by the view yet.
    };
    // Overlapping prefixes may bind the same schema under different policies.
    for (name, schema, policy) in bindings.unique_by(|(name, _, policy)| (*name, *policy == Always))
    {
        match policy {
            Always => {
                let result = projected.validate(&schema.root().validator, &[]);
                check_result(name, document, &[], result)?;
            }
            ModifiedOnly => {
                for &path in &paths {
                    let result =
                        schema.validate_at_with_view(path, Change::Replace, Some(value), || {
                            Ok(projected.clone())
                        });
                    check_result(name, document, path, result)?;
                }
            }
        }
    }
    Ok(())
}

fn validate_binding(
    (name, schema, policy): Binding<'_>,
    document: &IValue,
    path: &[PTrackerElement],
    change: Change,
    value: Option<&IValue>,
) -> RedisResult<()> {
    use registry::ValidationPolicy::{Always, ModifiedOnly};
    let result = match policy {
        Always => view(document)
            .with_edit(path, change, value)
            .validate(&schema.root().validator, &[]),
        ModifiedOnly => schema.validate_at(path, change, value, Some(document)),
    };
    check_result(name, document, path, result)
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
