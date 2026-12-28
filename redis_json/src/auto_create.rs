/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! Opt-in auto-creation of missing object levels along a write path
//!
//! Without it, `JSON.SET k $.a.b.c 5` errors when `k` is absent and returns a
//! silent `nil` when `k` exists but `$.a.b` does not.
//!
//! Creation flow and terminology (for an existing document):
//!
//! A "seeded command" modifies a value rather than assigning one: NUMINCRBY,
//! STRAPPEND, ARRAPPEND, or ARRINSERT at index 0. When its target is missing,
//! auto-creation supplies an initial value (the "seed") before the operation.
//! Existing targets keep their values; only newly created leaves get seeds.
//!
//! 1. Resolve: `prepare_paths` evaluates selectors on the original document,
//!    then walks the trailing object keys through borrowed nodes. It records
//!    existing targets and missing chains without changing the document.
//!    Seeded commands capture their targets here, before any writes, so
//!    creating nodes cannot change filter matches or duplicate replies.
//! 2. Validate and build: discard chains below values that SET or a non-object
//!    MERGE will replace, check depth, then combine overlapping chains. Every
//!    branch is built in detached storage before attachment starts. Seeded
//!    commands also check operand types, numeric results, and final array depth.
//! 3. Attach: each `Addition` owns a concrete `parent` path, its first missing
//!    `key`, and the complete subtree to insert as its `value`. `dict_add`
//!    attaches that value to the existing parent; this is where creation
//!    mutates the document. No borrowed node survives into this phase.
//!    The outermost key stays separate from its payload, matching `dict_add`'s
//!    arguments. All additions are ready before the first write; this is not
//!    a copy of the whole document or a general rollback mechanism. A later
//!    attachment failure can leave partial changes, which must be replicated.
//! 4. Apply: SET/MERGE supply their value as the new leaf. Commands that operate
//!    on a value first need a `Seed`: `[]` for arrays, `0` for increment, or
//!    `""` for string append. After attachment, the command applies its operand
//!    to the captured targets. The seed's `items`, `increment`, or `suffix`
//!    field is that operand, carried along for validation, not the seed value.
//!
//! Example: `JSON.SET k $.a.b.c 5` on `{"a":{}}` prepares parent `["a"]`,
//! key `"b"`, and the complete value `{"c":5}` off-key. One attachment creates
//! both `a.b` and `a.b.c`, producing `{"a":{"b":{"c":5}}}`; no later write
//! to the new leaf is needed.
//!
//! Example: incrementing `$.a.b.c` by 5 in `{"a":{}}` prepares parent `["a"]`,
//! key `"b"`, value `{"c":0}` off-key; attaches it as `a.b`; then increments
//! the attached `c` to 5.
//!
//! Two-level example: `JSON.ARRAPPEND k $.users[*].settings.ui.tags "\"dark\""`
//! on `{"users":[{},{}]}` prepares two additions, with parents `["users","0"]`
//! and `["users","1"]`. Each has key `"settings"` and value `{"ui":{"tags":[]}}`.
//! Both subtrees are built and validated off-key, then attached under their
//! parents' `settings` keys. The command then appends `"dark"` at both captured
//! targets, producing:
//! `{"users":[{"settings":{"ui":{"tags":["dark"]}}},{"settings":{"ui":{"tags":["dark"]}}}]}`.
//!
//! For an absent key, SET/MSET/MERGE instead use `root_key_chain` and
//! `nest_in_objects` to build the whole document before storing it.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};

use json_path::json_path::{
    abs_index, range_indexes, CalculationResult, JsonPathToken, PTracker, PTrackerElement, Query,
    UserPathTracker, WriteStep,
};
use json_path::select_value::{SelectValue, SelectValueType, ValueRef, MAX_DEPTH};
use json_path::{calc_once_paths, calc_once_with_paths, compile, visit_once_with_paths};
use redis_module::{Context, RedisError, RedisResult, RedisValue};
use serde_json::Value;
use smallvec::SmallVec;

#[cfg(test)]
use crate::commands::prepare_paths_for_updating;
use crate::commands::{
    clear_takes, find_all_paths_compiled, find_paths_with, prepare_typed_paths_for_updating,
    prune_update_paths, typed_index,
};
use crate::key_value::KeyValue;
use crate::manager::{
    compile_readonly, err_copy_target_not_found, err_invalid_path, err_json,
    err_projection_readonly, err_recursion_limit_exceeded, Manager, SetUpdateInfo, UpdateInfo,
    WriteHolder,
};
use crate::redisjson::{Format, Path, SetOptions, JSON_ROOT_PATH};
use crate::write_plan::{ToggleTargets, TypedAddUpdateInfo, TypedUpdate};

/// Backing store for the `json-auto-create-deep-paths` module config,
/// registered in the `redis_module!` block (see `lib.rs`). The SDK writes here
/// through its `ConfigurationValue<bool> for AtomicBool` impl, which also uses
/// `Relaxed`.
pub static AUTO_CREATE_DEEP_PATHS: AtomicBool = AtomicBool::new(false);

/// Whether JSON write commands may create missing object levels along a path.
#[must_use]
pub fn auto_create_enabled() -> bool {
    AUTO_CREATE_DEEP_PATHS.load(Ordering::Relaxed)
}

/// Concrete path segments: object keys or decimal array indices, without selectors.
type ConcretePath = Vec<String>;
/// A slice of path segments; a creation suffix contains only object keys.
type PathSlice = [String];

/// A command target; `None` means its value does not exist yet.
struct WriteTarget {
    path: PTracker,
    value_type: Option<SelectValueType>,
}

/// Where suffix traversal stopped, and the remaining object keys to create.
struct SuffixTarget<'a> {
    parent: PTracker,
    missing: &'a PathSlice,
    value_type: Option<SelectValueType>,
    insert_len: Option<NonZeroUsize>,
}

struct PendingCreation {
    target_index: usize,
    prefix_depth: usize,
    parent: ConcretePath,
    missing_len: usize,
    insert_len: Option<NonZeroUsize>,
}

/// Paths sharing one attachment, relative to its first missing key.
struct CreationGroup<'a> {
    parent: ConcretePath,
    key: &'a str,
    paths: Vec<&'a PathSlice>,
    destination_indices: Vec<usize>,
}

#[derive(Default)]
struct ResolvedPaths {
    targets: Vec<WriteTarget>,
    pending: Vec<PendingCreation>,
}

/// One place where a write needs structure created before it can be applied.
///
/// `parent` is the concrete path of the deepest node that already exists, in
/// the `Vec<String>` form every [`WriteHolder`] method takes. `key` is its first
/// missing object field; `value` owns the complete chain below that field.
/// For `JSON.SET k $.a.b.c 5` on `{"a":{}}`: `parent = ["a"]`,
/// `key = "b"`, `value = {"c":5}`.
///
/// Paths remain valid across sibling insertions; retaining raw pointers into
/// the stored document would not provide that guarantee.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct Addition<O> {
    parent: ConcretePath,
    key: String,
    pub(crate) value: O,
    /// Positions in the resolved targets; collected only for COPY replies.
    destination_indices: Vec<usize>,
}

// Historical policy; MSET now skips the entire triplet on preparation failure:
// MSET preserves existing-target updates even if preparing new branches fails.
pub(crate) type PreparedAdditions<O> = RedisResult<Vec<Addition<O>>>;

pub(crate) struct PreparedChanges<O, U = UpdateInfo> {
    pub updates: Vec<U>,
    pub additions: PreparedAdditions<O>,
    /// Recorded by auto-creation traversal, including matches omitted by NX.
    pub has_existing_targets: bool,
    /// One typed path per attachment, in the same order as additions.
    pub inserts: SmallVec<[U; 1]>,
}

impl<O> PreparedChanges<O, TypedUpdate> {
    pub(crate) fn from_updates(updates: Vec<TypedUpdate>) -> Self {
        Self {
            updates,
            additions: Ok(Vec::new()),
            has_existing_targets: false,
            inserts: SmallVec::new(),
        }
    }
}

/// Prepare SET writes without mutating the document: existing-target updates
/// and detached additions remain separate, preserving MSET's partial-success
/// replies when branch construction fails.
/// Callers must skip this triplet's existing updates if its additions failed;
/// MSET can still preserve successful writes from other triplets.
///
/// With auto-creation enabled, allow missing object chains alongside updates
/// to existing targets; both are captured by one prefix evaluation. Otherwise
/// preserve SET's original behavior: add only a final key to an existing parent.
/// An empty result is not necessarily an error: see [`nothing_to_write`].
pub(crate) fn prepare_set<M: Manager>(
    manager: &M,
    doc: &M::V,
    query: Query,
    value: &M::O,
    option: SetOptions,
) -> RedisResult<PreparedChanges<M::O>> {
    let prepared = prepare_set_with(
        manager,
        doc,
        query,
        value,
        option,
        auto_create_enabled(),
        None,
    )?;
    Ok(PreparedChanges {
        updates: prepared
            .updates
            .into_iter()
            .map(TypedUpdate::into_concrete)
            .collect(),
        additions: prepared.additions,
        has_existing_targets: prepared.has_existing_targets,
        // TODO: Use the typed inserts before conversion when MSET enforces schemas.
        // MSET currently passes the same options as plain SET, so it collects them too.
        inserts: SmallVec::new(),
    })
}

/// Prepare typed SET writes, optionally recording destinations in match order for COPY replies.
pub(crate) fn prepare_set_with<M: Manager>(
    manager: &M,
    doc: &M::V,
    query: Query,
    value: &M::O,
    option: SetOptions,
    auto_create: bool,
    mut destinations: Option<&mut Vec<PTracker>>,
) -> RedisResult<PreparedChanges<M::O, TypedUpdate>> {
    if !auto_create || option == SetOptions::AlreadyExists {
        // Disabled mode skips missing intermediate objects, including over-deep chains.
        let updates = KeyValue::new(doc).find_typed_paths(query, option, destinations)?;
        return Ok(PreparedChanges::from_updates(updates));
    }
    // Non-object patches replace their targets, discarding anything below them.
    let replace = option != SetOptions::NotExists
        && (option != SetOptions::MergeExisting
            || value.borrow().get_type() != SelectValueType::Object);
    let mut updates = Vec::new();
    let mut has_existing_targets = false;
    let mut inserts = SmallVec::new();
    let capture_destinations = destinations.is_some();
    let additions = prepare_paths(
        manager,
        query,
        doc,
        value,
        replace,
        capture_destinations,
        (option != SetOptions::MergeExisting).then_some(&mut inserts),
        |target| {
            has_existing_targets |= target.value_type.is_some();
            // Keep resolved-target positions stable, including existing NX targets.
            if let Some(destinations) = &mut destinations {
                if target.value_type.is_none() {
                    destinations.push(target.path);
                    return;
                }
                destinations.push(target.path.clone());
            }
            if target.value_type.is_some() && option != SetOptions::NotExists {
                updates.push(target.path);
            }
        },
    )?;
    if option != SetOptions::MergeExisting {
        prepare_typed_paths_for_updating(&mut updates);
    }
    Ok(PreparedChanges {
        updates: updates
            .into_iter()
            .map(|path| TypedUpdate::Set(SetUpdateInfo { path }))
            .collect(),
        additions,
        has_existing_targets,
        inserts,
    })
}

pub(crate) fn prepare_delete<M: Manager>(
    path: &str,
    doc: &M::V,
) -> RedisResult<PreparedChanges<M::O, TypedUpdate>> {
    let mut removals = find_paths_with(compile_readonly(path)?, doc, |_, path| {
        (!path.elements.is_empty()).then_some(TypedUpdate::Remove { path, final_len: 0 })
    });
    prune_update_paths(&mut removals, TypedUpdate::path, typed_index);
    Ok(PreparedChanges::from_updates(removals))
}

pub(crate) fn prepare_toggle<T: SelectValue>(query: Query, doc: &T) -> ToggleTargets {
    find_all_paths_compiled(query, doc, |value, path| {
        value
            .get_bool()
            .map(|b| (TypedUpdate::Set(SetUpdateInfo { path }), b))
    })
}

pub(crate) fn prepare_num_op<'a, T: SelectValue>(
    query: Query,
    doc: &'a T,
) -> Vec<Option<(TypedUpdate, ValueRef<'a, T>)>> {
    find_all_paths_compiled(query, doc, |value, path| {
        matches!(
            value.get_type(),
            SelectValueType::Long | SelectValueType::Double
        )
        .then(|| (TypedUpdate::Set(SetUpdateInfo { path }), value))
    })
}

pub(crate) fn prepare_strappend<'a, T: SelectValue>(
    query: Query,
    doc: &'a T,
) -> Vec<Option<(TypedUpdate, &'a str)>> {
    find_all_paths_compiled(query, doc, |value, path| {
        // RedisJSON borrows strings from the document. Owned matches are temporary
        // numbers from packed arrays, so STRAPPEND can skip them.
        let ValueRef::Borrowed(value) = value else {
            return None;
        };
        Some((TypedUpdate::Set(SetUpdateInfo { path }), value.as_str()?))
    })
}

/// Project only missing STRAPPEND branches. Keep the original write path for replies.
pub(crate) fn prepare_strappend_inserts<M: Manager<V = ijson::IValue, O = ijson::IValue>>(
    manager: &M,
    mut query: Query,
    doc: &ijson::IValue,
    json: &str,
) -> RedisResult<Vec<(TypedUpdate, ijson::IValue)>> {
    use ijson::IValue;

    let suffix = object_suffix(&mut query);
    if suffix.is_empty() {
        return Ok(Vec::new());
    }
    let mut resolved = resolve_paths(query, doc, &suffix)?;
    if resolved.pending.is_empty() {
        return Ok(Vec::new());
    }
    let text = crate::ivalue_manager::str_append_operand(json)?;
    let leaf = IValue::from(text.as_str());
    let mut inserts = SmallVec::new();
    let groups = group_creations(
        resolved.pending,
        &mut resolved.targets,
        &suffix,
        &leaf,
        false,
        false,
        Some(&mut inserts),
    )?;
    inserts
        .into_iter()
        .zip(groups)
        .map(|(update, group)| {
            // Equal suffixes are adjacent in prefix-depth order. Each match appends once.
            let mut branch = if group.paths.len() == 1 {
                build_branch(manager, group.paths[0], leaf.clone())?
            } else {
                build_creation_subtree(manager, &group.paths, None, &leaf)?
            };
            for repeated in group.paths.chunk_by(|a, b| a == b).filter(|p| p.len() > 1) {
                let value = repeated[0]
                    .iter()
                    .try_fold(&mut branch, |node, key| {
                        node.as_object_mut()?.get_mut(key.as_str())
                    })
                    .ok_or_else(err_invalid_path)?;
                *value = IValue::from(text.repeat(repeated.len()).as_str());
            }
            Ok((update, branch))
        })
        .collect()
}

pub(crate) fn cleared_value(value: &ijson::IValue) -> ijson::IValue {
    match value.get_type() {
        SelectValueType::Object => ijson::IObject::new().into(),
        SelectValueType::Array => ijson::IArray::new().into(),
        SelectValueType::Long => 0.into(),
        SelectValueType::Double => 0.0.into(),
        _ => unreachable!("filtered by clear_takes"),
    }
}

pub(crate) fn prepare_clear(
    query: Query,
    doc: &ijson::IValue,
) -> RedisResult<Vec<(TypedUpdate, Option<ijson::IValue>)>> {
    let mut targets = find_paths_with(query, doc, |value, path| {
        clear_takes(value.as_ref()).then(|| {
            let result = match value {
                ValueRef::Borrowed(v) => Some(cleared_value(v)),
                ValueRef::Owned(_) => None,
            };
            (TypedUpdate::Set(SetUpdateInfo { path }), result)
        })
    });
    prune_update_paths(&mut targets, |(update, _)| update.path(), typed_index);
    // A packed element cannot be cleared individually, but its parent can.
    if targets.iter().any(|(_, value)| value.is_none()) {
        return Err(crate::manager::err_bad_object());
    }
    Ok(targets)
}

/// Prepared COPY writes; every reply is serialized before executing this plan.
pub(crate) struct CopyPlan<O> {
    pub trackers: Vec<PTracker>,
    /// Indices into trackers in SET mutation order; each index also orders its reply.
    pub replacement_indices: Vec<usize>,
    pub creations: Vec<CopyCreation<O>>,
}

pub(crate) struct CopyCreation<O> {
    pub addition: Addition<O>,
    /// Indices into CopyPlan::trackers, including leaves combined into one attachment.
    pub destination_indices: Vec<usize>,
}

pub(crate) fn prepare_copy<M: Manager>(
    manager: &M,
    doc: &M::V,
    query: Query,
    value: &M::O,
    option: SetOptions,
    source_location: Option<&[PTrackerElement]>,
    auto_create: bool,
) -> RedisResult<(PreparedChanges<M::O, TypedUpdate>, Vec<PTracker>)> {
    let mut trackers = Vec::new();
    let mut prepared = prepare_set_with(
        manager,
        doc,
        query.clone(),
        value,
        option,
        auto_create,
        Some(&mut trackers),
    )?;
    if auto_create
        && option != SetOptions::AlreadyExists
        && !prepared.has_existing_targets
        && trackers.is_empty()
    {
        validate_legacy_creation_path(query, doc)?;
    }
    // Filter self-copies after pruning overlaps so skipped parents don't restore children.
    if let Some(source) = source_location {
        prepared.updates.retain(|update| update.path() != source);
    }
    Ok((prepared, trackers))
}

pub(crate) fn build_copy_plan<V: SelectValue, O: Clone + Borrow<V>>(
    doc: &V,
    value: &O,
    prepared: PreparedChanges<O, TypedUpdate>,
    trackers: Vec<PTracker>,
) -> RedisResult<CopyPlan<O>> {
    let mut match_order: HashMap<&PTracker, usize> = HashMap::new();
    for (index, tracker) in trackers.iter().enumerate() {
        match_order.entry(tracker).or_insert(index);
    }
    let mut additions = prepared.additions?;
    let mut replacement_indices = Vec::new();
    let mut seen = HashSet::new();
    for update in prepared.updates {
        match update {
            TypedUpdate::Remove { .. } => unreachable!("COPY cannot remove a field"),
            TypedUpdate::Set(update) => {
                let index = *match_order
                    .get(&update.path)
                    .ok_or_else(err_copy_target_not_found)?;
                if seen.insert(index) {
                    replacement_indices.push(index);
                }
            }
            TypedUpdate::Add(update) => {
                let index = *match_order
                    .get(&update.path)
                    .ok_or_else(err_copy_target_not_found)?;
                let update = update.into_concrete();
                let parent_path = update.path;
                let parent =
                    node_at(doc, &parent_path).ok_or_else(crate::manager::err_bad_object)?;
                if parent.get_type() != SelectValueType::Object
                    || parent.get_key(&update.key).is_some()
                {
                    continue;
                }
                if !seen.insert(index) {
                    continue;
                }
                check_depth::<V>(value.borrow(), parent_path.len() + 1)?;
                additions.push(Addition {
                    destination_indices: vec![index],
                    parent: parent_path,
                    key: update.key,
                    value: value.clone(),
                });
            }
        }
    }
    if let Some(max_depth) = replacement_indices
        .iter()
        .map(|&index| trackers[index].elements.len())
        .max()
    {
        check_depth::<V>(value.borrow(), max_depth)?;
    }
    let creations: Vec<_> = additions
        .into_iter()
        .map(|mut addition| {
            let mut destination_indices = std::mem::take(&mut addition.destination_indices);
            // Canonicalize duplicates to the first match; retain only indices.
            let mut seen = HashSet::new();
            for index in &mut destination_indices {
                *index = *match_order
                    .get(&trackers[*index])
                    .ok_or_else(err_copy_target_not_found)?;
            }
            destination_indices.retain(|index| seen.insert(*index));
            Ok(CopyCreation {
                addition,
                destination_indices,
            })
        })
        .collect::<RedisResult<Vec<_>>>()?;
    Ok(CopyPlan {
        trackers,
        replacement_indices,
        creations,
    })
}

/// Serialize every reply before writing and report whether any assignment succeeded.
/// Like SET, this relies on recoverable write failures leaving the document unchanged.
/// Introducing try allocation requires making shared writes failure-safe first.
pub(crate) fn apply_copy<O: Clone + Borrow<V>, V: SelectValue>(
    destination: &mut impl WriteHolder<O, V>,
    plan: CopyPlan<O>,
    value: &O,
) -> RedisResult<(Vec<(String, RedisValue)>, bool)> {
    let serialized = serde_json::to_string(value.borrow())?;
    let reply_count = plan.replacement_indices.len()
        + plan
            .creations
            .iter()
            .map(|creation| creation.destination_indices.len())
            .sum::<usize>();
    let mut replies = Vec::with_capacity(reply_count);
    let replacement_paths = plan
        .replacement_indices
        .into_iter()
        .map(|index| {
            let tracker = &plan.trackers[index];
            let reply_path = KeyValue::<V>::format_path(tracker);
            (tracker.clone().to_string_path(), reply_path, index)
        })
        .collect::<Vec<_>>();
    let creation_replies = plan
        .creations
        .iter()
        .map(|creation| {
            creation
                .destination_indices
                .iter()
                .map(|&index| {
                    let tracker = &plan.trackers[index];
                    let reply_path = KeyValue::<V>::format_path(tracker);
                    let subtree = creation.addition.value.borrow();
                    let relative_path = KeyValue::<V>::format_path(&PTracker {
                        elements: tracker.elements[creation.addition.parent.len() + 1..].to_vec(),
                    });
                    let value = KeyValue::new(subtree).to_string_single(
                        &relative_path,
                        &crate::formatter::ReplyFormatOptions::new(
                            false,
                            crate::redisjson::ReplyFormat::STRING,
                        ),
                    )?;
                    Ok((reply_path, value, index))
                })
                .collect::<RedisResult<Vec<_>>>()
        })
        .collect::<RedisResult<Vec<_>>>()?;
    drop(plan.trackers);
    let mut any_written = false;
    for (path, reply_path, order) in replacement_paths {
        let written = destination.set_value(path, value.clone()).unwrap_or(false);
        any_written |= written;
        replies.push((
            order,
            copy_reply(reply_path, serialized.to_owned(), written),
        ));
    }
    for (creation, rows) in plan.creations.into_iter().zip(creation_replies) {
        let addition = creation.addition;
        let written = destination
            .dict_add(addition.parent, &addition.key, addition.value)
            .unwrap_or(false);
        any_written |= written;
        replies.extend(
            rows.into_iter()
                .map(|(path, value, order)| (order, copy_reply(path, value, written))),
        );
    }
    replies.sort_unstable_by_key(|(order, _)| *order);
    Ok((
        replies.into_iter().map(|(_, reply)| reply).collect(),
        any_written,
    ))
}

pub(crate) fn copy_reply(path: String, value: String, written: bool) -> (String, RedisValue) {
    (
        path,
        if written {
            RedisValue::BulkString(value)
        } else {
            RedisValue::Null
        },
    )
}

/// Keep dynamic selectors in the prefix; only plain object fields can be invented.
fn object_suffix(query: &mut Query) -> Vec<String> {
    let mut keys = Vec::new();
    while let Some(key) = query.pop_last_object_key() {
        keys.push(key);
    }
    keys.reverse();
    keys
}

/// Validate static field parents and array indexes, as in SET PR #1721.
pub(crate) fn validate_set_parent<V: SelectValue>(mut query: Query, root: &V) -> RedisResult<()> {
    // Check intermediate indexes too, regardless of the final selector.
    let mut prefix = query.clone();
    let mut parent = prefix.clone();
    while let Some((_, token)) = parent.pop_last() {
        if token == JsonPathToken::Number
            && calc_once_with_paths(parent.clone(), root)
                .iter()
                .any(|matched| matched.res.as_ref().get_type() == SelectValueType::Array)
            && calc_once_paths(prefix, root).is_empty()
        {
            return Err(RedisError::Str("ERR array index out of range"));
        }
        prefix = parent.clone();
    }
    let keys = object_suffix(&mut query);
    for matched in calc_once_with_paths(query, root) {
        let mut node = matched.res.as_ref();
        for key in &keys {
            if node.get_type() != SelectValueType::Object {
                return Err(err_json("object"));
            }
            match node.get_key(key) {
                Some(ValueRef::Borrowed(child)) => node = child,
                _ => break,
            }
        }
    }
    Ok(())
}

/// Walk the suffix once, stopping at its existing value or first missing key.
/// Blocked matches (a non-object at the prefix or part way down) are skipped.
fn walk_suffix<'a, V: SelectValue>(
    node: &V,
    keys: &'a PathSlice,
    mut path: PTracker,
) -> Option<SuffixTarget<'a>> {
    let Some((key, rest)) = keys.split_first() else {
        return Some(SuffixTarget {
            parent: path,
            missing: &[],
            value_type: Some(node.get_type()),
            insert_len: None,
        });
    };
    if node.get_type() != SelectValueType::Object {
        return None;
    }
    match node.get_key(key) {
        // Already there: descend, nothing to create at this level.
        Some(ValueRef::Borrowed(child)) => {
            path.elements.push(PTrackerElement::Key(key.clone()));
            walk_suffix(child, rest, path)
        }
        // A synthesized value has no address in the document.
        Some(ValueRef::Owned(_)) => None,
        None => Some(SuffixTarget {
            parent: path,
            missing: keys,
            value_type: None,
            insert_len: node.len().and_then(|len| NonZeroUsize::new(len + 1)),
        }),
    }
}

/// Visit existing and creatable targets in query order using one prefix evaluation.
/// A missing value type marks a target that will be created. Blocked paths are
/// omitted; existing values retain their type, even if a command cannot use it.
/// An impossibly deep suffix errors before visiting the first creatable target.
///
/// Peel the trailing run of plain object keys off `query`
/// ([`json_path::json_path::Query::pop_last_object_key`]) and evaluate the
/// remaining prefix. Then build all missing branches as detached additions
/// paired with their existing parents. For `$.a.x.y = 5` with `a` present,
/// return parent `["a"]`, key `"x"`, and value `{"y":5}`. Overlapping paths
/// under that key are combined into its value. No document writes occur here.
///
/// `leaf` is the command's own value for SET/MERGE, or a seed (`[]`, `0`, `""`)
/// for commands whose operation needs something to act on. Preparation visits
/// ancestors first to combine overlaps and discard additions below replacements.
#[allow(clippy::too_many_arguments)]
fn prepare_paths<M: Manager>(
    manager: &M,
    mut query: Query,
    root: &M::V,
    leaf: &M::O,
    replace: bool,
    capture_destinations: bool,
    inserts: Option<&mut SmallVec<[TypedUpdate; 1]>>,
    mut visit: impl FnMut(WriteTarget),
) -> RedisResult<PreparedAdditions<M::O>> {
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    let suffix = object_suffix(&mut query);
    let mut resolved = resolve_paths(query, root, &suffix)?;
    let additions = group_creations(
        resolved.pending,
        &mut resolved.targets,
        &suffix,
        leaf.borrow(),
        replace,
        capture_destinations,
        inserts,
    )
    .and_then(|groups| build_additions(manager, groups, leaf));
    // Historical reason for retaining targets; MSET now skips failed triplets:
    // MSET still needs existing targets when preparing additions fails.
    for target in resolved.targets {
        visit(target);
    }
    Ok(additions)
}

fn resolve_paths<V: SelectValue>(
    query: Query,
    root: &V,
    suffix: &PathSlice,
) -> RedisResult<ResolvedPaths> {
    let mut paths = ResolvedPaths::default();
    // Evaluate the prefix on the original document. Re-evaluating a filter
    // after seeding can lose matches or select unrelated new targets.
    let resolution = visit_once_with_paths(query, root, |matched| {
        match paths.resolve_match(matched, suffix) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    });
    if let ControlFlow::Break(error) = resolution {
        return Err(error);
    }
    Ok(paths)
}

impl ResolvedPaths {
    fn resolve_match<V: SelectValue>(
        &mut self,
        matched: CalculationResult<'_, V, PTracker>,
        suffix: &PathSlice,
    ) -> RedisResult<()> {
        let prefix = matched.path_tracker.unwrap();
        let prefix_depth = prefix.elements.len();
        if let Some(target) = walk_suffix(matched.res.as_ref(), suffix, prefix) {
            self.record_target(target, prefix_depth, suffix.len())?;
        }
        Ok(())
    }

    /// The visitor receives the existing path and any remaining keys to create.
    fn record_target(
        &mut self,
        target: SuffixTarget<'_>,
        prefix_depth: usize,
        suffix_len: usize,
    ) -> RedisResult<()> {
        let SuffixTarget {
            parent,
            missing,
            value_type,
            insert_len,
        } = target;
        // Resolve the prefix before checking depth so blocked or unmatched paths
        // keep their replies. MSET handles the depth error explicitly as nil.
        // No target with this suffix can fit. Reject before exposing a
        // target or allocating the remaining creation sites.
        // Parent-dependent limits stay in group_creations: a later existing
        // SET target can discard this creation, even when its depth cannot fit.
        if value_type.is_none() && suffix_len >= MAX_DEPTH {
            return Err(err_recursion_limit_exceeded());
        }
        if value_type.is_none() {
            self.pending.push(PendingCreation {
                target_index: self.targets.len(),
                prefix_depth,
                parent: parent.clone().to_string_path(),
                missing_len: missing.len(),
                insert_len,
            });
        }
        let mut path = parent;
        path.elements
            .extend(missing.iter().cloned().map(PTrackerElement::Key));
        self.targets.push(WriteTarget { path, value_type });
        Ok(())
    }
}

/// Discard replaced descendants, validate depth, and group chains by attachment.
fn group_creations<'a, V: SelectValue>(
    mut pending: Vec<PendingCreation>,
    targets: &mut [WriteTarget],
    suffix: &'a PathSlice,
    leaf: &V,
    replace: bool,
    capture_destinations: bool,
    mut inserts: Option<&mut SmallVec<[TypedUpdate; 1]>>,
) -> RedisResult<Vec<CreationGroup<'a>>> {
    // Selectors can yield descendants before ancestors. Prepare missing branches
    // in prefix-depth order after all replacement targets are known; otherwise
    // a discarded descendant could cause a false error.
    pending.sort_by_key(|creation| creation.prefix_depth);
    let replacements: HashSet<ConcretePath> = if replace && !pending.is_empty() {
        targets
            .iter()
            .filter(|target| target.value_type.is_some())
            .map(|target| target.path.clone().to_string_path())
            .collect()
    } else {
        HashSet::new()
    };
    let mut groups: Vec<CreationGroup<'a>> = Vec::new();
    let mut indices: HashMap<ConcretePath, SmallVec<[usize; 2]>> = HashMap::new();
    let mut leaf_depth = None;
    for PendingCreation {
        target_index,
        parent,
        missing_len,
        insert_len,
        ..
    } in pending
    {
        // Replacing an existing ancestor discards every creation below it.
        if (0..=parent.len()).any(|len| replacements.contains(&parent[..len])) {
            continue;
        }
        let missing = &suffix[suffix.len() - missing_len..];
        let depth = *leaf_depth.get_or_insert_with(|| leaf.calculate_value_depth());
        // Check every creation before building: depth failures take precedence
        // over an incompatible overlap discovered during construction.
        if parent
            .len()
            .saturating_add(missing_len)
            .saturating_add(depth)
            >= MAX_DEPTH
        {
            return Err(err_recursion_limit_exceeded());
        }
        // `missing[0]` is added to `parent`; the rest nest inside it.
        let key = missing[0].as_str();
        let siblings = indices.entry(parent.clone()).or_default();
        let index = if let Some(&index) = siblings.iter().find(|&&i| groups[i].key == key) {
            index
        } else {
            let index = groups.len();
            siblings.push(index);
            if let Some(inserts) = inserts.as_deref_mut() {
                let path = &mut targets[target_index].path;
                // COPY needs the full destination for replies. Reuse its existing path
                // copy here, before take_branch consumes the insertion path.
                let mut copy = capture_destinations.then(|| path.clone());
                inserts.push(TypedUpdate::Add(TypedAddUpdateInfo::take_branch(
                    copy.as_mut().unwrap_or(path),
                    parent.len(),
                    insert_len,
                )));
            }
            groups.push(CreationGroup {
                parent,
                key,
                paths: Vec::new(),
                destination_indices: Vec::new(),
            });
            index
        };
        groups[index].paths.push(&missing[1..]);
        if capture_destinations {
            groups[index].destination_indices.push(target_index);
        }
    }
    // Recursive matches may add siblings. walk_suffix already counted one.
    if let Some(inserts) = inserts {
        for siblings in indices.values().filter(|s| s.len() > 1) {
            for &index in siblings {
                if let TypedUpdate::Add(info) = &mut inserts[index] {
                    info.final_len = info
                        .final_len
                        .and_then(|n| n.checked_add(siblings.len() - 1));
                }
            }
        }
    }
    Ok(groups)
}

/// Build every grouped subtree off-key before any attachment can start.
fn build_additions<M: Manager>(
    manager: &M,
    groups: Vec<CreationGroup<'_>>,
    leaf: &M::O,
) -> PreparedAdditions<M::O> {
    groups
        .into_iter()
        .map(|mut group| {
            // Set ancestor leaves first, then add any descendants to those values.
            group.paths.sort_by_key(|path| path.len());
            group.paths.dedup();
            let value = if group.paths.len() == 1 {
                build_branch(manager, group.paths[0], leaf.clone())?
            } else {
                build_creation_subtree(manager, &group.paths, None, leaf)?
            };
            Ok(Addition {
                parent: group.parent,
                key: group.key.to_owned(),
                value,
                destination_indices: group.destination_indices,
            })
        })
        .collect()
}

/// Construct a single chain on unwind, touching only detached values.
fn build_branch<M: Manager>(manager: &M, keys: &PathSlice, leaf: M::O) -> RedisResult<M::O> {
    let Some((key, rest)) = keys.split_first() else {
        return Ok(leaf);
    };
    let child = build_branch(manager, rest, leaf)?;
    manager.create_object(vec![(key.clone(), child)])
}

/// Build overlapping object paths into one detached subtree, preserving every leaf.
/// Paths are ordered ancestor-first; unrelated fields in object leaves survive.
fn build_creation_subtree<M: Manager>(
    manager: &M,
    paths: &[&PathSlice],
    existing: Option<&M::V>,
    leaf: &M::O,
) -> RedisResult<M::O> {
    let replaces_value = paths.first().is_some_and(|path| path.is_empty());
    let existing = if replaces_value {
        Some(leaf.borrow())
    } else {
        existing
    };
    let mut branches: Vec<(&str, Vec<&PathSlice>)> = Vec::new();
    let mut indices = HashMap::new();
    for path in paths {
        if let Some((name, rest)) = path.split_first() {
            let index = *indices.entry(name.as_str()).or_insert_with(|| {
                branches.push((name, Vec::new()));
                branches.len() - 1
            });
            branches[index].1.push(rest);
        }
    }
    if branches.is_empty() {
        return if replaces_value {
            Ok(leaf.clone())
        } else {
            existing.map_or_else(
                || manager.create_object(Vec::new()),
                |value| Ok(manager.clone_value(value)),
            )
        };
    }
    let mut fields = Vec::new();
    if let Some(value) = existing {
        for (name, child) in value.items().ok_or_else(crate::manager::err_bad_object)? {
            let child = match indices.get(name) {
                Some(&index) => {
                    build_creation_subtree(manager, &branches[index].1, Some(child.as_ref()), leaf)?
                }
                None => manager.clone_value(child.as_ref()),
            };
            fields.push((name.to_owned(), child));
        }
    }
    for (name, paths) in branches {
        if !existing.is_some_and(|value| value.contains_key(name)) {
            fields.push((
                name.to_owned(),
                build_creation_subtree(manager, &paths, None, leaf)?,
            ));
        }
    }
    manager.create_object(fields)
}

/// MSET validates against the initial document without constructing branches;
/// later triplets resolve again after earlier writes on the same key.
/// Stop at the first existing or creatable target; neither needs a second scan.
pub(crate) fn has_write_target<V: SelectValue>(mut query: Query, root: &V) -> RedisResult<bool> {
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    let suffix = object_suffix(&mut query);
    Ok(visit_once_with_paths(query, root, |matched| {
        if walk_suffix(
            matched.res.as_ref(),
            &suffix,
            PTracker {
                elements: Vec::new(),
            },
        )
        .is_some()
        {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break())
}

/// Prepare an absent key's whole document for SET or MERGE, without writing it.
pub(crate) fn prepare_new_document<M: Manager>(
    manager: &M,
    path: &Path,
    value: M::O,
) -> RedisResult<M::O> {
    if *path == JSON_ROOT_PATH {
        return Ok(value);
    }
    if auto_create_enabled() {
        if let Some(keys) = root_key_chain(compile(path.get_path())?)? {
            return nest_in_objects(manager, &keys, value);
        }
    }
    Err(RedisError::Str(
        "ERR new objects must be created at the root",
    ))
}

/// The object-key chain a path addresses from the document root, or `None`
/// when the path is not a plain chain of object keys.
///
/// Used to build a whole new document in one write: there is no document to
/// walk yet, so anything with a wildcard, a filter or an array index cannot be
/// materialized from nothing.
pub(crate) fn root_key_chain(mut query: Query) -> RedisResult<Option<Vec<String>>> {
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    let keys = object_suffix(&mut query);
    // Anything left over is a segment we cannot invent.
    Ok((!keys.is_empty() && query.size() == 0).then_some(keys))
}

/// Build a chain of single-key objects around `value`, outermost key first:
/// `["b", "c"]` with `5` gives `{"b":{"c":5}}`. Empty `keys` returns `value`.
///
/// Lets a deep path be created in a single write, so the depth limit is
/// checked before anything is mutated. Errors if the result would exceed
/// the nesting limit on its own -- the caller cannot check that, since
/// `M::O` is opaque to it.
/// The borrowed value view supplies depth; both backends use the shared limit.
pub(crate) fn nest_in_objects<M: Manager>(
    manager: &M,
    keys: &[String],
    value: M::O,
) -> RedisResult<M::O> {
    check_depth::<M::V>(value.borrow(), keys.len())?;
    build_branch(manager, keys, value)
}

fn check_depth<V: SelectValue>(value: &V, parent_depth: usize) -> RedisResult<()> {
    if parent_depth.saturating_add(value.calculate_value_depth()) >= MAX_DEPTH {
        return Err(err_recursion_limit_exceeded());
    }
    Ok(())
}

/// Attach every prepared branch with one `dict_add`, always onto an existing
/// parent, with the whole missing chain as its value. Depth is checked before
/// mutation, and managers never need to traverse a missing path element.
/// Overlapping sites share one attachment: their branches are combined off-key,
/// and every subtree is built successfully before the first attachment.
/// The outermost missing key and its value are already owned arguments;
/// no detached wrapper needs to be unpacked during attachment.
pub(crate) fn attach_creations<M: Manager>(
    key: &mut M::WriteHolder,
    additions: PreparedAdditions<M::O>,
) -> CreationResult {
    attach_with(additions, |addition| {
        key.dict_add(addition.parent, &addition.key, addition.value)
    })
}

fn attach_with<O>(
    additions: PreparedAdditions<O>,
    mut attach: impl FnMut(Addition<O>) -> RedisResult<bool>,
) -> CreationResult {
    let mut any_created = false;
    let result = (|| {
        for addition in additions? {
            if !attach(addition)? {
                return Err(err_invalid_path());
            }
            any_created = true;
        }
        Ok(())
    })();
    CreationResult {
        any_created,
        result,
    }
}

/// Attachment progress is separate from completion: a later write can fail.
pub(crate) struct CreationResult {
    pub any_created: bool,
    pub result: RedisResult<()>,
}

impl CreationResult {
    /// Finalize partial creation before returning an attachment error. On success,
    /// the command finalizes once its remaining operations have completed.
    pub fn apply_partial_changes_on_error<M: Manager>(
        self,
        manager: &M,
        key: &mut M::WriteHolder,
        ctx: &Context,
        command: &str,
    ) -> RedisResult<bool> {
        if self.any_created && self.result.is_err() {
            let notified = key.notify_keyspace_event(ctx, command);
            manager.apply_changes(ctx);
            notified?;
        }
        self.result.map(|()| self.any_created)
    }
}

/// The reply RedisJSON has always given for a write that matched nothing and
/// could create nothing: an error for a path that could never have worked,
/// otherwise `nil`.
pub(crate) fn nothing_to_write<V: SelectValue>(query: Query, doc: &V) -> RedisResult<RedisValue> {
    validate_legacy_creation_path(query, doc)?;
    Ok(RedisValue::Null)
}

/// Check legacy path restrictions before planning a final-key addition or
/// returning a no-write reply. This does not check whether a parent exists or
/// accepts object keys; `dict_add` validates the parent when applying the plan.
pub(crate) fn validate_legacy_creation_path<V: SelectValue>(
    mut query: Query,
    doc: &V,
) -> RedisResult<()> {
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    if !query.is_static() {
        return Err(RedisError::Str("ERR wrong static path"));
    }
    if query.size() < 1 {
        return Err(RedisError::Str("ERR path must end with object key to set"));
    }
    // A trailing array index is never created, so either it is out of range or
    // an NX is no-oping over a value that is already there.
    if matches!(query.clone().pop_last(), Some((_, JsonPathToken::Number)))
        && calc_once_paths(query, doc).is_empty()
    {
        return Err(RedisError::Str("ERR array index out of range"));
    }
    Ok(())
}

/// Follow a concrete path from `node` and return the document node it
/// addresses, or `None` if any step is missing or hits the wrong container
/// type.
fn node_at<'a, V: SelectValue>(node: &'a V, path: &[String]) -> Option<&'a V> {
    let Some((step, rest)) = path.split_first() else {
        return Some(node);
    };
    let child = match node.get_type() {
        SelectValueType::Object => node.get_key(step)?,
        SelectValueType::Array => node.get_index(step.parse::<usize>().ok()?)?,
        _ => return None,
    };
    match child {
        ValueRef::Borrowed(child) => node_at(child, rest),
        ValueRef::Owned(_) => None,
    }
}

/// What a created leaf starts out as, for the commands that need something of
/// their own type to act on.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Seed<'a> {
    /// Validate all array targets before mutation, reusing the command's operand depth.
    Array { operand_depth: usize },
    /// `JSON.NUMINCRBY` -- `0 + n == n`. `MULTBY`/`POWBY` get no seed at all:
    /// `0 * n` and `0 ^ n` would fabricate a wrong answer.
    Zero { increment: &'a str },
    /// `JSON.STRAPPEND` -- `"" + s == s`
    EmptyString { suffix: &'a str },
}

impl Seed<'_> {
    fn accepts(&self, value_type: SelectValueType) -> bool {
        match self {
            Self::Array { .. } => value_type == SelectValueType::Array,
            Self::Zero { .. } => {
                matches!(value_type, SelectValueType::Long | SelectValueType::Double)
            }
            Self::EmptyString { .. } => value_type == SelectValueType::String,
        }
    }

    const fn as_json(&self) -> &'static str {
        match self {
            Self::Array { .. } => "[]",
            Self::Zero { .. } => "0",
            Self::EmptyString { .. } => "\"\"",
        }
    }

    /// `operand` is the JSON the command is about to apply, for the seeds whose
    /// type constrains it (see [`Seed::check_operand`]). `None` where the command
    /// has already parsed it.
    fn operand(&self) -> Option<&str> {
        match self {
            Self::Array { .. } => None,
            Self::Zero { increment } => Some(increment),
            Self::EmptyString { suffix } => Some(suffix),
        }
    }

    fn check_operand(&self) -> RedisResult<()> {
        let Some(json) = self.operand() else {
            return Ok(());
        };
        let value: Value = serde_json::from_str(json)?;
        match self {
            // A created leaf is `0`, so only a number can be added to it.
            Self::Zero { .. } if !matches!(value, Value::Number(_)) => {
                Err(RedisError::Str("bad input number"))
            }
            Self::EmptyString { .. } if !matches!(value, Value::String(_)) => {
                Err(err_json("string"))
            }
            _ => Ok(()),
        }
    }

    fn check_array_depth(&self, paths: &[Option<Vec<String>>]) -> RedisResult<()> {
        if let Self::Array { operand_depth } = self {
            for path in paths.iter().flatten() {
                validate_array_depth(path.len(), *operand_depth)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_array_depth(target_depth: usize, operand_depth: usize) -> RedisResult<()> {
    if target_depth + 1 + operand_depth >= MAX_DEPTH {
        return Err(err_recursion_limit_exceeded());
    }
    Ok(())
}

/// Whether [`seed_missing_paths_compiled`], with auto-creation enabled, would create
/// anything for the path whose segments are `steps` (see
/// [`json_path::json_path::Query::write_steps`]) in `root`: whether some match of the
/// path without its trailing object keys is an object chain that lacks one of those
/// keys. Only those keys are ever created ([`object_suffix`]), and a match blocked by a
/// non-object on them is skipped, as [`walk_suffix`] does.
///
/// When this is false, that function creates nothing and returns the targets the path
/// selects with auto-creation disabled, so a seeded command may apply its operation in
/// one walk as it does then. Read-only; builds no paths, and stops at the first match
/// that needs creating.
pub(crate) fn needs_creation<V: SelectValue>(root: &V, steps: &[WriteStep<'_>]) -> bool {
    let keys = steps
        .iter()
        .rev()
        .take_while(|step| creatable_key(step).is_some())
        .count();
    if keys == 0 {
        return false;
    }
    let (prefix, suffix) = steps.split_at(steps.len() - keys);
    any_match(root, prefix, &mut |node| lacks_suffix(node, suffix))
}

/// The object key a step names, when [`object_suffix`] would peel it off the path.
fn creatable_key<'a>(step: &WriteStep<'a>) -> Option<&'a str> {
    match *step {
        WriteStep::Key(key) => Some(key),
        WriteStep::Keys([key]) => Some(&**key),
        _ => None,
    }
}

/// Whether `found` holds for some node `steps` selects below `node`, in match order.
fn any_match<V: SelectValue, F: FnMut(&V) -> bool>(
    node: &V,
    steps: &[WriteStep<'_>],
    found: &mut F,
) -> bool {
    let Some((step, rest)) = steps.split_first() else {
        return found(node);
    };
    let len = match node.get_type() {
        SelectValueType::Array => node.len().unwrap_or(0),
        SelectValueType::Object => 0,
        _ => return false,
    };
    let is_object = node.get_type() == SelectValueType::Object;
    match *step {
        WriteStep::Key(key) => is_object && at_key(node, key, rest, found),
        WriteStep::Keys(keys) => is_object && keys.iter().any(|key| at_key(node, key, rest, found)),
        WriteStep::All if is_object => node
            .values()
            .is_some_and(|mut children| children.any(|child| any_match(&*child, rest, found))),
        WriteStep::All => (0..len).any(|i| at_index(node, i, rest, found)),
        WriteStep::Indexes(_) | WriteStep::Range { .. } if is_object => false,
        WriteStep::Indexes(indexes) => indexes
            .iter()
            .any(|&index| at_index(node, abs_index(index, len), rest, found)),
        WriteStep::Range { start, end, step } => {
            range_indexes(start, end, step, len).any(|i| at_index(node, i, rest, found))
        }
    }
}

/// [`any_match`] at member `key` of the object `node` (nothing if absent).
fn at_key<V: SelectValue, F: FnMut(&V) -> bool>(
    node: &V,
    key: &str,
    rest: &[WriteStep<'_>],
    found: &mut F,
) -> bool {
    node.get_key(key)
        .is_some_and(|child| any_match(&*child, rest, found))
}

/// [`any_match`] at element `i` of the array `node` (nothing if out of range).
fn at_index<V: SelectValue, F: FnMut(&V) -> bool>(
    node: &V,
    i: usize,
    rest: &[WriteStep<'_>],
    found: &mut F,
) -> bool {
    node.get_index(i)
        .is_some_and(|child| any_match(&*child, rest, found))
}

/// Whether following the object keys of `suffix` from `node` reaches an object that
/// lacks the next key (see [`walk_suffix`]).
fn lacks_suffix<V: SelectValue>(mut node: &V, suffix: &[WriteStep<'_>]) -> bool {
    for key in suffix.iter().filter_map(creatable_key) {
        if node.get_type() != SelectValueType::Object {
            return false;
        }
        match node.get_key(key) {
            Some(ValueRef::Borrowed(child)) => node = child,
            // A synthesized value has no address in the document.
            Some(ValueRef::Owned(_)) => return false,
            None => return true,
        }
    }
    false
}

/// Create the missing object levels of `path` and leave `seed` at each new
/// leaf, so the command that follows needs no change of its own.
///
/// Three things are deliberately left alone:
///
/// - the config being off, in which case this creates nothing;
/// - an absent key, since only `JSON.SET`/`JSON.MSET`/`JSON.MERGE` create a
///   document;
/// - a path that already resolves, so a match of the wrong type still gets the
///   command's own reply for it rather than being overwritten with a seed.
///
/// Returns concrete targets captured before mutation, including wrong-type
/// matches as `None`. Array operands are checked at their final depth before
/// seeding; `create` disables creation for MULTBY/POWBY and nonzero ARRINSERT.
/// The `create` guard lives in the command handlers.
pub(crate) fn seed_missing_paths<M: Manager>(
    manager: &M,
    key: &mut M::WriteHolder,
    ctx: &Context,
    command: &str,
    path: &str,
    seed: Seed<'_>,
) -> RedisResult<Vec<Option<Vec<String>>>> {
    key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
    let query = compile(path)?;
    seed_missing_paths_compiled(manager, key, ctx, command, query, seed)
}

/// [`seed_missing_paths`] for a path the caller has already compiled.
pub(crate) fn seed_missing_paths_compiled<M: Manager>(
    manager: &M,
    key: &mut M::WriteHolder,
    ctx: &Context,
    command: &str,
    query: Query,
    seed: Seed<'_>,
) -> RedisResult<Vec<Option<Vec<String>>>> {
    let root = key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    if !auto_create_enabled() {
        let paths = calc_once_with_paths(query, root)
            .into_iter()
            .map(|matched| {
                seed.accepts(matched.res.get_type())
                    // SAFETY: we know that the path tracker is not None
                    .then(|| matched.path_tracker.unwrap().to_string_path())
            })
            .collect::<Vec<_>>();
        seed.check_array_depth(&paths)?;
        return Ok(paths);
    }
    // Parse the seed once for detached preparation; a seed cannot fail to parse.
    let value = manager.from_str(seed.as_json(), Format::JSON, true, None)?;
    let mut paths = Vec::new();
    let additions = prepare_paths(manager, query, root, &value, false, false, None, |target| {
        paths.push(
            target
                .value_type
                .is_none_or(|value_type| seed.accepts(value_type))
                .then(|| target.path.to_string_path()),
        );
    })?;
    seed.check_array_depth(&paths)?;
    if additions.as_ref().is_ok_and(Vec::is_empty) {
        return Ok(paths);
    }
    // Checked only here, where a seed is about to be written: a command that
    // creates nothing keeps whatever reply it has always given for an operand
    // it cannot use.
    seed.check_operand()?;
    if let Seed::Zero { increment } = &seed {
        validate_increments(root, &paths, increment)?;
    }
    attach_creations::<M>(key, additions)
        .apply_partial_changes_on_error(manager, key, ctx, command)?;
    Ok(paths)
}

fn validate_increments<V: SelectValue>(
    root: &V,
    paths: &[Option<Vec<String>>],
    increment: &str,
) -> RedisResult<()> {
    use crate::number::number_op_result;
    use ijson::IValue;

    let operand: Value = serde_json::from_str(increment)?;
    let zero = IValue::from(0);
    let mut values: HashMap<_, IValue> = HashMap::new();
    for path in paths.iter().flatten() {
        let result = if let Some(value) = values.get(path) {
            number_op_result(value, &operand, i128::checked_add, |a, b| a + b)
        } else if let Some(value) = node_at(root, path) {
            number_op_result(value, &operand, i128::checked_add, |a, b| a + b)
        } else {
            number_op_result(&zero, &operand, i128::checked_add, |a, b| a + b)
        }?;
        values.insert(path, result.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ivalue_manager::RedisIValueJsonKeyManager;
    use ijson::IValue;

    fn doc(json: &str) -> IValue {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn numeric_targets_keep_match_order_and_duplicates() {
        let root = doc(r#"[1,"2",3.5]"#);
        let targets = prepare_num_op(compile("$[2,1,0,2]").unwrap(), &root);
        let values: Vec<_> = targets
            .iter()
            .map(|target| {
                target
                    .as_ref()
                    .map(|(update, value)| (update.path(), value.as_ref()))
            })
            .collect();
        use PTrackerElement::Index;
        assert_eq!(
            values,
            vec![
                Some((&[Index(2)][..], &doc("3.5"))),
                None,
                Some((&[Index(0)][..], &doc("1"))),
                Some((&[Index(2)][..], &doc("3.5"))),
            ]
        );
    }

    fn manager() -> RedisIValueJsonKeyManager<'static> {
        RedisIValueJsonKeyManager {
            phantom: std::marker::PhantomData,
        }
    }

    fn prepare(path: &str, root: &IValue, leaf: &IValue) -> RedisResult<Vec<Addition<IValue>>> {
        prepare_paths(
            &manager(),
            compile(path)?,
            root,
            leaf,
            false,
            false,
            None,
            |_| {},
        )?
    }

    fn copy_plan(
        root: &IValue,
        path: &str,
        value: &IValue,
        option: SetOptions,
        source: Option<&[PTrackerElement]>,
        auto_create: bool,
    ) -> RedisResult<CopyPlan<IValue>> {
        let (prepared, trackers) = prepare_copy(
            &manager(),
            root,
            compile(path)?,
            value,
            option,
            source,
            auto_create,
        )?;
        build_copy_plan(root, value, prepared, trackers)
    }

    fn concrete(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    struct CopyTestWriter {
        root: IValue,
        outcomes: std::collections::VecDeque<RedisResult<bool>>,
        calls: usize,
    }

    impl CopyTestWriter {
        fn write(&mut self) -> RedisResult<bool> {
            self.calls += 1;
            let result = self.outcomes.pop_front().expect("unexpected write");
            if matches!(result, Ok(true)) {
                self.root = doc("null");
            }
            result
        }
    }

    // Prepared COPY execution must not read the destination to format replies.
    macro_rules! unused_copy_methods {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty; )*) => {
            $(fn $name(&mut self, $($arg: $ty),*) -> $ret {
                panic!("unexpected COPY call: {}", stringify!($name))
            })*
        };
    }

    impl WriteHolder<IValue, IValue> for CopyTestWriter {
        fn get_value_with_key(
            &mut self,
        ) -> RedisResult<(&redis_module::RedisString, Option<&mut IValue>)> {
            panic!("prepared COPY must not re-read the destination")
        }
        fn set_value(&mut self, _path: Vec<String>, _value: IValue) -> RedisResult<bool> {
            self.write()
        }
        fn dict_add(
            &mut self,
            _path: Vec<String>,
            _key: &str,
            _value: IValue,
        ) -> RedisResult<bool> {
            self.write()
        }
        fn arr_pop<C: FnOnce(Option<&IValue>) -> RedisResult>(
            &mut self,
            _path: Vec<String>,
            _index: i64,
            _callback: C,
        ) -> RedisResult {
            panic!("unexpected arr_pop")
        }
        unused_copy_methods! {
            delete() -> RedisResult<()>;
            merge_value(_path: Vec<String>, _value: IValue) -> RedisResult<bool>;
            delete_path(_path: Vec<String>) -> RedisResult<bool>;
            incr_by(_path: Vec<String>, _num: &str) -> RedisResult<serde_json::Number>;
            mult_by(_path: Vec<String>, _num: &str) -> RedisResult<serde_json::Number>;
            pow_by(_path: Vec<String>, _num: &str) -> RedisResult<serde_json::Number>;
            bool_toggle(_path: Vec<String>) -> RedisResult<bool>;
            str_append(_path: Vec<String>, _value: String) -> RedisResult<usize>;
            arr_append(_path: Vec<String>, _args: Vec<IValue>, _depth: usize) -> RedisResult<usize>;
            arr_insert(_path: Vec<String>, _args: &[IValue], _index: i64) -> RedisResult<usize>;
            arr_insert_with_depth(_path: Vec<String>, _args: &[IValue], _index: i64, _depth: usize) -> RedisResult<usize>;
            arr_trim(_path: Vec<String>, _start: i64, _stop: i64) -> RedisResult<usize>;
            clear(_path: Vec<String>) -> RedisResult<usize>;
            notify_keyspace_event(_ctx: &Context, _command: &str) -> RedisResult<()>;
        }
    }

    fn key_target(path: &[&str]) -> PTracker {
        PTracker {
            elements: path
                .iter()
                .map(|key| PTrackerElement::Key((*key).into()))
                .collect(),
        }
    }

    fn indexed_paths(trackers: &[PTracker], indices: &[usize]) -> Vec<ConcretePath> {
        indices
            .iter()
            .map(|&index| trackers[index].clone().to_string_path())
            .collect()
    }

    #[test]
    fn copy_execution_continues_after_false_and_error_and_marks_all_failed_leaves() {
        let plan = CopyPlan {
            trackers: vec![
                key_target(&["c"]),
                key_target(&["last"]),
                key_target(&["b"]),
                key_target(&["new", "x"]),
                key_target(&["a"]),
                key_target(&["new", "y"]),
            ],
            replacement_indices: vec![4, 2, 0],
            creations: vec![
                CopyCreation {
                    addition: addition(&[], "new", r#"{"x":null,"y":null}"#),
                    destination_indices: vec![3, 5],
                },
                CopyCreation {
                    addition: addition(&[], "last", "null"),
                    destination_indices: vec![1],
                },
            ],
        };
        let mut destination = CopyTestWriter {
            root: doc(r#"{"a":0,"b":0,"c":0}"#),
            outcomes: [
                Ok(false),
                Err(err_invalid_path()),
                Ok(true),
                Err(err_invalid_path()),
                Ok(true),
            ]
            .into(),
            calls: 0,
        };
        let (replies, any_written) =
            apply_copy::<IValue, IValue>(&mut destination, plan, &doc("null")).unwrap();
        assert_eq!(destination.calls, 5);
        assert!(any_written);
        let expected: Vec<_> = [
            ("$['c']", RedisValue::BulkString("null".into())),
            ("$['last']", RedisValue::BulkString("null".into())),
            ("$['b']", RedisValue::Null),
            ("$['new']['x']", RedisValue::Null),
            ("$['a']", RedisValue::Null),
            ("$['new']['y']", RedisValue::Null),
        ]
        .into_iter()
        .map(|(path, value)| (path.into(), value))
        .collect();
        assert_eq!(replies, expected);
    }

    #[test]
    fn copy_reports_success_only_when_a_replacement_or_creation_succeeds() {
        for (replacement, creation) in [
            (Ok(false), Err(err_invalid_path())),
            (Err(err_invalid_path()), Ok(false)),
            (Ok(true), Ok(false)),
            (Ok(false), Ok(true)),
        ] {
            let replacement_written = matches!(replacement, Ok(true));
            let creation_written = matches!(creation, Ok(true));
            let before = doc(r#"{"a":0}"#);
            let mut destination = CopyTestWriter {
                root: before.clone(),
                outcomes: [replacement, creation].into(),
                calls: 0,
            };
            let plan = CopyPlan {
                trackers: vec![key_target(&["new"]), key_target(&["a"])],
                replacement_indices: vec![1],
                creations: vec![CopyCreation {
                    addition: addition(&[], "new", "5"),
                    destination_indices: vec![0],
                }],
            };
            let (replies, any_written) =
                apply_copy::<IValue, IValue>(&mut destination, plan, &doc("5")).unwrap();
            assert_eq!(any_written, replacement_written || creation_written);
            assert_eq!(destination.calls, 2);
            assert_eq!(
                replies,
                vec![
                    copy_reply("$['new']".into(), "5".into(), creation_written),
                    copy_reply("$['a']".into(), "5".into(), replacement_written),
                ]
            );
            if !any_written {
                assert_eq!(destination.root, before);
            }
        }
    }

    #[test]
    fn copy_serializes_all_creation_replies_before_any_write() {
        let mut destination = CopyTestWriter {
            root: doc(r#"{"a":0}"#),
            outcomes: [].into(),
            calls: 0,
        };
        // A deliberately invalid prepared branch makes reply serialization fail
        // after a valid replacement reply has already been prepared.
        let plan = CopyPlan {
            trackers: vec![key_target(&["a"]), key_target(&["new", "missing"])],
            replacement_indices: vec![0],
            creations: vec![CopyCreation {
                addition: addition(&[], "new", "{}"),
                destination_indices: vec![1],
            }],
        };
        assert!(apply_copy::<IValue, IValue>(&mut destination, plan, &doc("5")).is_err());
        assert_eq!(destination.calls, 0);
        assert_eq!(destination.root, doc(r#"{"a":0}"#));
    }

    #[test]
    fn copy_formats_all_array_paths_before_writing() {
        let mut destination = CopyTestWriter {
            root: doc("[0,0]"),
            outcomes: [Ok(true), Ok(false)].into(),
            calls: 0,
        };
        let plan = CopyPlan {
            replacement_indices: vec![1, 0],
            trackers: (0..2)
                .rev()
                .map(|index| PTracker {
                    elements: vec![PTrackerElement::Index(index)],
                })
                .collect(),
            creations: Vec::new(),
        };
        let (replies, any_written) =
            apply_copy::<IValue, IValue>(&mut destination, plan, &doc("5")).unwrap();
        assert!(any_written);
        assert_eq!(
            replies,
            vec![
                copy_reply("$[1]".into(), "5".into(), false),
                copy_reply("$[0]".into(), "5".into(), true)
            ]
        );
        assert_eq!(destination.calls, 2);
    }

    #[test]
    fn shared_preparation_preserves_set_deduplication_and_nx_xx() {
        let root = doc(r#"{"a":1}"#);
        for auto_create in [false, true] {
            for option in [
                SetOptions::None,
                SetOptions::NotExists,
                SetOptions::AlreadyExists,
            ] {
                let prepared = prepare_set_with(
                    &manager(),
                    &root,
                    compile("$['a','a']").unwrap(),
                    &doc("5"),
                    option,
                    auto_create,
                    None,
                );
                if option == SetOptions::NotExists && !auto_create {
                    assert!(prepared.is_err(), "SET rejects dynamic legacy additions");
                    continue;
                }
                let prepared = prepared.unwrap();
                let expected = if option == SetOptions::NotExists {
                    0
                } else {
                    1
                };
                assert_eq!(prepared.updates.len(), expected, "SET deduplicates matches");
                assert!(prepared.additions.unwrap().is_empty());
                assert_eq!(
                    prepared.has_existing_targets,
                    auto_create && option != SetOptions::AlreadyExists
                );
            }
        }
    }

    #[test]
    fn set_preparation_keeps_targets_when_branch_building_fails() {
        let root = doc(r#"{"a":{},"other":{"a":{"a":1}}}"#);
        let before = root.clone();
        let mut existing = Vec::new();
        let additions = prepare_paths(
            &manager(),
            compile("$..a.a").unwrap(),
            &root,
            &doc("5"),
            true,
            false,
            None,
            |target| {
                if target.value_type.is_some() {
                    existing.push(target.path.to_string_path());
                }
            },
        )
        .unwrap();
        assert_eq!(
            additions.unwrap_err().to_string(),
            crate::manager::err_bad_object().to_string()
        );
        assert_eq!(existing, vec![concrete(&["other", "a", "a"])]);
        assert_eq!(root, before);
    }

    #[test]
    fn copy_plan_skips_self_after_set_pruning_and_removes_duplicates() {
        let root = doc(r#"{"a":{"child":1,"x":2},"b":2}"#);
        let source = [PTrackerElement::Key("a".into())];
        for auto_create in [false, true] {
            let plan = copy_plan(
                &root,
                "$..['a','child','child']",
                &doc(r#"{"child":1,"x":2}"#),
                SetOptions::None,
                Some(&source),
                auto_create,
            )
            .unwrap();
            assert!(plan.replacement_indices.is_empty() && plan.creations.is_empty());
            let plan = copy_plan(
                &root,
                "$..['a','child','child']",
                &doc(r#"{"child":1,"x":2}"#),
                SetOptions::None,
                None,
                auto_create,
            )
            .unwrap();
            assert_eq!(
                indexed_paths(&plan.trackers, &plan.replacement_indices),
                vec![concrete(&["a"])]
            );
            let plan = copy_plan(
                &root,
                "$['a','b','b']",
                &doc(r#"{"child":1,"x":2}"#),
                SetOptions::None,
                Some(&source),
                auto_create,
            )
            .unwrap();
            assert_eq!(
                indexed_paths(&plan.trackers, &plan.replacement_indices),
                vec![concrete(&["b"])]
            );
        }
    }

    #[test]
    fn copy_plan_uses_set_pruning_for_special_object_keys() {
        let root = doc(r#"{"a":{"b":1},"a,b":2,"":3}"#);
        for auto_create in [false, true] {
            let plan = copy_plan(
                &root,
                "$..*",
                &doc("5"),
                SetOptions::None,
                None,
                auto_create,
            )
            .unwrap();
            let mut expected = calc_once_paths(compile("$..*").unwrap(), &root);
            prepare_paths_for_updating(&mut expected);
            let mut seen = HashSet::new();
            expected.retain(|path| seen.insert(path.clone()));
            assert_eq!(
                indexed_paths(&plan.trackers, &plan.replacement_indices),
                expected
            );
        }
    }

    #[test]
    fn copy_plan_conditions_and_disabled_creation_follow_set() {
        let root = doc(r#"{"items":[{"x":null},{}]}"#);
        let value = doc("5");
        for auto_create in [false, true] {
            let plan = copy_plan(
                &root,
                "$.items[*].x",
                &value,
                SetOptions::AlreadyExists,
                None,
                auto_create,
            )
            .unwrap();
            assert_eq!(
                indexed_paths(&plan.trackers, &plan.replacement_indices),
                vec![concrete(&["items", "0", "x"])]
            );
            assert!(plan.creations.is_empty());
        }
        let plan = copy_plan(&root, "$.items[*].x", &value, SetOptions::None, None, false).unwrap();
        assert_eq!(plan.replacement_indices.len(), 1);
        assert!(plan.creations.is_empty());
        let plan = copy_plan(&root, "$.items[*].x", &value, SetOptions::None, None, true).unwrap();
        assert_eq!(plan.replacement_indices.len(), 1);
        assert_eq!(
            indexed_paths(&plan.trackers, &plan.creations[0].destination_indices),
            vec![concrete(&["items", "1", "x"])]
        );
        let plan = copy_plan(
            &root,
            "$.items[*].x",
            &value,
            SetOptions::NotExists,
            None,
            true,
        )
        .unwrap();
        assert!(plan.replacement_indices.is_empty());
        assert_eq!(plan.creations.len(), 1);
        // Disabled auto-creation retains SET's static-path restriction for additions.
        assert!(copy_plan(
            &root,
            "$.items[*].x",
            &value,
            SetOptions::NotExists,
            None,
            false
        )
        .is_err());
        let plan = copy_plan(
            &root,
            "$.items[0].x",
            &value,
            SetOptions::NotExists,
            None,
            false,
        )
        .unwrap();
        assert!(plan.replacement_indices.is_empty() && plan.creations.is_empty());
        let plan = copy_plan(
            &root,
            "$.items[1].x",
            &value,
            SetOptions::NotExists,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            plan.creations[0].addition,
            addition(&["items", "1"], "x", "5")
        );
    }

    #[test]
    fn creation_groups_carry_only_their_own_copy_destinations() {
        let root = doc(r#"{"items":[{},3,{}, {"v":0}]}"#);
        let before = root.clone();
        let value = doc("5");
        let query = compile("$.items[2,1,0,2,3].v").unwrap();
        let mut matches = Vec::new();
        let prepared = prepare_set_with(
            &manager(),
            &root,
            query.clone(),
            &value,
            SetOptions::None,
            true,
            Some(&mut matches),
        )
        .unwrap();
        let additions = prepared.additions.unwrap();
        assert_eq!(additions.len(), 2);
        assert_eq!(
            indexed_paths(&matches, &additions[0].destination_indices),
            vec![
                concrete(&["items", "2", "v"]),
                concrete(&["items", "2", "v"]),
            ]
        );
        assert_eq!(
            indexed_paths(&matches, &additions[1].destination_indices),
            vec![concrete(&["items", "0", "v"])]
        );
        assert_eq!(
            matches[additions[0].destination_indices[0]].elements[1],
            PTrackerElement::Index(2)
        );
        let plan = copy_plan(
            &root,
            "$.items[2,1,0,2,3].v",
            &value,
            SetOptions::None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.replacement_indices, vec![3]);
        assert_eq!(plan.creations[0].destination_indices, vec![0]);
        assert_eq!(plan.creations[1].destination_indices, vec![1]);
        assert_eq!(plan.creations[0].destination_indices.len(), 1);
        assert_eq!(plan.creations[1].destination_indices.len(), 1);
        // SET builds the same branches without collecting reply paths.
        let set = prepare_set_with(
            &manager(),
            &root,
            query,
            &value,
            SetOptions::None,
            true,
            None,
        )
        .unwrap();
        assert_eq!(set.inserts.len(), 2);
        for (insert, expected) in set.inserts.iter().zip(&matches) {
            let TypedUpdate::Add(info) = insert else {
                panic!("expected insertion")
            };
            assert_eq!(&info.path, expected);
            assert_eq!(info.final_len.unwrap().get(), 1);
        }
        for (copy, set) in additions.into_iter().zip(set.additions.unwrap()) {
            assert_eq!(
                (copy.parent, copy.key, copy.value),
                (set.parent, set.key, set.value)
            );
            assert!(set.destination_indices.is_empty());
        }
        assert_eq!(root, before);
    }

    #[test]
    fn copy_creation_indices_stay_valid_when_nx_skips_existing_targets() {
        let root = doc(r#"{"items":[{},3,{}, {"v":0}]}"#);
        let plan = copy_plan(
            &root,
            "$.items[3,2,1,0,2].v",
            &doc("5"),
            SetOptions::NotExists,
            None,
            true,
        )
        .unwrap();
        assert!(plan.replacement_indices.is_empty());
        assert_eq!(plan.creations[0].destination_indices, vec![1]);
        assert_eq!(plan.creations[1].destination_indices, vec![2]);
        assert_eq!(plan.creations.len(), 2);
        assert_eq!(
            indexed_paths(&plan.trackers, &plan.creations[0].destination_indices),
            vec![concrete(&["items", "2", "v"])]
        );
        assert_eq!(
            indexed_paths(&plan.trackers, &plan.creations[1].destination_indices),
            vec![concrete(&["items", "0", "v"])]
        );
    }

    #[test]
    fn copy_plan_preserves_creation_destinations_and_skips_replaced_children() {
        let root = doc(r#"{"a":{}}"#);
        let before = root.clone();
        let plan = copy_plan(&root, "$..a.a.b", &doc("5"), SetOptions::None, None, true).unwrap();
        assert_eq!(plan.creations.len(), 1);
        assert_eq!(
            plan.creations[0].addition,
            addition(&["a"], "a", r#"{"b":5,"a":{"b":5}}"#)
        );
        assert_eq!(
            indexed_paths(&plan.trackers, &plan.creations[0].destination_indices),
            vec![concrete(&["a", "a", "b"]), concrete(&["a", "a", "a", "b"])]
        );
        assert_eq!(root, before);
        let root = doc(r#"{"a":{"a":{}}}"#);
        let plan = copy_plan(&root, "$..a.a", &doc("5"), SetOptions::None, None, true).unwrap();
        assert_eq!(
            indexed_paths(&plan.trackers, &plan.replacement_indices),
            vec![concrete(&["a", "a"])]
        );
        assert!(plan.creations.is_empty());
        let source = [
            PTrackerElement::Key("a".into()),
            PTrackerElement::Key("a".into()),
        ];
        let plan = copy_plan(
            &root,
            "$..a.a",
            &doc("{}"),
            SetOptions::None,
            Some(&source),
            true,
        )
        .unwrap();
        assert!(plan.replacement_indices.is_empty());
        assert!(
            plan.creations.is_empty(),
            "skipping an existing ancestor must not resurrect discarded creations"
        );
    }

    #[test]
    fn copy_plan_assigns_reply_paths_to_their_creation_branch() {
        let root = doc(r#"{"items":[{},{}]}"#);
        let plan = copy_plan(
            &root,
            "$.items[*].a.b",
            &doc("5"),
            SetOptions::None,
            None,
            true,
        )
        .unwrap();
        assert!(plan.replacement_indices.is_empty());
        assert_eq!(plan.creations.len(), 2);
        for (index, creation) in plan.creations.iter().enumerate() {
            assert_eq!(
                creation.addition.parent,
                concrete(&["items", &index.to_string()])
            );
            assert_eq!(creation.addition.key, "a");
            assert_eq!(creation.addition.value, doc(r#"{"b":5}"#));
            assert_eq!(
                indexed_paths(&plan.trackers, &creation.destination_indices),
                vec![concrete(&["items", &index.to_string(), "a", "b"])]
            );
        }
    }

    #[test]
    fn copy_plan_validates_all_replacements_before_returning() {
        let mut nested = serde_json::json!({"target": 0});
        for _ in 0..30 {
            nested = serde_json::json!({"child": nested});
        }
        let root: IValue =
            serde_json::from_value(serde_json::json!({"target":0,"deep":nested})).unwrap();
        let before = root.clone();
        let mut value = serde_json::json!(5);
        for _ in 0..100 {
            value = serde_json::json!({"child":value});
        }
        let value: IValue = serde_json::from_value(value).unwrap();
        for auto_create in [false, true] {
            let error = copy_plan(
                &root,
                "$..target",
                &value,
                SetOptions::None,
                None,
                auto_create,
            )
            .err()
            .expect("the shallow write must not hide the deep failure");
            assert!(error.to_string().contains("recursion limit"));
            assert_eq!(root, before);
        }
    }

    #[test]
    fn copy_plan_validates_creations_even_with_valid_replacements() {
        let mut nested = serde_json::json!({});
        for _ in 0..30 {
            nested = serde_json::json!({"child":nested});
        }
        let root: IValue =
            serde_json::from_value(serde_json::json!({"target":0,"deep":nested})).unwrap();
        let before = root.clone();
        let mut value = serde_json::json!(5);
        for _ in 0..100 {
            value = serde_json::json!({"child":value});
        }
        let value: IValue = serde_json::from_value(value).unwrap();
        assert!(copy_plan(&root, "$..target", &value, SetOptions::None, None, true).is_err());
        assert_eq!(root, before);
        assert!(copy_plan(
            &doc(r#"{"a":{}}"#),
            "$..a.a",
            &doc("5"),
            SetOptions::None,
            None,
            true
        )
        .is_err());
    }

    #[test]
    fn copy_plan_validates_projection_indices_and_skipped_targets() {
        let root = doc(r#"{"items":[1],"a":5}"#);
        for auto_create in [false, true] {
            assert!(copy_plan(
                &root,
                "$.a + 1",
                &doc("5"),
                SetOptions::None,
                None,
                auto_create
            )
            .is_err());
            let plan = copy_plan(
                &root,
                "$.items[9]",
                &doc("5"),
                SetOptions::AlreadyExists,
                None,
                auto_create,
            )
            .unwrap();
            assert!(plan.replacement_indices.is_empty() && plan.creations.is_empty());
            assert!(copy_plan(
                &root,
                "$.items[9]",
                &doc("5"),
                SetOptions::None,
                None,
                auto_create
            )
            .is_err());
            let plan = copy_plan(
                &root,
                "$",
                &doc("5"),
                SetOptions::None,
                Some(&[]),
                auto_create,
            )
            .unwrap();
            assert!(plan.replacement_indices.is_empty() && plan.creations.is_empty());
        }
    }

    fn prepare_missing(path: &str, json: &str) -> Vec<Addition<IValue>> {
        prepare(path, &doc(json), &doc("5")).unwrap()
    }

    /// The reply a command gives once nothing was matched and nothing planned.
    fn no_write(path: &str, json: &str) -> String {
        match nothing_to_write(compile(path).unwrap(), &doc(json)) {
            Ok(reply) => format!("{reply:?}"),
            Err(e) => e.to_string(),
        }
    }

    /// Compile `path` until the compiled-path cache has lowered it, so its one-walk
    /// segments are available.
    fn with_write_steps(path: &str, f: impl FnOnce(&[WriteStep<'_>])) {
        for _ in 0..4 {
            let mut query = compile(path).unwrap();
            if let Some(steps) = query.write_steps() {
                f(&steps);
                return;
            }
            let _ = calc_once_paths(compile(path).unwrap(), &IValue::NULL);
        }
        panic!("{path}: no one-walk form");
    }

    /// `needs_creation` agrees with what preparation would attach, for each seed.
    #[test]
    fn needs_creation_matches_preparation() {
        let cases: &[(&str, &str, bool)] = &[
            // Every target exists, whatever its type.
            ("$.a.b", r#"{"a":{"b":1}}"#, false),
            ("$.a.b", r#"{"a":{"b":"s"}}"#, false),
            // A missing trailing key, and a missing intermediate one.
            ("$.a.b", r#"{"a":{}}"#, true),
            ("$.a.b.c", r#"{"a":{}}"#, true),
            ("$.a.b", "{}", true),
            // A non-object on the suffix blocks the match: nothing to create.
            ("$.a.b", r#"{"a":5}"#, false),
            ("$.a.b.c", r#"{"a":{"b":[1]}}"#, false),
            ("$.a.b", "[1]", false),
            // A missing key before a fan-out is no match, not a creation.
            ("$.x.*.b", r#"{"a":{}}"#, false),
            // A union repeat: the union itself is never created, a key below it is.
            ("$['a','a']", r#"{"a":1}"#, false),
            ("$['a','a']", "{}", false),
            ("$['a','a'].b", r#"{"a":{}}"#, true),
            // A wildcard prefix over objects with the key present and missing.
            ("$.*.b", r#"{"x":{"b":1},"y":{"b":2}}"#, false),
            ("$.*.b", r#"{"x":{"b":1},"y":{}}"#, true),
            ("$.*.b", r#"{"x":{"b":1},"y":3}"#, false),
            ("$[*].b", r#"[{"b":1},{"c":2}]"#, true),
            ("$[*].b", r#"[{"b":1},[],5]"#, false),
            // Indexes and slices in the prefix, in and out of range.
            ("$[0].b", r#"[{"b":1},{}]"#, false),
            ("$[1].b", r#"[{"b":1},{}]"#, true),
            ("$[-1].b", r#"[{"b":1},{}]"#, true),
            ("$[5].b", r#"[{"b":1},{}]"#, false),
            ("$[0,1].b", r#"[{"b":1},{}]"#, true),
            ("$[0:1].b", r#"[{"b":1},{}]"#, false),
            ("$[0:2].b", r#"[{"b":1},{}]"#, true),
            // No trailing object key: nothing can be created.
            ("$.a[0]", r#"{"a":[]}"#, false),
            ("$.a.*", r#"{"a":{}}"#, false),
            ("$", "{}", false),
        ];
        for &(path, json, expected) in cases {
            let root = doc(json);
            with_write_steps(path, |steps| {
                assert_eq!(needs_creation(&root, steps), expected, "{path} on {json}");
            });
            for seed in ["[]", "0", "\"\""] {
                let prepared = prepare(path, &root, &doc(seed));
                let creates = !matches!(prepared, Ok(additions) if additions.is_empty());
                assert_eq!(creates, expected, "{path} on {json}, seed {seed}");
            }
        }
    }

    /// An impossibly deep missing suffix needs creating: preparation then fails with
    /// the recursion limit, which the two-phase path reports.
    #[test]
    fn needs_creation_for_an_impossibly_deep_suffix() {
        let suffix = (0..MAX_DEPTH)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(".");
        let path = format!("$.a.{suffix}");
        let root = doc(r#"{"a":{}}"#);
        with_write_steps(&path, |steps| assert!(needs_creation(&root, steps)));
        assert!(prepare(&path, &root, &doc("0")).is_err());
    }

    fn addition(parent: &[&str], key: &str, json: &str) -> Addition<IValue> {
        Addition {
            parent: parent.iter().map(|s| (*s).to_string()).collect(),
            key: key.to_owned(),
            value: doc(json),
            destination_indices: Vec::new(),
        }
    }

    #[test]
    fn impossible_suffix_does_not_expand_every_creation_site() {
        let mut root = ijson::IObject::new();
        for i in 0..64 {
            root.insert(format!("p{i}"), doc("{}")).unwrap();
        }
        let root: IValue = root.into();
        for depth in [MAX_DEPTH - 2, MAX_DEPTH, 1500] {
            let suffix = (0..depth)
                .map(|i| format!("x{i}"))
                .collect::<Vec<_>>()
                .join(".");
            for prefix in ["$.*", "$..*"] {
                let path = format!("{prefix}.{suffix}");
                let mut targets = Vec::new();
                let additions = prepare_paths(
                    &manager(),
                    compile(&path).unwrap(),
                    &root,
                    &doc("5"),
                    false,
                    false,
                    None,
                    |target| {
                        assert!(target.value_type.is_none());
                        targets.push(target.path.to_string_path());
                    },
                );
                if depth >= MAX_DEPTH {
                    assert_eq!(
                        additions.unwrap_err().to_string(),
                        err_recursion_limit_exceeded().to_string()
                    );
                    assert!(
                        targets.is_empty(),
                        "invalid preparation must not expose a target"
                    );
                } else {
                    assert_eq!(additions.unwrap().unwrap().len(), 64);
                    assert_eq!(targets.len(), 64);
                }
                let blocked = doc(r#"{"a":{"x0":1},"b":3}"#);
                assert!(prepare_paths(
                    &manager(),
                    compile(&path).unwrap(),
                    &blocked,
                    &doc("5"),
                    false,
                    false,
                    None,
                    |_| panic!("blocked paths must not produce targets"),
                )
                .unwrap()
                .unwrap()
                .is_empty());
            }
            let static_path = format!("$.{suffix}");
            assert!(KeyValue::new(&root)
                .find_paths(compile(&static_path).unwrap(), SetOptions::None)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn set_nx_rejects_projections_in_both_creation_modes() {
        let root = doc(r#"{"a":1}"#);
        let query = compile("$.a + 1").unwrap();
        let legacy = KeyValue::new(&root)
            .find_paths(query, SetOptions::NotExists)
            .err()
            .unwrap();
        let enabled = prepare("$.a + 1", &root, &doc("5")).unwrap_err();
        for error in [legacy, enabled] {
            assert_eq!(error.to_string(), err_projection_readonly().to_string());
        }
    }

    #[test]
    fn combined_write_preparation_preserves_existing_matches() {
        let root = doc(
            r#"{"a":{"n":1},"b":{},"c":{"n":"wrong"},"d":3,"arr":[1,2],"objects":[{},{"n":0}]}"#,
        );
        for path in [
            "$.*.n",
            "$['b','a','a','c','d'].n",
            "$..n",
            "$.arr[*]",
            "$.arr[0]",
            "$.objects[?(@.n==0)].x",
            "$.*.missing.x",
            "$.a.n",
            "$.unknown.a",
        ] {
            let query = compile(path).unwrap();
            let expected: Vec<_> = calc_once_with_paths(query.clone(), &root)
                .into_iter()
                .map(|matched| {
                    (
                        matched.path_tracker.unwrap().to_string_path(),
                        matched.res.get_type(),
                    )
                })
                .collect();
            let mut existing = Vec::new();
            prepare_paths(
                &manager(),
                query,
                &root,
                &doc("5"),
                false,
                false,
                None,
                |target| {
                    if let Some(value_type) = target.value_type {
                        existing.push((target.path.to_string_path(), value_type));
                    }
                },
            )
            .unwrap()
            .unwrap();
            assert_eq!(existing, expected, "{path}");
        }
    }

    #[test]
    fn combined_write_preparation_keeps_missing_and_duplicate_targets_in_order() {
        let root = doc(r#"{"a":{"n":1},"b":{},"c":{"n":"wrong"},"d":3}"#);
        let mut targets = Vec::new();
        prepare_paths(
            &manager(),
            compile("$['b','a','a','c','d'].n").unwrap(),
            &root,
            &doc("5"),
            false,
            false,
            None,
            |target| {
                targets.push((target.path.to_string_path(), target.value_type));
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            targets,
            vec![
                (vec!["b".to_owned(), "n".to_owned()], None),
                (
                    vec!["a".to_owned(), "n".to_owned()],
                    Some(SelectValueType::Long)
                ),
                (
                    vec!["a".to_owned(), "n".to_owned()],
                    Some(SelectValueType::Long)
                ),
                (
                    vec!["c".to_owned(), "n".to_owned()],
                    Some(SelectValueType::String)
                ),
            ]
        );
    }

    #[test]
    fn creation_reports_progress_when_second_attachment_fails() {
        for fail_with_error in [false, true] {
            let additions = prepare("$.*.x", &doc(r#"{"a":{},"b":{},"c":{}}"#), &doc("5"));
            let mut attached = Vec::new();
            let mut attempts = 0;
            let creation = attach_with(additions, |addition| {
                attempts += 1;
                if attempts == 2 {
                    return if fail_with_error {
                        Err(err_invalid_path())
                    } else {
                        Ok(false)
                    };
                }
                attached.push((addition.parent, addition.key, addition.value));
                Ok(true)
            });
            assert_eq!(
                attached,
                vec![(vec!["a".to_owned()], "x".to_owned(), doc("5"))]
            );
            assert_eq!(attempts, 2);
            assert!(creation.result.is_err());
            assert!(
                creation.any_created,
                "the first attachment must still count"
            );
        }
    }

    #[test]
    fn creation_build_failure_prevents_every_attachment() {
        let additions = prepare("$..x.x", &doc(r#"{"a":{},"b":{"x":{}}}"#), &doc("5"));
        let creation = attach_with(additions, |_| {
            panic!("nothing may attach before every subtree is built")
        });
        assert!(!creation.any_created);
        assert_eq!(
            creation.result.unwrap_err().to_string(),
            crate::manager::err_bad_object().to_string()
        );
    }

    #[test]
    fn prepared_additions_keep_outermost_missing_keys_separate() {
        let root = doc(r#"{"a":{"keep":1},"b":{}}"#);
        let before = root.clone();
        let prepared = prepare("$.*.x.y", &root, &doc("5")).unwrap();
        assert_eq!(
            prepared,
            vec![
                addition(&["a"], "x", r#"{"y":5}"#),
                addition(&["b"], "x", r#"{"y":5}"#),
            ]
        );
        assert_eq!(root, before);
    }

    #[test]
    fn increment_validation_checks_duplicate_existing_and_missing_targets() {
        // This fixture allows one increment on the existing number, and two on a
        // new zero. One more increment overflows in either case.
        let root = doc(r#"{"n":5000000000000000000}"#);
        let before = root.clone();
        let increment = "4000000000000000000";
        let existing = Some(vec!["n".into()]);
        let missing = Some(vec!["new".into()]);
        let paths = [existing.clone(), None, missing.clone(), missing.clone()];
        validate_increments(&root, &paths, increment).unwrap();
        for extra in [existing, missing] {
            let mut paths = paths.to_vec();
            paths.push(extra);
            let error = validate_increments(&root, &paths, increment).unwrap_err();
            assert_eq!(
                error.to_string(),
                crate::manager::err_numeric_overflow().to_string()
            );
        }
        assert_eq!(root, before);
    }

    #[test]
    fn overlapping_subtrees_preserve_object_leaves() {
        let manager = crate::ivalue_manager::RedisIValueJsonKeyManager {
            phantom: std::marker::PhantomData,
        };
        let leaf = doc(r#"{"keep":null,"a":{"old":1}}"#);
        let paths = [
            vec!["a".into(), "b".into()],
            vec![],
            vec!["a".into(), "b".into()],
            vec!["c\"d".into()],
        ];
        let mut paths: Vec<_> = paths.iter().map(Vec::as_slice).collect();
        paths.sort_by_key(|path| path.len());
        let built = build_creation_subtree(&manager, &paths, None, &leaf).unwrap();
        assert_eq!(
            built,
            doc(
                r#"{"keep":null,"a":{"old":1,"b":{"keep":null,"a":{"old":1}}},"c\"d":{"keep":null,"a":{"old":1}}}"#
            )
        );
        assert_eq!(leaf, doc(r#"{"keep":null,"a":{"old":1}}"#));

        let scalar = doc("5");
        let error = build_creation_subtree(&manager, &paths, None, &scalar).unwrap_err();
        assert_eq!(
            error.to_string(),
            crate::manager::err_bad_object().to_string()
        );
    }

    #[test]
    fn disabled_dynamic_creation_does_not_read_the_document() {
        #[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
        struct Unreadable;

        impl SelectValue for Unreadable {
            fn get_type(&self) -> SelectValueType {
                panic!("document was traversed")
            }
            fn contains_key(&self, _: &str) -> bool {
                unreachable!()
            }
            fn values(&self) -> Option<Box<dyn Iterator<Item = ValueRef<'_, Self>> + '_>> {
                unreachable!()
            }
            fn keys(&self) -> Option<Box<dyn Iterator<Item = &str> + '_>> {
                unreachable!()
            }
            fn items(&self) -> Option<Box<dyn Iterator<Item = (&str, ValueRef<'_, Self>)> + '_>> {
                unreachable!()
            }
            fn len(&self) -> Option<usize> {
                unreachable!()
            }
            fn is_empty(&self) -> Option<bool> {
                unreachable!()
            }
            fn get_key(&self, _: &str) -> Option<ValueRef<'_, Self>> {
                unreachable!()
            }
            fn get_index(&self, _: usize) -> Option<ValueRef<'_, Self>> {
                unreachable!()
            }
            fn is_array(&self) -> bool {
                unreachable!()
            }
            fn is_double(&self) -> Option<bool> {
                unreachable!()
            }
            fn get_str(&self) -> Option<String> {
                unreachable!()
            }
            fn as_str(&self) -> Option<&str> {
                unreachable!()
            }
            fn get_bool(&self) -> Option<bool> {
                unreachable!()
            }
            fn get_long(&self) -> Option<i64> {
                unreachable!()
            }
            fn get_double(&self) -> Option<f64> {
                unreachable!()
            }
            fn get_array(&self) -> *const std::ffi::c_void {
                unreachable!()
            }
            fn get_array_type(&self) -> Option<json_path::select_value::JSONArrayType> {
                unreachable!()
            }
        }

        let error = KeyValue::new(&Unreadable)
            .find_paths(compile("$..missing.a.b").unwrap(), SetOptions::NotExists)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "ERR wrong static path");
    }

    #[test]
    fn prepares_nothing_when_the_whole_path_exists() {
        assert!(prepare_missing("$.a.b.c", r#"{"a":{"b":{"c":1}}}"#).is_empty());
    }

    #[test]
    fn prepares_a_single_missing_leaf() {
        assert_eq!(
            prepare_missing("$.a.b", r#"{"a":{}}"#),
            vec![addition(&["a"], "b", "5")]
        );
    }

    #[test]
    fn prepares_several_missing_levels() {
        assert_eq!(
            prepare_missing("$.a.b.c.d", r#"{"a":{}}"#),
            vec![addition(&["a"], "b", r#"{"c":{"d":5}}"#)]
        );
    }

    #[test]
    fn prepares_from_the_root_of_an_empty_document() {
        assert_eq!(
            prepare_missing("$.a.b.c", "{}"),
            vec![addition(&[], "a", r#"{"b":{"c":5}}"#)]
        );
    }

    #[test]
    fn skips_a_match_blocked_by_a_scalar() {
        assert!(prepare_missing("$.a.b.c", r#"{"a":3}"#).is_empty());
        assert!(prepare_missing("$.a.b.c", r#"{"a":{"b":"str"}}"#).is_empty());
    }

    #[test]
    fn skips_a_match_blocked_by_an_array() {
        assert!(prepare_missing("$.a.b", r#"{"a":[1,2]}"#).is_empty());
    }

    #[test]
    fn never_creates_a_trailing_array_index() {
        // The MUST: array elements are never invented, even with intermediates
        // allowed -- so nothing is planned and the historical replies stand.
        for (path, json) in [
            ("$.a.b[0]", r#"{"a":{"b":[]}}"#),
            ("$.a[0]", "{}"),
            ("$..[0]", r#"{"a":[]}"#),
        ] {
            assert!(prepare_missing(path, json).is_empty(), "path {path}");
        }
        assert_eq!(
            no_write("$.a.b[0]", r#"{"a":{"b":[]}}"#),
            "ERR array index out of range"
        );
        assert_eq!(no_write("$.a[0]", "{}"), "ERR array index out of range");
        // `$..[0]` is not static, so it is refused before the index matters.
        assert_eq!(no_write("$..[0]", r#"{"a":[]}"#), "ERR wrong static path");
    }

    #[test]
    fn no_ops_when_a_trailing_array_index_already_matches() {
        assert!(prepare_missing("$.a[0]", r#"{"a":[1]}"#).is_empty());
    }

    #[test]
    fn prepares_nothing_when_an_array_index_blocks_the_prefix() {
        // `$.a[0].b` would need `a[0]` invented, which the prefix refuses.
        assert!(prepare_missing("$.a[0].b", "{}").is_empty());
    }

    #[test]
    fn prepares_through_an_existing_array_index() {
        assert_eq!(
            prepare_missing("$.a[1].b.c", r#"{"a":[{},{}]}"#),
            vec![addition(&["a", "1"], "b", r#"{"c":5}"#)]
        );
    }

    #[test]
    fn prepares_only_the_missing_targets_of_a_union() {
        // `b` already has `c`; only `a` needs it. The union itself is never
        // created -- a missing `b` would simply not match.
        assert_eq!(
            prepare_missing("$['a','b'].c", r#"{"a":{},"b":{"c":1}}"#),
            vec![addition(&["a"], "c", "5")]
        );
        assert_eq!(
            prepare_missing("$['a','b'].c", r#"{"a":{},"b":{}}"#),
            vec![addition(&["a"], "c", "5"), addition(&["b"], "c", "5")]
        );
        // Neither `a` nor `b` exists, and a union is not static, so nothing is
        // creatable and the historical error stands.
        assert_eq!(no_write("$['a','b'].c", "{}"), "ERR wrong static path");
    }

    #[test]
    fn prepares_for_each_element_of_a_slice() {
        assert_eq!(
            prepare_missing("$.a[0:2].b", r#"{"a":[{},{},{}]}"#),
            vec![
                addition(&["a", "0"], "b", "5"),
                addition(&["a", "1"], "b", "5")
            ]
        );
    }

    #[test]
    fn prepares_for_every_object_under_a_wildcard() {
        assert_eq!(
            prepare_missing("$.*.n", r#"{"a":{},"b":{},"s":"str"}"#),
            vec![addition(&["a"], "n", "5"), addition(&["b"], "n", "5")]
        );
    }

    #[test]
    fn prepares_for_every_object_under_a_descendant_wildcard() {
        // Non-object matches are skipped rather than erroring.
        let sites = prepare_missing("$..*.n", r#"{"a":{"b":{}},"x":[{}],"s":"str"}"#);
        assert_eq!(
            sites,
            vec![
                addition(&["a"], "n", "5"),
                addition(&["a", "b"], "n", "5"),
                addition(&["x", "0"], "n", "5"),
            ]
        );
    }

    #[test]
    fn prepares_for_the_root_too_under_a_descendant() {
        // `$..k` peels to a bare descendant prefix, which matches the root as
        // well as every node below it.
        let sites = prepare_missing("$..k", r#"{"a":{}}"#);
        assert_eq!(
            sites,
            vec![addition(&[], "k", "5"), addition(&["a"], "k", "5")]
        );
    }

    #[test]
    fn insert_reuses_the_resolved_field_name_for_the_write() {
        let root = doc(r#"{"profile":{"name":"Sam"}}"#);
        let mut updates = KeyValue::new(&root)
            .find_typed_paths(compile("$.profile.age").unwrap(), SetOptions::None, None)
            .unwrap();
        let Some(TypedUpdate::Add(update)) = updates.pop() else {
            panic!("expected an object addition");
        };
        assert_eq!(update.final_len.unwrap().get(), 2);
        let Some(PTrackerElement::Key(field)) = update.path.elements.last() else {
            panic!("expected the field in the validation path");
        };
        let original = field.as_ptr();
        let write = update.into_concrete();
        assert_eq!(write.path, ["profile"]);
        assert_eq!(write.key, "age");
        assert_eq!(write.key.as_ptr(), original);
    }

    #[test]
    fn without_auto_create_only_a_final_key_is_created() {
        let root = doc(r#"{"a":{}}"#);
        // One missing key under an existing parent: allowed, as it always was.
        let updates = KeyValue::new(&root)
            .find_paths(compile("$.a.b").unwrap(), SetOptions::None)
            .unwrap();
        assert!(
            matches!(updates.as_slice(), [UpdateInfo::AUI(update)] if update.path == ["a"] && update.key == "b")
        );
        // A whole missing chain: not created, and nothing matched -> nil.
        assert!(KeyValue::new(&root)
            .find_paths(compile("$.a.b.c").unwrap(), SetOptions::None)
            .unwrap()
            .is_empty());
        // Multi-target paths stay refused.
        // Multi-target paths plan nothing, and the reply helper reports why.
        let root = doc(r#"{"p":{},"q":{}}"#);
        let error = KeyValue::new(&root)
            .find_paths(compile("$.*.n").unwrap(), SetOptions::None)
            .err()
            .unwrap();
        assert_eq!(error.to_string(), "ERR wrong static path");
        assert_eq!(
            no_write("$.*.n", r#"{"p":{},"q":{}}"#),
            "ERR wrong static path"
        );
    }

    #[test]
    fn rejects_a_projection_path() {
        let err = prepare("$.a + 1", &doc(r#"{"a":1}"#), &doc("5")).unwrap_err();
        assert!(format!("{err}").contains("projection"), "{err}");
    }

    #[test]
    fn rejects_an_uncompilable_path_before_planning() {
        assert!(compile("$.[").is_err());
    }

    #[test]
    fn prepares_with_escaped_and_bracketed_keys() {
        assert_eq!(
            prepare_missing(r#"$["a b"]["c.d"]"#, r#"{"a b":{}}"#),
            vec![addition(&["a b"], "c.d", "5")]
        );
        assert_eq!(
            prepare_missing(r#"$["a"]["\\"]"#, r#"{"a":{}}"#),
            vec![addition(&["a"], "\\", "5")]
        );
    }

    #[test]
    fn streaming_preparation_preserves_many_existing_and_missing_targets() {
        let root: IValue = serde_json::from_value(serde_json::Value::Array(
            (0..1000)
                .map(|i| {
                    if i % 2 == 0 {
                        serde_json::json!({"age": i})
                    } else {
                        serde_json::json!({})
                    }
                })
                .collect(),
        ))
        .unwrap();
        let before = root.clone();
        let mut targets = Vec::new();
        let additions = prepare_paths(
            &manager(),
            compile("$[*].age").unwrap(),
            &root,
            &doc("42"),
            true,
            false,
            None,
            |target| targets.push((target.path.to_string_path(), target.value_type.is_some())),
        )
        .unwrap()
        .unwrap();
        assert_eq!(targets.len(), 1000);
        assert_eq!(additions.len(), 500);
        for (i, (path, exists)) in targets.iter().enumerate() {
            assert_eq!(path, &[i.to_string(), "age".into()]);
            assert_eq!(*exists, i % 2 == 0);
        }
        assert_eq!(root, before);
    }

    #[test]
    fn dynamic_paths_preserve_existing_matches_and_reply_order() {
        let root = doc(r#"{"a":{"n":1},"b":{},"c":{"n":"wrong"},"d":3,"objects":[{},{"n":0}]}"#);
        for path in [
            "$.*.n",
            "$['b','a','a','c','d'].n",
            "$..n",
            "$.objects[?(@.n==0)].x",
            "$.*.missing.x",
        ] {
            let mut existing = Vec::new();
            prepare_paths(
                &manager(),
                compile(path).unwrap(),
                &root,
                &doc("5"),
                false,
                false,
                None,
                |target| {
                    if let Some(value_type) = target.value_type {
                        existing.push((target.path.to_string_path(), value_type));
                    }
                },
            )
            .unwrap()
            .unwrap();
            let expected: Vec<_> = calc_once_with_paths(compile(path).unwrap(), &root)
                .into_iter()
                .map(|m| (m.path_tracker.unwrap().to_string_path(), m.res.get_type()))
                .collect();
            assert_eq!(existing, expected, "{path}");
        }
        let mut paths = Vec::new();
        let additions = prepare_paths(
            &manager(),
            compile("$['b','a','a','c','d','b'].n").unwrap(),
            &root,
            &doc("5"),
            false,
            false,
            None,
            |target| paths.push((target.path.to_string_path(), target.value_type)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            paths.iter().map(|(p, _)| p[0].as_str()).collect::<Vec<_>>(),
            vec!["b", "a", "a", "c", "b"]
        );
        assert!(paths[0].1.is_none());
        assert!(paths[4].1.is_none());
        assert_eq!(additions.len(), 1, "duplicate targets share one attachment");
    }

    #[test]
    fn overlapping_branches_are_combined_before_attachment() {
        let root = doc(r#"{"a":{}}"#);
        let additions = prepare("$..a.a.b", &root, &doc("5")).unwrap();
        assert_eq!(additions.len(), 1);
        assert_eq!(additions[0].parent, ["a"]);
        assert_eq!(additions[0].key, "a");
        assert_eq!(additions[0].value, doc(r#"{"b":5,"a":{"b":5}}"#));
        for leaf in [r#"{"a":1,"keep":2}"#, r#"{"a":{"old":1},"keep":2}"#] {
            let additions = prepare("$..a.a", &root, &doc(leaf)).unwrap();
            assert_eq!(
                additions[0].value,
                doc(&format!(r#"{{"a":{leaf},"keep":2}}"#))
            );
        }
        assert_eq!(root, doc(r#"{"a":{}}"#));
    }

    #[test]
    fn replacement_discards_descendant_creation_before_building() {
        let mut updates = Vec::new();
        let mut inserts = SmallVec::new();
        let additions = prepare_paths(
            &manager(),
            compile("$..a.a").unwrap(),
            &doc(r#"{"a":{"a":{}}}"#),
            &doc("5"),
            true,
            false,
            Some(&mut inserts),
            |target| {
                if target.value_type.is_some() {
                    updates.push(target.path.to_string_path());
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(updates, vec![vec!["a", "a"]]);
        assert!(additions.is_empty());
        assert!(inserts.is_empty());
    }

    #[test]
    fn replacement_discards_over_depth_descendants_before_depth_validation() {
        let mut root = doc("{}");
        for _ in 0..MAX_DEPTH - 2 {
            let mut object = ijson::IObject::new();
            object.insert("a", root).unwrap();
            root = object.into();
        }
        let mut updates = Vec::new();
        let additions = prepare_paths(
            &manager(),
            compile("$..a.a").unwrap(),
            &root,
            &doc("5"),
            true,
            false,
            None,
            |target| {
                if target.value_type.is_some() {
                    updates.push(target.path.to_string_path());
                }
            },
        )
        .unwrap()
        .unwrap();
        prepare_paths_for_updating(&mut updates);
        assert_eq!(updates, vec![vec!["a", "a"]]);
        assert!(additions.is_empty());
    }

    #[test]
    fn write_target_probe_accepts_existing_and_creatable_paths() {
        let root = doc(r#"{"a":{"n":1},"b":{},"c":3,"items":[{}]}"#);
        for (path, expected) in [
            ("$['a','b'].n", true),
            ("$['b','a'].n", true),
            ("$.a.n", true),
            ("$.b.n", true),
            ("$.items[0]", true),
            ("$.items[0].n", true),
            ("$.items[1]", false),
            ("$.c.n", false),
            ("$.absent[*].n", false),
        ] {
            assert_eq!(
                has_write_target(compile(path).unwrap(), &root).unwrap(),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn incompatible_overlap_prevents_every_attachment() {
        let additions = prepare("$..a.a", &doc(r#"{"a":{}}"#), &doc("5"));
        let result = attach_with(additions, |_| {
            panic!("no writes before all branches are ready")
        });
        assert!(!result.any_created);
        assert_eq!(
            result.result.unwrap_err().to_string(),
            crate::manager::err_bad_object().to_string()
        );
    }

    #[test]
    fn deep_later_target_prevents_shallow_attachment() {
        let mut deep = serde_json::json!({});
        for _ in 0..70 {
            deep = serde_json::json!({"child": deep});
        }
        let root = doc(&serde_json::json!({"shallow": {}, "deep": deep}).to_string());
        let before = root.clone();
        let path = format!(
            "$..*.{}",
            (0..60)
                .map(|i| format!("x{i}"))
                .collect::<Vec<_>>()
                .join(".")
        );
        let result = attach_with(prepare(&path, &root, &doc("5")), |_| {
            panic!("must not attach shallow branch")
        });
        assert!(!result.any_created);
        assert_eq!(
            result.result.unwrap_err().to_string(),
            err_recursion_limit_exceeded().to_string()
        );
        assert_eq!(root, before);
    }

    #[test]
    fn depth_failure_takes_precedence_over_an_earlier_overlap_error() {
        let mut deep = serde_json::json!({});
        for _ in 0..125 {
            deep = serde_json::json!({"child": deep});
        }
        let root = doc(&serde_json::json!({"a": {}, "deep": deep}).to_string());
        let result = attach_with(prepare("$..a.a", &root, &doc("5")), |_| {
            panic!("neither the overlapping nor deep branches may attach")
        });
        assert!(!result.any_created);
        assert_eq!(
            result.result.unwrap_err().to_string(),
            err_recursion_limit_exceeded().to_string()
        );
    }

    #[test]
    fn validation_preserves_projection_and_array_errors() {
        assert!(prepare("$.a + 1", &doc(r#"{"a":1}"#), &doc("5")).is_err());
        assert!(root_key_chain(compile("$.a[0].b").unwrap())
            .unwrap()
            .is_none());
        assert_eq!(
            root_key_chain(compile("$.a.b").unwrap()).unwrap(),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            nothing_to_write(compile("$.a[0]").unwrap(), &doc("{}"))
                .unwrap_err()
                .to_string(),
            "ERR array index out of range"
        );
        assert!(has_write_target(compile("$.*.n").unwrap(), &doc(r#"{"a":{}}"#)).unwrap());
        assert!(!has_write_target(compile("$.a[0].n").unwrap(), &doc("{}")).unwrap());
    }
}
