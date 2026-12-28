/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! Prepare mutations for keys with schema bindings. Writers own their paths
//! and results, and lend only the final changes to validation.

mod packed;

use crate::auto_create::{
    attach_creations, auto_create_enabled, prepare_paths, Addition, CopyPlan, PreparedSet,
    SetTarget,
};
use crate::commands::{compare_steps, prepare_typed_paths_for_updating, typed_index};
use crate::ivalue_manager::PathValue;
use crate::manager::{compile_readonly, err_bad_object, Manager, WriteHolder};
use crate::redisjson::Path;
use crate::schema::{ArrayDelta, Change, Edit, Rules};
use ijson::IValue;
use json_path::calc_once_with_paths;
use json_path::json_path::{PTracker, PTrackerElement, Query};
use json_path::select_value::{SelectValue, ValueRef};
use redis_module::{Context, RedisError, RedisResult};
use smallvec::SmallVec;
use std::borrow::Borrow;

impl SetTarget {
    fn edit<'a>(&'a self, value: &'a IValue) -> Option<Edit<'a>> {
        let (path, change) = match self {
            Self::Replace(path) => (path, Change::Replace(value)),
            Self::Add { path, final_len } => (
                path,
                Change::Insert {
                    value,
                    final_len: (*final_len)?.get(),
                },
            ),
        };
        Some(Edit {
            path: &path.elements,
            change,
        })
    }
}

impl<O: Borrow<IValue>> Addition<O> {
    fn edit(&self) -> Edit<'_> {
        Edit {
            path: &self.path.elements,
            change: Change::Insert {
                value: self.value.borrow(),
                final_len: self.final_len,
            },
        }
    }
}

impl<O: Borrow<IValue>> PreparedSet<O, SetTarget> {
    pub(crate) fn validation_edits<'a>(
        &'a self,
        value: &'a IValue,
    ) -> impl Iterator<Item = Edit<'a>> {
        self.updates
            .iter()
            .filter_map(move |target| target.edit(value))
            .chain(self.additions.iter().flatten().map(Addition::edit))
    }
}

impl<O: Borrow<IValue>> CopyPlan<O> {
    pub(crate) fn validation_edits<'a>(
        &'a self,
        value: &'a IValue,
    ) -> impl Iterator<Item = Edit<'a>> {
        self.replacement_indices
            .iter()
            .map(move |&index| Edit {
                path: &self.trackers[index].elements,
                change: Change::Replace(value),
            })
            .chain(self.creations.iter().map(Addition::edit))
    }
}

fn node_at<'a>(root: &'a IValue, path: &[PTrackerElement]) -> RedisResult<&'a IValue> {
    path.iter().try_fold(root, |node, step| {
        match step {
            PTrackerElement::Key(name) => node.get_key(name),
            PTrackerElement::Index(i) => node.get_index(*i),
        }
        .and_then(|value| match value {
            ValueRef::Borrowed(v) => Some(v),
            ValueRef::Owned(_) => None, // Packed numbers cannot be parents.
        })
        .ok_or_else(err_bad_object)
    })
}

pub(crate) fn delete(rules: &Rules, doc: &IValue, query: Query) -> RedisResult<Vec<PTracker>> {
    let mut paths = calc_once_with_paths(query, doc)
        .into_iter()
        .map(|m| m.path_tracker.unwrap())
        .filter(|p| !p.elements.is_empty())
        .collect();
    prepare_typed_paths_for_updating(&mut paths);
    if !rules.is_empty() {
        // Siblings need the same final length, even when a recursive selector
        // interleaves them with removals further down the tree.
        fn parent<'a>(edit: &Edit<'a>) -> &'a [PTrackerElement] {
            &edit.path[..edit.path.len() - 1]
        }
        let mut edits: SmallVec<[_; 4]> = paths
            .iter()
            .map(|p| Edit {
                path: &p.elements,
                change: Change::Remove { final_len: 0 },
            })
            .collect();
        edits.sort_unstable_by(|a, b| parent(a).cmp(parent(b)));
        for siblings in edits.chunk_by_mut(|a, b| parent(a) == parent(b)) {
            let final_len = node_at(doc, parent(&siblings[0]))?
                .len()
                .and_then(|len| len.checked_sub(siblings.len()))
                .ok_or_else(err_bad_object)?;
            for edit in siblings {
                edit.change = Change::Remove { final_len };
            }
        }
        edits.sort_unstable_by_key(|e| e.path);
        rules.validate_sorted(doc, &edits)?;
    }
    Ok(paths)
}

pub(crate) fn clear(rules: &Rules, doc: &IValue, query: Query) -> RedisResult<Vec<PTracker>> {
    use crate::commands::{clear_takes, prune_update_paths, typed_index};
    use json_path::select_value::SelectValueType::*;

    let mut targets: Vec<_> = calc_once_with_paths(query, doc)
        .into_iter()
        .filter(|m| clear_takes(m.res.as_ref()))
        .map(|m| (m.path_tracker.unwrap(), m.res))
        .collect();
    prune_update_paths(&mut targets, |(p, _)| &p.elements, typed_index);
    // An individual packed number cannot be cleared. Its array can, so check
    // only after pruning descendants of a selected container.
    if targets.iter().any(|(_, v)| matches!(v, ValueRef::Owned(_))) {
        return Err(err_bad_object());
    }
    let zero = IValue::from(0);
    let decimal = IValue::from(0.0);
    let object = IValue::from(ijson::IObject::new());
    let array = IValue::from(ijson::IArray::new());
    rules.validate(
        doc,
        targets.iter().map(|(p, v)| {
            let value = match v.get_type() {
                Object => &object,
                Array => &array,
                Long => &zero,
                Double => &decimal,
                _ => unreachable!("filtered by clear_takes"),
            };
            Edit {
                path: &p.elements,
                change: Change::Replace(value),
            }
        }),
    )?;
    Ok(targets.into_iter().map(|(path, _)| path).collect())
}

fn node_mut<'a>(doc: &'a mut IValue, path: &[PTrackerElement]) -> RedisResult<&'a mut IValue> {
    path.iter().try_fold(doc, |node, step| {
        match step {
            PTrackerElement::Key(name) => node
                .as_object_mut()
                .and_then(|obj| obj.get_mut(name.as_str())),
            PTrackerElement::Index(i) => node.as_array_mut().and_then(|arr| arr.get_mut(*i)),
        }
        .ok_or_else(err_bad_object)
    })
}

/// The original reply order is independent of the order of the unique writes.
pub(crate) struct ScalarPlan<T> {
    replacements: SmallVec<[(PTracker, IValue); 4]>,
    promotions: Vec<(usize, IValue)>,
    additions: Vec<Addition<IValue>>,
    replies: Vec<Option<T>>,
}

impl<T> ScalarPlan<T> {
    pub(crate) fn apply<M: Manager<V = IValue, O = IValue>>(
        self,
        manager: &M,
        key: &mut M::WriteHolder,
        ctx: &Context,
        command: &str,
    ) -> RedisResult<Vec<Option<T>>> {
        if !self.additions.is_empty() {
            attach_creations::<M>(key, Ok(self.additions))
                .apply_partial_changes_on_error(manager, key, ctx, command)?;
        }
        if !self.replacements.is_empty() {
            let doc = key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
            for (slot, value) in self.promotions {
                packed::promote(doc, &self.replacements[slot].0.elements, value)?;
            }
            for (path, value) in self.replacements {
                packed::store(doc, &path.elements, value)?;
            }
        }
        Ok(self.replies)
    }
}

fn lookup<'a>(doc: &'a IValue, path: &[PTrackerElement]) -> RedisResult<ValueRef<'a, IValue>> {
    let Some((step, parent)) = path.split_last() else {
        return Ok(ValueRef::Borrowed(doc));
    };
    let node = node_at(doc, parent)?;
    match step {
        PTrackerElement::Key(key) => node.get_key(key),
        PTrackerElement::Index(i) => node.get_index(*i),
    }
    .ok_or_else(err_bad_object)
}

/// Keep the original reply slots even when several matches share a target.
struct PreparedTargets<V, T> {
    targets: SmallVec<[(PTracker, usize, V); 4]>,
    additions: Vec<Addition<IValue>>,
    replies: Vec<Option<T>>,
}

fn prepare_targets<'a, V, T>(
    manager: &impl Manager<V = IValue, O = IValue>,
    doc: &'a IValue,
    query: Query,
    seed: Option<IValue>,
    legacy_reply: Option<&mut usize>,
    select: impl Fn(ValueRef<'a, IValue>) -> Option<V>,
    mut create: impl FnMut(PathValue<'_, '_>, usize) -> RedisResult<T>,
) -> RedisResult<PreparedTargets<V, T>> {
    let mut replies = Vec::new();
    let mut targets: SmallVec<[_; 4]> = SmallVec::new();
    let additions = if let Some(seed) = seed.filter(|_| auto_create_enabled()) {
        // Resolve the prefix once. Apply to detached branches before checking
        // their parent, including repeated hits on the same newly created leaf.
        let mut matches = Vec::new();
        let mut additions =
            prepare_paths(manager, query, doc, &seed, false, true, |m| matches.push(m))??;
        replies.resize_with(matches.len(), || None);
        for addition in &mut additions {
            for &index in &addition.destination_indices {
                let relative = &matches[index].path.elements[addition.path.elements.len()..];
                let leaf = node_mut(&mut addition.value, relative)?;
                replies[index] = Some(create(
                    PathValue::IValue(leaf),
                    matches[index].path.elements.len(),
                )?);
            }
        }
        // Legacy array writes reply with the last target in mutation order.
        // Compare full paths here, before a new branch loses its suffix.
        if let Some(slot) = legacy_reply {
            let target_type = seed.get_type();
            *slot = matches
                .iter()
                .enumerate()
                .filter(|(i, m)| replies[*i].is_some() || m.value_type == Some(target_type))
                .max_by(|(_, a), (_, b)| {
                    compare_steps(&a.path.elements, &b.path.elements, typed_index)
                })
                .map_or(0, |(i, _)| i);
        }
        for (index, m) in matches.into_iter().enumerate() {
            if m.value_type.is_some() {
                if let Some(value) = select(lookup(doc, &m.path.elements)?) {
                    targets.push((m.path, index, value));
                }
            }
        }
        additions
    } else {
        let _ = json_path::visit_once_with_paths(query, doc, |m| {
            if let Some(value) = select(m.res) {
                targets.push((m.path_tracker.unwrap(), replies.len(), value));
            }
            replies.push(None);
            std::ops::ControlFlow::<()>::Continue(())
        });
        if let Some(slot) = legacy_reply {
            *slot = targets
                .iter()
                .max_by(|a, b| compare_steps(&a.0.elements, &b.0.elements, typed_index))
                .map_or(0, |(_, i, _)| *i);
        }
        Vec::new()
    };
    targets.sort_unstable_by(|a, b| a.0.elements.cmp(&b.0.elements).then(a.1.cmp(&b.1)));
    Ok(PreparedTargets {
        targets,
        additions,
        replies,
    })
}

/// Run the ordinary scalar operation on detached leaves. Keep one reply per
/// occurrence, but validate and store only the final value of each path.
pub(crate) fn transform<T>(
    manager: &impl Manager<V = IValue, O = IValue>,
    rules: &Rules,
    doc: &IValue,
    query: Query,
    seed: Option<IValue>,
    accepts: impl Fn(&IValue) -> bool,
    mut apply: impl FnMut(PathValue<'_, '_>) -> RedisResult<T>,
) -> RedisResult<ScalarPlan<T>> {
    let PreparedTargets {
        mut targets,
        additions,
        mut replies,
    } = prepare_targets(
        manager,
        doc,
        query,
        seed,
        None,
        |value| accepts(&value).then_some(value),
        |leaf, _| apply(leaf),
    )?;
    let mut replacements: SmallVec<[_; 4]> = SmallVec::new();
    let mut promotions = Vec::new();
    // Scalar duplicates share one result. Packed siblings also share the
    // array's storage type, which may change in the middle of a command.
    for group in targets.chunk_by_mut(|a, b| match &a.2 {
        ValueRef::Borrowed(_) => a.0 == b.0,
        ValueRef::Owned(_) => {
            b.0.elements
                .starts_with(&a.0.elements[..a.0.elements.len() - 1])
        }
    }) {
        if let ValueRef::Borrowed(v) = group[0].2 {
            let mut result = v.clone();
            for (_, index, _) in group.iter() {
                replies[*index] = Some(apply(PathValue::IValue(&mut result))?);
            }
            let path = PTracker {
                elements: std::mem::take(&mut group[0].0.elements),
            };
            replacements.push((path, result));
        } else {
            packed::prepare(
                doc,
                group,
                &mut apply,
                &mut replies,
                &mut replacements,
                &mut promotions,
            )?;
        }
    }
    let edits = replacements.iter().map(|(path, value)| Edit {
        path: &path.elements,
        change: Change::Replace(value),
    });
    rules.validate(doc, edits.chain(additions.iter().map(Addition::edit)))?;
    Ok(ScalarPlan {
        replacements,
        promotions,
        additions,
        replies,
    })
}

/// Validate one final array per path, preserving all occurrences for the writer.
fn validate_arrays<'a, T>(
    rules: &Rules,
    doc: &IValue,
    plan: &PreparedTargets<usize, T>,
    delta: impl Fn(usize, usize, usize) -> RedisResult<Option<ArrayDelta<'a>>>,
) -> RedisResult<()> {
    let mut changes = SmallVec::<[_; 4]>::new();
    for group in plan.targets.chunk_by(|a, b| a.0 == b.0) {
        let (path, _, len) = &group[0];
        if let Some(change) = delta(*len, group.len(), path.elements.len())? {
            changes.push((path.elements.as_slice(), change));
        }
    }
    let edits = changes.iter().map(|(path, delta)| Edit {
        path,
        change: Change::Array(delta),
    });
    if plan.additions.is_empty() {
        // Grouping preserved path order. Only new branches can interleave with it.
        let sorted: SmallVec<[_; 4]> = edits.collect();
        rules.validate_sorted(doc, &sorted)
    } else {
        rules.validate(doc, edits.chain(plan.additions.iter().map(Addition::edit)))
    }
}

/// Apply descendants before their parents can shift or remove them. Within a
/// group, preserve match order so repeated operations return successive results.
fn apply_arrays<T, M: Manager<V = IValue, O = IValue>>(
    mut plan: PreparedTargets<usize, T>,
    manager: &M,
    key: &mut M::WriteHolder,
    creation: Option<(&Context, &str)>,
    legacy_reply: Option<usize>,
    apply: impl Fn(PathValue<'_, '_>, usize) -> RedisResult<T>,
) -> RedisResult<Vec<Option<T>>> {
    if let Some((ctx, command)) = creation.filter(|_| !plan.additions.is_empty()) {
        attach_creations::<M>(key, Ok(plan.additions))
            .apply_partial_changes_on_error(manager, key, ctx, command)?;
    }
    let doc = key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
    for group in plan.targets.chunk_by(|a, b| a.0 == b.0).rev() {
        let path = &group[0].0.elements;
        let leaf = node_mut(doc, path)?;
        for (_, index, _) in group {
            plan.replies[*index] = Some(apply(PathValue::IValue(leaf), path.len())?);
        }
    }
    if let Some(index) = legacy_reply.filter(|_| !plan.replies.is_empty()) {
        plan.replies.swap(0, index);
        plan.replies.truncate(1);
    }
    Ok(plan.replies)
}

/// ARRAPPEND has no explicit insertion index.
pub(crate) fn insert<M: Manager<V = IValue, O = IValue>>(
    manager: &M,
    rules: &Rules,
    key: &mut M::WriteHolder,
    ctx: &Context,
    path: &Path,
    values: &[IValue],
    index: Option<i64>,
) -> RedisResult<Vec<Option<usize>>> {
    let doc = key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
    let depth = values
        .iter()
        .map(SelectValue::calculate_value_depth)
        .max()
        .unwrap_or(0);
    let insert = |leaf: PathValue<'_, '_>, level| match index {
        Some(i) => crate::ivalue_manager::arr_insert_at(leaf, level, values, i, depth),
        None => crate::ivalue_manager::arr_append_at(leaf, level, values.iter().cloned(), depth),
    };
    let seed = matches!(index, None | Some(0)).then(|| ijson::IArray::new().into());
    let mut legacy_reply = (index.is_some() && path.is_legacy()).then_some(0);
    let plan = prepare_targets(
        manager,
        doc,
        compile_readonly(path.get_path())?,
        seed,
        legacy_reply.as_mut(),
        |v| v.as_array().map(|a| a.len() as usize),
        insert,
    )?;
    validate_arrays(rules, doc, &plan, |len, repeats, level| {
        let at = match index {
            Some(i) => crate::array_index::insertion_index(i, len)?,
            None => len,
        };
        crate::auto_create::validate_array_depth(level, depth)?;
        // Repeated inserts at a fixed offset from either end stay adjacent.
        Ok(Some(ArrayDelta {
            before: 0..at,
            values,
            repeats,
            after: at..len,
        }))
    })?;
    let command = if index.is_some() {
        "json.arrinsert"
    } else {
        "json.arrappend"
    };
    apply_arrays(
        plan,
        manager,
        key,
        Some((ctx, command)),
        legacy_reply,
        insert,
    )
}

pub(crate) fn pop<M: Manager<V = IValue, O = IValue>>(
    manager: &M,
    rules: &Rules,
    key: &mut M::WriteHolder,
    path: &Path,
    index: i64,
) -> RedisResult<Vec<Option<Option<IValue>>>> {
    let doc = key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
    let pop = |leaf: PathValue<'_, '_>, _| crate::ivalue_manager::arr_pop_at(leaf, index);
    let mut legacy_reply = path.is_legacy().then_some(0);
    let plan = prepare_targets(
        manager,
        doc,
        compile_readonly(path.get_path())?,
        None,
        legacy_reply.as_mut(),
        |v| v.as_array().map(|a| a.len() as usize),
        pop,
    )?;
    validate_arrays(rules, doc, &plan, |len, repeats, _| {
        if len == 0 {
            return Ok(None);
        }
        // Repeated pops remove one contiguous block. Its left edge is the
        // normalized index on the last non-empty pop, even when clamped.
        let count = repeats.min(len);
        let at =
            crate::redisjson::normalize_arr_start_index(index, (len - count + 1) as i64) as usize;
        Ok(Some(ArrayDelta {
            before: 0..at,
            values: &[],
            repeats: 0,
            after: at + count..len,
        }))
    })?;
    apply_arrays(plan, manager, key, None, legacy_reply, pop)
}

pub(crate) fn trim<M: Manager<V = IValue, O = IValue>>(
    manager: &M,
    rules: &Rules,
    key: &mut M::WriteHolder,
    path: &Path,
    start: i64,
    stop: i64,
) -> RedisResult<Vec<Option<usize>>> {
    let doc = key.get_value()?.ok_or_else(RedisError::nonexistent_key)?;
    let trim = |leaf: PathValue<'_, '_>, _| crate::ivalue_manager::arr_trim_at(leaf, start, stop);
    let mut legacy_reply = path.is_legacy().then_some(0);
    let plan = prepare_targets(
        manager,
        doc,
        compile_readonly(path.get_path())?,
        None,
        legacy_reply.as_mut(),
        |v| v.as_array().map(|a| a.len() as usize),
        trim,
    )?;
    validate_arrays(rules, doc, &plan, |len, repeats, _| {
        let mut kept = 0..len;
        for _ in 0..repeats {
            let slice = crate::array_index::trim_range(start, stop, kept.len());
            kept = kept.start + slice.start..kept.start + slice.end;
        }
        Ok(Some(ArrayDelta {
            before: kept,
            values: &[],
            repeats: 0,
            after: 0..0,
        }))
    })?;
    apply_arrays(plan, manager, key, None, legacy_reply, trim)
}
