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

use crate::auto_create::{Addition, CopyPlan, PreparedSet, SetTarget};
use crate::commands::prepare_typed_paths_for_updating;
use crate::manager::{err_bad_object, WriteHolder};
use crate::schema::{Change, Edit, Rules, SchemaValue};
use json_path::calc_once_with_paths;
use json_path::json_path::{PTracker, PTrackerElement, Query, UserPathTracker};
use json_path::select_value::{SelectValue, ValueRef};
use redis_module::RedisResult;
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
