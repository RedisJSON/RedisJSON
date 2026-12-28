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
    attach_creations, auto_create_enabled, nest_in_objects, prepare_paths, prepare_set_with,
    root_key_chain, Addition, CopyPlan, PreparedSet, SetTarget,
};
use crate::commands::{compare_steps, prepare_typed_paths_for_updating, typed_index};
use crate::ivalue_manager::{can_merge, follow_path, merge, PathValue};
use crate::manager::{
    compile_readonly, err_bad_object, Manager, WriteHolder, ERR_RECURSION_LIMIT_EXCEEDED,
};
use crate::redisjson::{Path, SetOptions, JSON_ROOT_PATH};
use crate::schema::{ArrayDelta, Change, Edit, Rules};
use ijson::IValue;
use json_path::calc_once_with_paths;
use json_path::json_path::{PTracker, PTrackerElement, Query, UserPathTracker};
use json_path::select_value::{SelectValue, SelectValueType, ValueRef, MAX_DEPTH};
use redis_module::{Context, RedisError, RedisResult};
use smallvec::SmallVec;
use std::borrow::{Borrow, Cow};
use std::collections::BTreeMap;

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
    pub(crate) fn validate(&self, rules: &Rules, doc: &IValue, value: &IValue) -> RedisResult<()> {
        let edits = self
            .updates
            .iter()
            .filter_map(|target| target.edit(value))
            .chain(self.additions.iter().flatten().map(Addition::edit));
        rules.validate(doc, edits)
    }
}

impl<O: Clone + Borrow<IValue>> CopyPlan<O> {
    pub(crate) fn validate(&self, rules: &Rules, doc: &IValue, value: &IValue) -> RedisResult<()> {
        let edits = self
            .replacement_indices
            .iter()
            .map(|&index| Edit {
                path: &self.trackers[index].elements,
                change: Change::Replace(value),
            })
            .chain(self.creations.iter().map(Addition::edit));
        rules.validate(doc, edits)
    }

    pub(crate) fn apply(
        self,
        key: &mut impl WriteHolder<O, IValue>,
        value: &O,
    ) -> RedisResult<(Vec<(String, redis_module::RedisValue)>, bool)> {
        crate::auto_create::apply_copy::<O, IValue>(key, self, value)
    }
}

type MutationPath<'a> = Cow<'a, [PTrackerElement]>;

/// Project the final fields touched by MERGE or by all MSET triplets for one key.
#[derive(Default)]
pub(crate) struct MutationPlan<'a> {
    // A missing value means removal. Keep the original field presence for size checks.
    fields: BTreeMap<MutationPath<'a>, (bool, Option<Cow<'a, IValue>>)>,
}

pub(crate) fn prepare_merge<'a, O: Borrow<IValue>>(
    doc: &IValue,
    patch: &'a O,
    prepared: Option<&'a PreparedSet<O, SetTarget>>,
) -> RedisResult<MutationPlan<'a>> {
    let mut plan = MutationPlan::default();
    let patch = patch.borrow();
    let Some(prepared) = prepared else {
        if can_merge(doc, patch, 0) {
            plan.collect(Cow::Borrowed(&[]), Some(doc), patch);
        }
        return Ok(plan);
    };

    // Like the writer, attach missing paths as-is before merging existing targets.
    for addition in prepared.additions.iter().flatten() {
        plan.fields.insert(
            Cow::Borrowed(&addition.path.elements),
            (false, Some(Cow::Borrowed(addition.value.borrow()))),
        );
    }
    'targets: for target in &prepared.updates {
        let path = &target.path().elements;
        if let SetTarget::Add { final_len, .. } = target {
            if final_len.is_some() {
                plan.fields
                    .insert(Cow::Borrowed(path), (false, Some(Cow::Borrowed(patch))));
            }
            continue;
        }
        // A previous target may have changed this node or one of its ancestors.
        for depth in 0..=path.len() {
            let Some((_, value)) = plan.fields.get_mut(&path[..depth]) else {
                continue;
            };
            let Some(value) = value else {
                continue 'targets;
            };
            let tail = PTracker {
                elements: path[depth..].to_vec(),
            };
            match follow_path(tail.to_string_path(), value.to_mut()) {
                Some((PathValue::IValue(node), _)) => {
                    if can_merge(node, patch, path.len()) {
                        merge(node, patch.clone());
                    }
                }
                Some(_) => break 'targets,
                None => {}
            }
            continue 'targets;
        }
        // A packed element stops the writer. Preserve its error in the apply phase.
        let ValueRef::Borrowed(node) = lookup(doc, path)? else {
            break;
        };
        if can_merge(node, patch, path.len()) {
            plan.collect(Cow::Borrowed(path), Some(node), patch);
        }
    }
    Ok(plan)
}

impl<'a> MutationPlan<'a> {
    /// Legacy targets were resolved against the original document. With auto-creation
    /// enabled each selector sees what preceding triplets on this key produced.
    pub(crate) fn stage_mset<M: Manager<V = IValue, O = IValue>>(
        &mut self,
        manager: &M,
        original: Option<&IValue>,
        path: Path,
        targets: Option<&'a [SetTarget]>,
        value: &'a IValue,
    ) -> RedisResult<()> {
        if path == JSON_ROOT_PATH || (original.is_none() && self.fields.is_empty()) {
            self.fields.clear();
            self.fields
                .insert(Cow::Borrowed(&[]), (true, Some(Cow::Borrowed(value))));
            return Ok(());
        }
        if let Some(targets) = targets {
            for target in targets {
                let path = Cow::Borrowed(target.path().elements.as_slice());
                let (add, valid) = match target {
                    SetTarget::Replace(_) => (false, true),
                    SetTarget::Add { final_len, .. } => (true, final_len.is_some()),
                };
                self.assign(path, Cow::Borrowed(value), add, valid)?;
            }
            return Ok(());
        }

        let mut query = compile_readonly(path.get_path())?;
        query.skip_admission();
        let doc = self.mset_source(manager, original, &query)?;
        let prepared =
            match prepare_set_with(manager, &doc, query, value, SetOptions::None, true, None) {
                Ok(prepared) => prepared,
                Err(RedisError::Str(ERR_RECURSION_LIMIT_EXCEEDED)) => return Ok(()),
                Err(error) => return Err(error),
            };
        // The writer skips the entire triplet on failed branch preparation.
        let Ok(additions) = prepared.additions else {
            return Ok(());
        };
        for addition in additions {
            let path = Cow::Owned(addition.path.elements);
            self.assign(path, Cow::Owned(addition.value), true, true)?;
        }
        for target in prepared.updates {
            let SetTarget::Replace(path) = target else {
                unreachable!("auto-creation records additions separately")
            };
            let path = Cow::Owned(path.elements);
            self.assign(path, Cow::Borrowed(value), false, true)?;
        }
        Ok(())
    }

    /// JSONPath needs a concrete value only when resolving targets again.
    fn mset_source<'s>(
        &'s self,
        manager: &impl Manager<V = IValue, O = IValue>,
        original: Option<&'s IValue>,
        query: &Query,
    ) -> RedisResult<Cow<'s, IValue>> {
        if let Some((_, Some(root))) = self.fields.get(&[][..]) {
            return Ok(Cow::Borrowed(root));
        }
        let doc = original.ok_or_else(err_bad_object)?;
        if self.fields.is_empty() {
            return Ok(Cow::Borrowed(doc));
        }
        // A plain path can only observe an earlier write to one of its prefixes.
        // Rebuild just that branch if needed, even on a large document.
        if let Some(keys) = root_key_chain(query.clone())? {
            let mut prefix = Vec::with_capacity(keys.len());
            for key in &keys {
                prefix.push(PTrackerElement::Key(key.clone()));
                if let Some((_, Some(value))) = self.fields.get(prefix.as_slice()) {
                    let branch =
                        nest_in_objects(manager, &keys[..prefix.len()], value.as_ref().clone())?;
                    return Ok(Cow::Owned(branch));
                }
            }
            return Ok(Cow::Borrowed(doc));
        }
        // Filters, wildcards and array selectors may observe other branches.
        let mut copy = doc.clone();
        for (path, existed, value) in self.visible_fields() {
            if let Some(value) = value {
                assign_below(&mut copy, path, !existed, value.clone())?;
            }
        }
        Ok(Cow::Owned(copy))
    }

    fn assign(
        &mut self,
        path: MutationPath<'a>,
        value: Cow<'a, IValue>,
        add: bool,
        valid_parent: bool,
    ) -> RedisResult<()> {
        if path.len() + value.calculate_value_depth() >= MAX_DEPTH {
            return Ok(());
        }
        for depth in 0..=path.len() {
            let Some((_, Some(previous))) = self.fields.get_mut(&path[..depth]) else {
                continue;
            };
            if depth < path.len() {
                // The new parent can accept a field even if the original could not.
                assign_below(previous.to_mut(), &path[depth..], add, value.into_owned())?;
            } else if !add {
                // A second legacy dict_add on the same field is a no-op.
                *previous = value;
            }
            return Ok(());
        }
        if valid_parent {
            self.fields.insert(path, (!add, Some(value)));
        }
        Ok(())
    }

    fn visible_fields(&self) -> impl Iterator<Item = (&[PTrackerElement], bool, Option<&IValue>)> {
        // A replacement or removal subsumes all previous edits below it.
        let mut previous: Option<&[PTrackerElement]> = None;
        self.fields
            .iter()
            .filter_map(move |(path, (existed, value))| {
                if (!existed && value.is_none()) || previous.is_some_and(|p| path.starts_with(p)) {
                    return None;
                }
                previous = Some(path);
                Some((path.as_ref(), *existed, value.as_deref()))
            })
    }

    fn collect(&mut self, path: MutationPath<'a>, original: Option<&IValue>, patch: &'a IValue) {
        // Only object-to-object merges preserve siblings under MODIFIED_ONLY.
        if let (Some(object), Some(fields)) =
            (original.and_then(IValue::as_object), patch.as_object())
        {
            if !self.fields.contains_key(&path) {
                for (key, value) in fields {
                    let mut child_path = Vec::with_capacity(path.len() + 1);
                    child_path.extend_from_slice(&path);
                    child_path.push(PTrackerElement::Key(key.as_str().to_owned()));
                    let child = object.get(key.as_str());
                    if value.is_null() {
                        self.fields
                            .insert(Cow::Owned(child_path), (child.is_some(), None));
                    } else {
                        self.collect(Cow::Owned(child_path), child, value);
                    }
                }
                return;
            }
        }

        // Borrow the patch unless a nested deletion or earlier edit changes its value.
        let previous = self.fields.remove(&path).and_then(|(_, v)| v);
        let value = if patch.is_object() && (previous.is_some() || has_deletion(patch)) {
            let mut result = previous.map_or(IValue::NULL, Cow::into_owned);
            merge(&mut result, patch.clone());
            Cow::Owned(result)
        } else {
            Cow::Borrowed(patch)
        };
        self.fields.insert(path, (original.is_some(), Some(value)));
    }

    pub(crate) fn validate(&self, rules: &Rules, doc: &IValue) -> RedisResult<()> {
        let mut edits: SmallVec<[Edit; 4]> = SmallVec::new();
        for (path, existed, value) in self.visible_fields() {
            let change = match (existed, value) {
                (true, Some(value)) => Change::Replace(value),
                (false, Some(value)) => Change::Insert {
                    value,
                    final_len: 0,
                },
                (true, None) => Change::Remove { final_len: 0 },
                (false, None) => continue,
            };
            edits.push(Edit { path, change });
        }
        if edits
            .iter()
            .any(|edit| !matches!(edit.change, Change::Replace(_)))
        {
            set_final_lengths(doc, &mut edits)?;
        }
        rules.validate_sorted(doc, &edits)
    }
}

/// Apply a nested assignment to a detached value, preserving legacy add vs replace.
fn assign_below(
    doc: &mut IValue,
    path: &[PTrackerElement],
    add: bool,
    value: IValue,
) -> RedisResult<()> {
    let mut path = PTracker {
        elements: path.to_vec(),
    }
    .to_string_path();
    let field = path.pop().expect("non-root assignment");
    let Some((PathValue::IValue(parent), _)) = follow_path(path, doc) else {
        return Ok(());
    };
    if let Some(obj) = parent.as_object_mut() {
        if obj.contains_key(field.as_str()) != add {
            obj.insert(field, value)?;
        }
    } else if !add {
        if let (Some(array), Ok(index)) = (parent.as_array_mut(), field.parse::<usize>()) {
            if let Some(slot) = array.get_mut(index) {
                *slot = value;
            } else if array.remove(index).is_some() {
                // Packed numbers have no addressable IValue slot.
                array.insert(index, value)?;
            }
        }
    }
    Ok(())
}

fn has_deletion(patch: &IValue) -> bool {
    patch.as_object().is_some_and(|fields| {
        fields
            .into_iter()
            .any(|(_, value)| value.is_null() || has_deletion(value))
    })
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

// Siblings share a final length even when recursive selectors interleave
// parents, or a merge both inserts and removes fields in the same object.
fn set_final_lengths(doc: &IValue, edits: &mut [Edit<'_>]) -> RedisResult<()> {
    fn parent<'a>(edit: &Edit<'a>) -> &'a [PTrackerElement] {
        &edit.path[..edit.path.len() - 1]
    }
    edits.sort_unstable_by_key(parent);
    for siblings in edits.chunk_by_mut(|a, b| parent(a) == parent(b)) {
        let mut len = node_at(doc, parent(&siblings[0]))?
            .len()
            .ok_or_else(err_bad_object)?;
        for edit in siblings.iter() {
            match edit.change {
                Change::Insert { .. } => len += 1,
                Change::Remove { .. } => len = len.checked_sub(1).ok_or_else(err_bad_object)?,
                _ => {}
            }
        }
        for edit in siblings {
            if let Change::Insert { final_len, .. } | Change::Remove { final_len } =
                &mut edit.change
            {
                *final_len = len;
            }
        }
    }
    edits.sort_unstable_by_key(|e| e.path);
    Ok(())
}

pub(crate) struct DeletePlan {
    paths: Vec<PTracker>,
}

pub(crate) fn prepare_delete(doc: &IValue, query: Query) -> DeletePlan {
    let mut paths = calc_once_with_paths(query, doc)
        .into_iter()
        .map(|m| m.path_tracker.unwrap())
        .filter(|p| !p.elements.is_empty())
        .collect();
    prepare_typed_paths_for_updating(&mut paths);
    DeletePlan { paths }
}

impl DeletePlan {
    pub(crate) fn validate(&self, rules: &Rules, doc: &IValue) -> RedisResult<()> {
        if rules.is_empty() {
            return Ok(());
        }
        let mut edits: SmallVec<[_; 4]> = self
            .paths
            .iter()
            .map(|p| Edit {
                path: &p.elements,
                change: Change::Remove { final_len: 0 },
            })
            .collect();
        set_final_lengths(doc, &mut edits)?;
        rules.validate_sorted(doc, &edits)
    }

    pub(crate) fn apply<O: Clone>(self, key: &mut impl WriteHolder<O, IValue>) -> RedisResult<i64> {
        self.paths.into_iter().try_fold(0, |acc, p| {
            key.delete_path(p.to_string_path()).map(|v| acc + v as i64)
        })
    }
}

pub(crate) struct ClearPlan {
    targets: Vec<(PTracker, Option<SelectValueType>)>,
}

pub(crate) fn prepare_clear(doc: &IValue, query: Query) -> RedisResult<ClearPlan> {
    use crate::commands::{clear_takes, prune_update_paths, typed_index};

    let mut targets: Vec<_> = calc_once_with_paths(query, doc)
        .into_iter()
        .filter(|m| clear_takes(m.res.as_ref()))
        .map(|m| {
            let kind = match m.res {
                ValueRef::Borrowed(v) => Some(v.get_type()),
                ValueRef::Owned(_) => None,
            };
            (m.path_tracker.unwrap(), kind)
        })
        .collect();
    prune_update_paths(&mut targets, |(p, _)| &p.elements, typed_index);
    // An individual packed number cannot be cleared. Its array can, so check
    // only after pruning descendants of a selected container.
    if targets.iter().any(|(_, v)| v.is_none()) {
        return Err(err_bad_object());
    }
    Ok(ClearPlan { targets })
}

impl ClearPlan {
    pub(crate) fn validate(&self, rules: &Rules, doc: &IValue) -> RedisResult<()> {
        use SelectValueType::*;
        let zero = IValue::from(0);
        let decimal = IValue::from(0.0);
        let object = IValue::from(ijson::IObject::new());
        let array = IValue::from(ijson::IArray::new());
        rules.validate(
            doc,
            self.targets.iter().map(|(p, v)| {
                let value = match v {
                    Some(Object) => &object,
                    Some(Array) => &array,
                    Some(Long) => &zero,
                    Some(Double) => &decimal,
                    _ => unreachable!("filtered by clear_takes"),
                };
                Edit {
                    path: &p.elements,
                    change: Change::Replace(value),
                }
            }),
        )
    }

    pub(crate) fn apply<O: Clone>(
        self,
        key: &mut impl WriteHolder<O, IValue>,
    ) -> RedisResult<usize> {
        self.targets.into_iter().try_fold(0, |acc, (p, _)| {
            key.clear(p.to_string_path()).map(|v| acc + v)
        })
    }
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

/// Multi-match writes validate the final state, then return one reply per match.
pub(crate) trait WritePlan<T> {
    fn validate(&self, rules: &Rules, doc: &IValue) -> RedisResult<()>;

    fn apply<M: Manager<V = IValue, O = IValue>>(
        self,
        manager: &M,
        key: &mut M::WriteHolder,
        ctx: &Context,
        command: &str,
    ) -> RedisResult<Vec<Option<T>>>;
}

/// The original reply order is independent of the order of the unique writes.
struct ScalarPlan<T> {
    replacements: SmallVec<[(PTracker, IValue); 4]>,
    promotions: Vec<(usize, IValue)>,
    additions: Vec<Addition<IValue>>,
    replies: Vec<Option<T>>,
}

impl<T> WritePlan<T> for ScalarPlan<T> {
    fn validate(&self, rules: &Rules, doc: &IValue) -> RedisResult<()> {
        let edits = self.replacements.iter().map(|(path, value)| Edit {
            path: &path.elements,
            change: Change::Replace(value),
        });
        rules.validate(doc, edits.chain(self.additions.iter().map(Addition::edit)))
    }

    fn apply<M: Manager<V = IValue, O = IValue>>(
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
pub(crate) fn prepare_transform<T>(
    manager: &impl Manager<V = IValue, O = IValue>,
    doc: &IValue,
    query: Query,
    seed: Option<IValue>,
    accepts: impl Fn(&IValue) -> bool,
    mut apply: impl FnMut(PathValue<'_, '_>) -> RedisResult<T>,
) -> RedisResult<impl WritePlan<T>> {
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
    Ok(ScalarPlan {
        replacements,
        promotions,
        additions,
        replies,
    })
}

struct ArrayPlan<T, A, D> {
    prepared: PreparedTargets<usize, T>,
    legacy_reply: Option<usize>,
    apply: A,
    delta: D,
}

impl<'a, T, A, D> WritePlan<T> for ArrayPlan<T, A, D>
where
    D: Fn(usize, usize, usize) -> RedisResult<Option<ArrayDelta<'a>>>,
    A: Fn(PathValue<'_, '_>, usize) -> RedisResult<T>,
{
    /// Validate one final array per path, preserving all occurrences for the writer.
    fn validate(&self, rules: &Rules, doc: &IValue) -> RedisResult<()> {
        let plan = &self.prepared;
        let mut changes = SmallVec::<[_; 4]>::new();
        for group in plan.targets.chunk_by(|a, b| a.0 == b.0) {
            let (path, _, len) = &group[0];
            if let Some(change) = (self.delta)(*len, group.len(), path.elements.len())? {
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
    fn apply<M: Manager<V = IValue, O = IValue>>(
        self,
        manager: &M,
        key: &mut M::WriteHolder,
        ctx: &Context,
        command: &str,
    ) -> RedisResult<Vec<Option<T>>> {
        let Self {
            prepared: mut plan,
            legacy_reply,
            apply,
            ..
        } = self;
        if !plan.additions.is_empty() {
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
}

fn prepare_array<'a, T: 'a>(
    manager: &impl Manager<V = IValue, O = IValue>,
    doc: &IValue,
    path: &Path,
    seed: Option<IValue>,
    legacy: bool,
    apply: impl Fn(PathValue<'_, '_>, usize) -> RedisResult<T> + 'a,
    delta: impl Fn(usize, usize, usize) -> RedisResult<Option<ArrayDelta<'a>>> + 'a,
) -> RedisResult<impl WritePlan<T> + 'a> {
    let mut legacy_reply = legacy.then_some(0);
    let prepared = prepare_targets(
        manager,
        doc,
        compile_readonly(path.get_path())?,
        seed,
        legacy_reply.as_mut(),
        |v| v.as_array().map(|a| a.len() as usize),
        &apply,
    )?;
    Ok(ArrayPlan {
        prepared,
        legacy_reply,
        apply,
        delta,
    })
}

/// ARRAPPEND has no explicit insertion index.
pub(crate) fn prepare_insert<'a>(
    manager: &impl Manager<V = IValue, O = IValue>,
    doc: &IValue,
    path: &Path,
    values: &'a [IValue],
    index: Option<i64>,
) -> RedisResult<impl WritePlan<usize> + 'a> {
    let depth = values
        .iter()
        .map(SelectValue::calculate_value_depth)
        .max()
        .unwrap_or(0);
    let apply = move |leaf: PathValue<'_, '_>, level| match index {
        Some(i) => crate::ivalue_manager::arr_insert_at(leaf, level, values, i, depth),
        None => crate::ivalue_manager::arr_append_at(leaf, level, values.iter().cloned(), depth),
    };
    let seed = matches!(index, None | Some(0)).then(|| ijson::IArray::new().into());
    let delta = move |len: usize, repeats: usize, level: usize| {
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
    };
    prepare_array(
        manager,
        doc,
        path,
        seed,
        index.is_some() && path.is_legacy(),
        apply,
        delta,
    )
}

pub(crate) fn prepare_pop(
    manager: &impl Manager<V = IValue, O = IValue>,
    doc: &IValue,
    path: &Path,
    index: i64,
) -> RedisResult<impl WritePlan<Option<IValue>>> {
    let apply = move |leaf: PathValue<'_, '_>, _| crate::ivalue_manager::arr_pop_at(leaf, index);
    let delta = move |len: usize, repeats: usize, _: usize| {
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
    };
    prepare_array(manager, doc, path, None, path.is_legacy(), apply, delta)
}

pub(crate) fn prepare_trim(
    manager: &impl Manager<V = IValue, O = IValue>,
    doc: &IValue,
    path: &Path,
    start: i64,
    stop: i64,
) -> RedisResult<impl WritePlan<usize>> {
    let apply =
        move |leaf: PathValue<'_, '_>, _| crate::ivalue_manager::arr_trim_at(leaf, start, stop);
    let delta = move |len: usize, repeats: usize, _: usize| {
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
    };
    prepare_array(manager, doc, path, None, path.is_legacy(), apply, delta)
}
