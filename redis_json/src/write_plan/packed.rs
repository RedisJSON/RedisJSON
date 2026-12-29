/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! Simulate only selected slots in the original numeric representation.
//! Rounding and type promotion must be visible to the next match, even
//! if a selector visits the same array index more than once.

use super::{
    err_bad_object, node_at, PTracker, PTrackerElement, RedisResult, SmallVec, ValueRef, WriteValue,
};
use crate::ivalue_manager::PathValue;
use ijson::array::{ArrayIterItemMut, ArraySliceMut, ArraySliceRef, IArray, TryFromIterator};
use ijson::IValue;
use PTrackerElement::Index;

// Keep the list of supported numeric types in one place for reads and writes.
macro_rules! numeric_types {
    ($f:ident) => {
        $f!(I8, U8, I16, U16, F16, BF16, I32, U32, F32, I64, U64, F64)
    };
}

pub(crate) fn prepare<T>(
    doc: &IValue,
    matches: &mut [(PTracker, usize, ValueRef<'_, IValue>)],
    apply: &mut impl for<'a> FnMut(PathValue<'a, 'a>) -> RedisResult<T>,
    replies: &mut [Option<T>],
    replacements: &mut SmallVec<[(PTracker, IValue); 4]>,
    promotions: &mut Vec<(usize, IValue)>,
) -> RedisResult<()> {
    let Some((Index(_), parent)) = matches[0].0.elements.split_last() else {
        return Err(err_bad_object());
    };
    let source = node_at(doc, parent)?
        .as_array()
        .ok_or_else(err_bad_object)?;
    let start = replacements.len();
    let mut indices: SmallVec<[usize; 4]> = SmallVec::new();
    let mut order: SmallVec<[_; 4]> = SmallVec::new();
    for (path, position, _) in matches {
        let Some(&Index(i)) = path.elements.last() else {
            return Err(err_bad_object());
        };
        if indices.last() != Some(&i) {
            indices.push(i);
            replacements.push((
                PTracker {
                    elements: std::mem::take(&mut path.elements),
                },
                IValue::NULL,
            ));
        }
        order.push((*position, indices.len() - 1));
    }
    // remove + insert on a singleton resets the array type in ijson. Keep
    // one spare slot when the actual array would remain nonempty.
    if indices.len() == 1 && source.len() > 1 {
        indices.push(indices[0]);
    }
    macro_rules! gather {
        ($($tag:ident),*) => {
            match source.as_slice() {
                $(ArraySliceRef::$tag(s)=>IArray::try_from_iter(indices.iter().map(|&i|s[i]))?,)*
                ArraySliceRef::Heterogeneous(_)=>return Err(err_bad_object()),
            }
        };
    }
    let mut scratch = numeric_types!(gather);
    order.sort_unstable();
    for (position, slot) in order {
        let tag = scratch.as_slice().type_tag();
        let target = PathValue::get_from_array(&mut scratch, slot).ok_or_else(err_bad_object)?;
        replies[position] = Some(apply(target)?);
        if tag != scratch.as_slice().type_tag() {
            // Reproduce the same widening at commit time, even if a later
            // operation on this slot produces a smaller final value.
            promotions.push((
                start + slot,
                scratch.iter().nth(slot).ok_or_else(err_bad_object)?.into(),
            ));
        }
    }
    for ((_, result), value) in replacements[start..].iter_mut().zip(scratch.iter()) {
        *result = value.into();
    }
    Ok(())
}

pub(crate) fn promote(
    doc: &mut IValue,
    path: &[PTrackerElement],
    value: IValue,
) -> RedisResult<()> {
    let Some((&Index(i), parent)) = path.split_last() else {
        return Err(err_bad_object());
    };
    let array = doc
        .node_mut(parent)?
        .as_array_mut()
        .ok_or_else(err_bad_object)?;
    array.remove(i).ok_or_else(err_bad_object)?;
    array.insert(i, value)?;
    Ok(())
}

pub(crate) fn store(doc: &mut IValue, path: &[PTrackerElement], value: IValue) -> RedisResult<()> {
    let Some((&Index(i), parent)) = path.split_last() else {
        *doc.node_mut(path)? = value;
        return Ok(());
    };
    let array = doc
        .node_mut(parent)?
        .as_array_mut()
        .ok_or_else(err_bad_object)?;
    macro_rules! store_at {
        ($($tag:ident),*) => {
            match array.as_mut_slice() {
                $(ArraySliceMut::$tag(s)=>ArrayIterItemMut::$tag(&mut s[i]).set_from_ivalue(&value),)*
                ArraySliceMut::Heterogeneous(s)=>{s[i]=value;true}
            }
        };
    }
    numeric_types!(store_at)
        .then_some(())
        .ok_or_else(err_bad_object)
}
