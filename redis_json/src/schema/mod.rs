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
#[cfg(test)]
mod tests;
mod value;

use std::{borrow::Borrow, collections::HashMap, sync::Arc};

use crate::auto_create::{prepare_num_op, PreparedChanges};
use crate::ivalue_manager::NumOperand;
use crate::manager::{compile_readonly, NumOp};
use crate::write_plan::{Change, ToggleTargets, TypedUpdate};
use ijson::IValue;
use itertools::Itertools;
use json_path::json_path::PTrackerElement;
use json_path::select_value::ValueRef;
use jsonschema::{paths::Location, Draft, Retrieve, ValidationError, ValidationOptions, Validator};
use redis_module::{Context, ContextFlags, RedisError, RedisResult};
use refs::{Lookup, NodeIndex};
use serde_json::Value;
use smallvec::{smallvec, SmallVec};
use value::{view, Model, Updates};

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

pub(crate) fn validate_set<O: Borrow<IValue>>(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    prepared: &PreparedChanges<O, TypedUpdate>,
    value: &IValue,
) -> RedisResult<()> {
    // Leave preparation errors and no-op replies to JSON.SET.
    let Ok(additions) = &prepared.additions else {
        return Ok(());
    };
    if prepared.updates.is_empty() && additions.is_empty() {
        return Ok(());
    }
    if prepared.inserts.len() != additions.len() {
        return Err(RedisError::Str("ERR incomplete JSON.SET insertion plan"));
    }
    validate_changes(ctx, key, document, || {
        let updates = prepared.updates.iter().map(|u| (u, Some(value)));
        let branches = prepared
            .inserts
            .iter()
            .zip(additions)
            .map(|(u, a)| (u, Some(a.value.borrow())));
        Ok(updates.chain(branches))
    })
}

pub(crate) fn validate_copy<O: Borrow<IValue>>(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    prepared: &PreparedChanges<O, TypedUpdate>,
    value: &IValue,
) -> RedisResult<()> {
    if matches!(prepared.updates.as_slice(), [update] if update.path().is_empty()) {
        return validate_document(ctx, key, value);
    }
    validate_set(ctx, key, document, prepared, value)
}

pub(crate) fn validate_delete<O>(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    prepared: &mut PreparedChanges<O, TypedUpdate>,
) -> RedisResult<()> {
    if prepared.updates.is_empty() {
        return Ok(());
    }
    validate_changes(ctx, key, document, || {
        set_removal_lengths(document, &mut prepared.updates)?;
        Ok(prepared.updates.iter().map(|u| (u, None)))
    })
}

pub(crate) fn validate_toggle(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    prepare: impl FnOnce() -> RedisResult<ToggleTargets>,
) -> RedisResult<Option<ToggleTargets>> {
    let mut prepared = None;
    let values = [IValue::from(false), IValue::from(true)];
    validate_changes(ctx, key, document, || {
        let paths = prepared.insert(prepare()?);
        // Keep writes and replies in match order. An even number of toggles
        // on the same path leaves its original value in the validated document.
        let mut targets: SmallVec<[_; 4]> = paths.iter().flatten().collect();
        targets.sort_unstable_by_key(|(update, _)| update.path());
        Ok(targets
            .into_iter()
            .dedup_by_with_count(|a, b| a.0.path() == b.0.path())
            .map(|(count, (update, original))| {
                let result = if count % 2 == 0 { *original } else { !original };
                (update, Some(&values[result as usize]))
            }))
    })?;
    Ok(prepared)
}

type NumericTargets<'a> = Vec<Option<(TypedUpdate, ValueRef<'a, IValue>)>>;

// Keep the original matches for writes and replies. Only the final result per path
// belongs in the validation view.
fn numeric_results<'a>(
    paths: &'a NumericTargets<'_>,
    number: &str,
    op: NumOp,
) -> RedisResult<SmallVec<[(&'a TypedUpdate, IValue); 4]>> {
    let mut targets: SmallVec<[_; 4]> = paths.iter().flatten().collect();
    let mut values = SmallVec::new();
    if targets.is_empty() {
        return Ok(values);
    }
    let operand = NumOperand::parse(number)?;
    targets.sort_unstable_by_key(|(update, _)| update.path());
    for (count, (update, original)) in targets
        .into_iter()
        .dedup_by_with_count(|a, b| a.0.path() == b.0.path())
    {
        let mut value = IValue::from(op.result(original.as_ref(), &operand.value)?);
        for _ in 1..count {
            value = IValue::from(op.result(&value, &operand.value)?);
        }
        values.push((update, value));
    }
    Ok(values)
}

pub(crate) fn validate_num_op<'a>(
    ctx: &Context,
    key: &[u8],
    document: &'a IValue,
    path: &str,
    number: &str,
    op: NumOp,
) -> RedisResult<Option<NumericTargets<'a>>> {
    let mut prepared = None;
    let mut values = SmallVec::new();
    validate_changes(ctx, key, document, || {
        let paths = prepared.insert(prepare_num_op(compile_readonly(path)?, document));
        values = numeric_results(paths, number, op)?;
        Ok(values
            .iter()
            .filter(|(u, _)| !u.path().is_empty())
            .map(|(u, v)| (*u, Some(v))))
    })?;
    if let [(update, value)] = values.as_slice() {
        if update.path().is_empty() {
            validate_document(ctx, key, value)?;
        }
    }
    drop(values);
    Ok(prepared)
}

pub(crate) fn validate_strappend<'a, M: crate::manager::Manager<V = IValue, O = IValue>>(
    manager: &M,
    ctx: &Context,
    key: &[u8],
    document: &'a IValue,
    path: &str,
    json: &str,
) -> RedisResult<Option<Vec<Option<(TypedUpdate, &'a str)>>>> {
    use crate::auto_create::{auto_create_enabled, prepare_strappend, prepare_strappend_inserts};
    use crate::ivalue_manager::{str_append_operand, str_append_result};

    let mut prepared = None;
    let mut values = SmallVec::<[_; 4]>::new();
    let mut inserts = Vec::new();
    validate_changes(ctx, key, document, || {
        let query = compile_readonly(path)?;
        if auto_create_enabled() {
            inserts = prepare_strappend_inserts(manager, query.clone(), document, json)?;
        }
        let paths = prepared.insert(prepare_strappend(query, document));
        // Keep every match for writing, but validate only the final string per path.
        let mut targets: SmallVec<[_; 4]> = paths.iter().flatten().collect();
        targets.sort_unstable_by_key(|(update, _)| update.path());
        if !targets.is_empty() {
            let suffix = str_append_operand(json)?;
            for (count, (update, original)) in targets
                .into_iter()
                .dedup_by_with_count(|a, b| a.0.path() == b.0.path())
            {
                let mut result = str_append_result(original, &suffix);
                for _ in 1..count {
                    result.push_str(&suffix);
                }
                values.push((update, IValue::from(result.as_str())));
            }
        }
        Ok(values
            .iter()
            .filter(|(update, _)| !update.path().is_empty())
            .map(|(u, v)| (*u, Some(v)))
            .chain(inserts.iter().map(|(u, v)| (u, Some(v)))))
    })?;
    if let [(update, value)] = values.as_slice() {
        if update.path().is_empty() {
            validate_document(ctx, key, value)?;
        }
    }
    drop(values);
    Ok(prepared)
}

pub(crate) fn validate_clear(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    prepare: impl FnOnce() -> RedisResult<Vec<(TypedUpdate, Option<IValue>)>>,
) -> RedisResult<Option<Vec<(TypedUpdate, Option<IValue>)>>> {
    let mut prepared = None;
    validate_changes(ctx, key, document, || {
        let targets = prepared.insert(prepare()?);
        Ok(targets
            .iter()
            .map(|(update, value)| (update, value.as_ref())))
    })?;
    Ok(prepared)
}

// Defer preparation until a binding matches, then validate one view of all changes.
fn validate_changes<'a, I>(
    ctx: &Context,
    key: &[u8],
    document: &IValue,
    prepare: impl FnOnce() -> RedisResult<I>,
) -> RedisResult<()>
where
    I: Iterator<Item = (&'a TypedUpdate, Option<&'a IValue>)>,
{
    if replaying(ctx) {
        return Ok(());
    }
    registry::with_registry(ctx, |registry, db| {
        let mut bindings = registry.matching_schemas(db, key).peekable();
        if bindings.peek().is_none() {
            return Ok(());
        }
        let updates = prepare()?;
        let mut sorted = SmallVec::<[_; 4]>::with_capacity(updates.size_hint().0);
        for (update, value) in updates {
            if update.change().is_none() {
                continue; // NX on an existing field.
            }
            if update.path().is_empty() {
                return Err(RedisError::Str("ERR invalid schema change"));
            }
            sorted.push((update, value));
        }
        if sorted.is_empty() {
            return Ok(());
        }
        if sorted.len() > 1 {
            // Mutation order can interleave distinct numeric keys like "1" and "01".
            sorted.sort_unstable_by_key(|(update, _)| update.path());
        }
        // Keep binding deduplication limited to multi-target writes with values.
        if sorted.len() == 1 || matches!(sorted[0].0, TypedUpdate::Remove { .. }) {
            return bindings.try_for_each(|binding| validate_binding(binding, document, &sorted));
        }
        bindings
            .unique_by(|(name, _, policy)| (*name, *policy == registry::ValidationPolicy::Always))
            .try_for_each(|binding| validate_binding(binding, document, &sorted))
    })
}

/// Several deletes can shrink one container. Count only distinct, surviving targets.
fn set_removal_lengths(document: &IValue, removals: &mut [TypedUpdate]) -> RedisResult<()> {
    fn parent(update: &TypedUpdate) -> &[PTrackerElement] {
        let path = update.path();
        &path[..path.len() - 1]
    }
    let mut grouped: SmallVec<[_; 4]> = removals.iter_mut().collect();
    grouped.sort_unstable_by(|a, b| parent(a).cmp(parent(b)));
    for siblings in grouped.chunk_by_mut(|a, b| parent(a) == parent(b)) {
        let remaining = parent(siblings[0])
            .iter()
            .try_fold(view(document), |node, step| node.child(step))
            .and_then(|node| node.container_len())
            .and_then(|len| len.checked_sub(siblings.len()))
            .ok_or(RedisError::Str("ERR invalid JSON.DEL parent"))?;
        for update in siblings {
            if let TypedUpdate::Remove { final_len, .. } = update {
                *final_len = remaining;
            }
        }
    }
    Ok(())
}

fn validate_binding(
    (name, schema, policy): (&str, &Schema, registry::ValidationPolicy),
    document: &IValue,
    updates: Updates<'_>,
) -> RedisResult<()> {
    use registry::ValidationPolicy::{Always, ModifiedOnly};
    let projected = || view(document).with_updates(updates);
    match policy {
        Always => check_result(
            name,
            document,
            &[],
            projected().validate(&schema.root().validator, &[]),
        ),
        ModifiedOnly => {
            for &(update, value) in updates {
                let path = update.path();
                let change = update.change().expect("no-op updates were filtered out");
                let result = schema.validate_at_with_view(path, change, value, || Ok(projected()));
                check_result(name, document, path, result)?;
            }
            Ok(())
        }
    }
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
