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

pub(crate) mod packed;

use crate::auto_create::{
    attach_creations, auto_create_enabled, prepare_paths, Addition, CopyPlan, PreparedSet,
    SetTarget,
};
use crate::commands::prepare_typed_paths_for_updating;
use crate::manager::{err_bad_object, Manager, WriteHolder, WriteValue};
use crate::schema::{Change, Edit, Rules, SchemaValue};
use json_path::calc_once_with_paths;
use json_path::json_path::{PTracker, PTrackerElement, Query, UserPathTracker};
use json_path::select_value::{SelectValue, SelectValueType, ValueRef};
use redis_module::{Context, RedisError, RedisResult};
use smallvec::SmallVec;
use std::borrow::Borrow;

impl SetTarget {
    fn edit<'a, V>(&'a self, value: &'a V) -> Option<Edit<'a, V>> {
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

impl<O> Addition<O> {
    fn edit<V>(&self) -> Edit<'_, V>
    where
        O: Borrow<V>,
    {
        Edit {
            path: &self.path.elements,
            change: Change::Insert {
                value: self.value.borrow(),
                final_len: self.final_len,
            },
        }
    }
}

impl<O> PreparedSet<O, SetTarget> {
    pub(crate) fn validate<V: SchemaValue>(
        &self,
        rules: &Rules<V>,
        doc: &V,
        value: &V,
    ) -> RedisResult<()>
    where
        O: Borrow<V>,
    {
        let edits = self
            .updates
            .iter()
            .filter_map(|target| target.edit(value))
            .chain(self.additions.iter().flatten().map(Addition::edit));
        rules.validate(doc, edits)
    }
}

impl<O: Clone> CopyPlan<O> {
    pub(crate) fn validate<V: SchemaValue>(
        &self,
        rules: &Rules<V>,
        doc: &V,
        value: &V,
    ) -> RedisResult<()>
    where
        O: Borrow<V>,
    {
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

    pub(crate) fn apply<V: SelectValue>(
        self,
        key: &mut impl WriteHolder<O, V>,
        value: &O,
    ) -> RedisResult<(Vec<(String, redis_module::RedisValue)>, bool)>
    where
        O: Borrow<V>,
    {
        crate::auto_create::apply_copy::<O, V>(key, self, value)
    }
}

fn node_at<'a, V: SelectValue>(root: &'a V, path: &[PTrackerElement]) -> RedisResult<&'a V> {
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
fn set_final_lengths<V: SelectValue>(doc: &V, edits: &mut [Edit<'_, V>]) -> RedisResult<()> {
    fn parent<'a, V>(edit: &Edit<'a, V>) -> &'a [PTrackerElement] {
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

pub(crate) fn prepare_delete<V: SelectValue>(doc: &V, query: Query) -> DeletePlan {
    let mut paths = calc_once_with_paths(query, doc)
        .into_iter()
        .map(|m| m.path_tracker.unwrap())
        .filter(|p| !p.elements.is_empty())
        .collect();
    prepare_typed_paths_for_updating(&mut paths);
    DeletePlan { paths }
}

impl DeletePlan {
    pub(crate) fn validate<V: SchemaValue>(&self, rules: &Rules<V>, doc: &V) -> RedisResult<()> {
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

    pub(crate) fn apply<O: Clone, V: SelectValue>(
        self,
        key: &mut impl WriteHolder<O, V>,
    ) -> RedisResult<i64> {
        self.paths.into_iter().try_fold(0, |acc, p| {
            key.delete_path(p.to_string_path()).map(|v| acc + v as i64)
        })
    }
}

pub(crate) struct ClearPlan {
    targets: Vec<(PTracker, Option<SelectValueType>)>,
}

pub(crate) fn prepare_clear<V: SelectValue>(doc: &V, query: Query) -> RedisResult<ClearPlan> {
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
    pub(crate) fn validate<V: WriteValue>(&self, rules: &Rules<V>, doc: &V) -> RedisResult<()> {
        use SelectValueType::*;
        let zero = V::from(0);
        let decimal = V::from(0.0);
        let object = V::empty_object();
        let array = V::empty_array();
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

    pub(crate) fn apply<O: Clone, V: SelectValue>(
        self,
        key: &mut impl WriteHolder<O, V>,
    ) -> RedisResult<usize> {
        self.targets.into_iter().try_fold(0, |acc, (p, _)| {
            key.clear(p.to_string_path()).map(|v| acc + v)
        })
    }
}

/// Multi-match writes validate the final state, then return one reply per match.
pub(crate) trait WritePlan<V: WriteValue, T> {
    fn validate(&self, rules: &Rules<V>, doc: &V) -> RedisResult<()>;

    fn apply<M: Manager<V = V, O = V>>(
        self,
        manager: &M,
        key: &mut M::WriteHolder,
        ctx: &Context,
        command: &str,
    ) -> RedisResult<Vec<Option<T>>>;
}

/// The original reply order is independent of the order of the unique writes.
struct ScalarPlan<V, T> {
    replacements: SmallVec<[(PTracker, V); 4]>,
    promotions: Vec<(usize, V)>,
    additions: Vec<Addition<V>>,
    replies: Vec<Option<T>>,
}

impl<V: WriteValue, T> WritePlan<V, T> for ScalarPlan<V, T> {
    fn validate(&self, rules: &Rules<V>, doc: &V) -> RedisResult<()> {
        let edits = self.replacements.iter().map(|(path, value)| Edit {
            path: &path.elements,
            change: Change::Replace(value),
        });
        rules.validate(doc, edits.chain(self.additions.iter().map(Addition::edit)))
    }

    fn apply<M: Manager<V = V, O = V>>(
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
                doc.promote(&self.replacements[slot].0.elements, value)?;
            }
            for (path, value) in self.replacements {
                doc.store(&path.elements, value)?;
            }
        }
        Ok(self.replies)
    }
}

fn lookup<'a, V: SelectValue>(
    doc: &'a V,
    path: &[PTrackerElement],
) -> RedisResult<ValueRef<'a, V>> {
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
struct PreparedTargets<V, S, T> {
    targets: SmallVec<[(PTracker, usize, S); 4]>,
    additions: Vec<Addition<V>>,
    replies: Vec<Option<T>>,
}

fn prepare_targets<'a, V: WriteValue, S, T>(
    manager: &impl Manager<V = V, O = V>,
    doc: &'a V,
    query: Query,
    seed: Option<V>,
    select: impl Fn(ValueRef<'a, V>) -> Option<S>,
    mut create: impl FnMut(&mut V, usize) -> RedisResult<T>,
) -> RedisResult<PreparedTargets<V, S, T>> {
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
                let leaf = addition.value.node_mut(relative)?;
                replies[index] = Some(create(leaf, matches[index].path.elements.len())?);
            }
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
pub(crate) fn prepare_transform<V: WriteValue, T>(
    manager: &impl Manager<V = V, O = V>,
    doc: &V,
    query: Query,
    seed: Option<V>,
    accepts: impl Fn(&V) -> bool,
    mut apply: impl FnMut(V::Slot<'_>) -> RedisResult<T>,
) -> RedisResult<impl WritePlan<V, T>> {
    let PreparedTargets {
        mut targets,
        additions,
        mut replies,
    } = prepare_targets(
        manager,
        doc,
        query,
        seed,
        |value| accepts(&value).then_some(value),
        |leaf, _| apply(leaf.slot()),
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
                replies[*index] = Some(apply(result.slot())?);
            }
            let path = PTracker {
                elements: std::mem::take(&mut group[0].0.elements),
            };
            replacements.push((path, result));
        } else {
            doc.prepare_packed(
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
