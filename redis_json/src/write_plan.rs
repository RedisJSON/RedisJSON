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

use crate::commands::prepare_typed_paths_for_updating;
use crate::manager::err_bad_object;
use crate::schema::{Change, Edit, Rules};
use ijson::IValue;
use json_path::calc_once_with_paths;
use json_path::json_path::{PTracker, PTrackerElement, Query};
use json_path::select_value::{SelectValue, ValueRef};
use redis_module::RedisResult;
use smallvec::SmallVec;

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
