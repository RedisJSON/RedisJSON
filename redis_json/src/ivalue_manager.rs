/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use crate::manager::{
    err_bson_trailing_bytes, err_invalid_path, err_json, err_recursion_limit_exceeded, Manager,
    NumOp, ReadHolder, WriteHolder, WriteValue,
};
use crate::number::number_op_result;
use crate::redisjson::normalize_arr_start_index;
use crate::write_plan::packed;
use crate::Format;
use crate::REDIS_JSON_TYPE;
use bson::{from_document, Document};
use ijson::array::{ArrayTag, IArray, TryExtend};
use ijson::{
    DestructuredMut, FPHAConfig, FloatType, INumber, IObject, IString, IValue, IValueDeserSeed,
};
use json_path::json_path::{
    abs_index, range_indexes, PTracker, PTrackerElement, UserPathTracker, WriteStep,
};
use json_path::select_value::{SelectValue, ValueRef, MAX_DEPTH};
use redis_module::key::{verify_type, KeyFlags, RedisKey, RedisKeyWritable};
use redis_module::raw::{self as rawmod, RedisModuleKey, Status};
use redis_module::RedisError;
use redis_module::{Context, NotifyEvent, RedisResult, RedisString};
use serde::Serialize;
use serde_json::Number;
use smallvec::SmallVec;
use std::io::Cursor;
use std::marker::PhantomData;
use std::mem::size_of;
use std::ops::ControlFlow;
use std::ptr::null;

use crate::redisjson::RedisJSON;

pub struct IValueKeyHolderWrite<'a> {
    key: RedisKeyWritable,
    key_name: RedisString,
    val: Option<&'a mut RedisJSON<IValue>>,
}

#[derive(Debug)]
pub enum PathValue<'a, 'b: 'a> {
    /// Mutable reference to an IValue
    IValue(&'a mut IValue),
    /// Mutable reference to the IValue array which contains i8s, and its index
    I8(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains u8s, and its index
    U8(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains i16s, and its index
    I16(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains u16s, and its index
    U16(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains f16s, and its index
    F16(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains bf16s, and its index
    BF16(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains i32s, and its index
    I32(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains u32s, and its index
    U32(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains f32s, and its index
    F32(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains i64s, and its index
    I64(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains u64s, and its index
    U64(&'b mut IArray, usize),
    /// Mutable reference to the IValue array which contains f64s, and its index
    F64(&'b mut IArray, usize),
}

impl<'a, 'b: 'a> PathValue<'a, 'b> {
    pub(crate) fn get_from_array(array: &'b mut IArray, index: usize) -> Option<Self> {
        if index >= array.len() as usize {
            return None;
        }
        let type_tag = array.as_slice().type_tag();
        match type_tag {
            ArrayTag::I8 => Some(PathValue::I8(array, index)),
            ArrayTag::U8 => Some(PathValue::U8(array, index)),
            ArrayTag::I16 => Some(PathValue::I16(array, index)),
            ArrayTag::U16 => Some(PathValue::U16(array, index)),
            ArrayTag::F16 => Some(PathValue::F16(array, index)),
            ArrayTag::BF16 => Some(PathValue::BF16(array, index)),
            ArrayTag::I32 => Some(PathValue::I32(array, index)),
            ArrayTag::U32 => Some(PathValue::U32(array, index)),
            ArrayTag::F32 => Some(PathValue::F32(array, index)),
            ArrayTag::I64 => Some(PathValue::I64(array, index)),
            ArrayTag::U64 => Some(PathValue::U64(array, index)),
            ArrayTag::F64 => Some(PathValue::F64(array, index)),
            ArrayTag::Heterogeneous => Some(PathValue::IValue(array.get_mut(index).unwrap())),
        }
    }
}

pub(crate) fn follow_path(
    path: Vec<String>,
    root: &mut IValue,
) -> Option<(PathValue<'_, '_>, usize)> {
    path.into_iter().try_fold(
        (PathValue::IValue(root), 0_usize),
        |(target, depth), token| {
            let PathValue::IValue(target) = target else {
                return None;
            };
            let new_target = match target.destructure_mut() {
                DestructuredMut::Object(obj) => {
                    obj.get_mut(token.as_str()).map(PathValue::IValue)?
                }
                DestructuredMut::Array(array) => {
                    let index = token.parse::<usize>().ok()?;
                    PathValue::get_from_array(array, index)?
                }
                _ => return None,
            };
            Some((new_target, depth + 1))
        },
    )
}

///
/// Updates a value at a given `path`, starting from `root`
///
/// The value is modified by `func`, which is called on the current value.
/// If the returned value from `func` is [`Err`], the current value remains (although it could be modified by `func`)
///
fn update<F, T>(path: Vec<String>, root: &mut IValue, func: F) -> RedisResult<T>
where
    F: FnOnce(PathValue<'_, '_>, usize) -> RedisResult<T>,
{
    follow_path(path, root).map_or_else(
        || Err(err_invalid_path()),
        |(target, depth)| func(target, depth),
    )
}

///
/// Removes a value at a given `path`, starting from `root`
///
fn remove(mut path: Vec<String>, root: &mut IValue) -> bool {
    let Some(token) = path.pop() else {
        return false;
    };
    follow_path(path, root)
        .and_then(|(target, _depth)| {
            let PathValue::IValue(target) = target else {
                return None;
            };
            match target.destructure_mut() {
                DestructuredMut::Object(obj) => obj.remove(token.as_str()),
                DestructuredMut::Array(arr) => arr.remove(token.parse::<usize>().ok()?),
                _ => None,
            }
        })
        .is_some()
}

/// Visit every node `steps` selects below `node`, in match order, with mutable access.
/// `depth` is the depth of `node`. Mirrors json_path's evaluators,
/// `PathCalculator::calc_with_paths_on_ir` and `PathCalculator::calc_static`, for the
/// segments a [`WriteStep`] can hold; a typed-array element is visited as its
/// `PathValue` variant, as [`follow_path`] would resolve it.
///
/// Steps that select at most one node (a key, a single index) are followed in a loop, so
/// a static path costs no call per segment; the walk fans out only at a step that can
/// select several nodes.
#[inline]
fn visit_steps_mut<F>(
    mut node: &mut IValue,
    mut steps: &[WriteStep<'_>],
    mut depth: usize,
    visit: &mut F,
) -> ControlFlow<RedisError>
where
    F: FnMut(PathValue<'_, '_>, usize) -> ControlFlow<RedisError>,
{
    loop {
        match steps {
            [] => return visit(PathValue::IValue(node), depth),
            [WriteStep::Key(key), rest @ ..] => {
                match node.as_object_mut().and_then(|obj| obj.get_mut(*key)) {
                    Some(child) => node = child,
                    None => return ControlFlow::Continue(()),
                }
                steps = rest;
                depth += 1;
            }
            [WriteStep::Indexes([index]), rest @ ..] => {
                let Some(arr) = node.as_array_mut() else {
                    return ControlFlow::Continue(());
                };
                let i = abs_index(*index, arr.len() as usize);
                if rest.is_empty() {
                    return PathValue::get_from_array(arr, i)
                        .map_or(ControlFlow::Continue(()), |target| visit(target, depth + 1));
                }
                // A typed-array element is a number: no further segment selects anything below it.
                match arr.get_mut(i) {
                    Some(child) => node = child,
                    None => return ControlFlow::Continue(()),
                }
                steps = rest;
                depth += 1;
            }
            _ => return visit_fan_out_mut(node, steps, depth, visit),
        }
    }
}

/// [`visit_steps_mut`] at a step that can select several nodes.
fn visit_fan_out_mut<F>(
    node: &mut IValue,
    steps: &[WriteStep<'_>],
    depth: usize,
    visit: &mut F,
) -> ControlFlow<RedisError>
where
    F: FnMut(PathValue<'_, '_>, usize) -> ControlFlow<RedisError>,
{
    let Some((step, rest)) = steps.split_first() else {
        return visit(PathValue::IValue(node), depth);
    };
    match *step {
        WriteStep::Key(key) => {
            if let Some(child) = node.as_object_mut().and_then(|obj| obj.get_mut(key)) {
                visit_steps_mut(child, rest, depth + 1, visit)?;
            }
        }
        WriteStep::Keys(keys) => {
            if let Some(obj) = node.as_object_mut() {
                for key in keys {
                    if let Some(child) = obj.get_mut(&**key) {
                        visit_steps_mut(child, rest, depth + 1, visit)?;
                    }
                }
            }
        }
        WriteStep::All => match node.destructure_mut() {
            DestructuredMut::Object(obj) => {
                for (_, child) in obj.iter_mut() {
                    visit_steps_mut(child, rest, depth + 1, visit)?;
                }
            }
            DestructuredMut::Array(arr) => {
                for i in 0..arr.len() as usize {
                    visit_element_mut(arr, i, rest, depth + 1, visit)?;
                }
            }
            _ => {}
        },
        WriteStep::Indexes(indexes) => {
            if let Some(arr) = node.as_array_mut() {
                let len = arr.len() as usize;
                for &index in indexes {
                    let i = abs_index(index, len);
                    visit_element_mut(arr, i, rest, depth + 1, visit)?;
                }
            }
        }
        WriteStep::Range { start, end, step } => {
            if let Some(arr) = node.as_array_mut() {
                for i in range_indexes(start, end, step, arr.len() as usize) {
                    visit_element_mut(arr, i, rest, depth + 1, visit)?;
                }
            }
        }
    }
    ControlFlow::Continue(())
}

/// Element `i` of `arr` (none if out of range); `depth` is the element's depth.
fn visit_element_mut<F>(
    arr: &mut IArray,
    i: usize,
    rest: &[WriteStep<'_>],
    depth: usize,
    visit: &mut F,
) -> ControlFlow<RedisError>
where
    F: FnMut(PathValue<'_, '_>, usize) -> ControlFlow<RedisError>,
{
    if rest.is_empty() {
        return PathValue::get_from_array(arr, i)
            .map_or(ControlFlow::Continue(()), |target| visit(target, depth));
    }
    // A typed-array element is a number: no further segment selects anything below it.
    match arr.get_mut(i) {
        Some(child) => visit_steps_mut(child, rest, depth, visit),
        None => ControlFlow::Continue(()),
    }
}

/// Run `op` on every match of `steps` below `root`, collecting one reply per match.
/// `op` returns `None` for a match it does not take.
fn for_each_match<T, F>(
    root: &mut IValue,
    steps: &[WriteStep<'_>],
    mut op: F,
) -> RedisResult<Vec<Option<T>>>
where
    F: FnMut(PathValue<'_, '_>, usize) -> RedisResult<Option<T>>,
{
    let mut res = Vec::new();
    let flow = visit_steps_mut(
        root,
        steps,
        0,
        &mut |target, depth| match op(target, depth) {
            Ok(r) => {
                res.push(r);
                ControlFlow::Continue(())
            }
            Err(e) => ControlFlow::Break(e),
        },
    );
    match flow {
        ControlFlow::Continue(()) => Ok(res),
        ControlFlow::Break(e) => Err(e),
    }
}

/// [`WriteHolder::bool_toggle_steps`] below `root`.
fn bool_toggle_walk(root: &mut IValue, steps: &[WriteStep<'_>]) -> RedisResult<Vec<Option<bool>>> {
    for_each_match(root, steps, |v, _depth| {
        let PathValue::IValue(target) = &v else {
            return Ok(None);
        };
        if !target.is_bool() {
            return Ok(None);
        }
        bool_toggle_at(v).map(Some)
    })
}

/// [`WriteHolder::clear_steps`] below `root`.
/// `None` leaves the command to the two-phase path.
fn clear_walk(root: &mut IValue, steps: &[WriteStep<'_>]) -> RedisResult<Option<usize>> {
    // CLEAR on a typed-array element it takes is an error that stops the command part
    // way. The two-phase command clears in its own order (higher indexes first), so
    // it would stop at a different match and leave a different partial result: leave
    // such a path to it. Only a last step that selects array elements can reach one.
    if matches!(
        steps.last(),
        Some(WriteStep::All | WriteStep::Indexes(_) | WriteStep::Range { .. })
    ) {
        let found = visit_steps_mut(root, steps, 0, &mut |v, _depth| {
            if !matches!(v, PathValue::IValue(_)) && takes(&v, crate::commands::clear_takes) {
                ControlFlow::Break(crate::manager::err_bad_object())
            } else {
                ControlFlow::Continue(())
            }
        });
        if found.is_break() {
            return Ok(None);
        }
    }
    let mut cleared = 0;
    let flow = visit_steps_mut(root, steps, 0, &mut |v, _depth| {
        if !takes(&v, crate::commands::clear_takes) {
            return ControlFlow::Continue(());
        }
        match clear_at(v) {
            Ok(n) => {
                cleared += n;
                ControlFlow::Continue(())
            }
            Err(e) => ControlFlow::Break(e),
        }
    });
    match flow {
        ControlFlow::Continue(()) => Ok(Some(cleared)),
        ControlFlow::Break(e) => Err(e),
    }
}

/// [`WriteHolder::arr_insert_steps`] below `root`.
fn arr_insert_walk(
    root: &mut IValue,
    steps: &[WriteStep<'_>],
    args: &[IValue],
    index: i64,
    operand_depth: usize,
) -> RedisResult<Vec<Option<usize>>> {
    // Check every array before changing any, in match order.
    let checked = visit_steps_mut(root, steps, 0, &mut |v, depth| {
        let PathValue::IValue(target) = &v else {
            return ControlFlow::Continue(());
        };
        let Some(arr) = target.as_array() else {
            return ControlFlow::Continue(());
        };
        match crate::array_index::insertion_index(index, arr.len() as usize)
            .and_then(|_| crate::auto_create::validate_array_depth(depth, operand_depth))
        {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    });
    if let ControlFlow::Break(e) = checked {
        return Err(e);
    }
    for_each_match(root, steps, |v, depth| {
        let PathValue::IValue(target) = &v else {
            return Ok(None);
        };
        if !target.is_array() {
            return Ok(None);
        }
        arr_insert_at(v, depth, args, index, operand_depth).map(Some)
    })
}

/// [`WriteHolder::arr_pop_steps`] below `root`.
fn arr_pop_walk(
    root: &mut IValue,
    steps: &[WriteStep<'_>],
    index: i64,
) -> RedisResult<Vec<Option<Option<IValue>>>> {
    for_each_match(root, steps, |v, _depth| {
        let PathValue::IValue(target) = &v else {
            return Ok(None);
        };
        if !target.is_array() {
            return Ok(None);
        }
        arr_pop_at(v, index).map(Some)
    })
}

/// [`WriteHolder::arr_trim_steps`] below `root`.
fn arr_trim_walk(
    root: &mut IValue,
    steps: &[WriteStep<'_>],
    start: i64,
    stop: i64,
) -> RedisResult<Vec<Option<usize>>> {
    for_each_match(root, steps, |v, _depth| {
        let PathValue::IValue(target) = &v else {
            return Ok(None);
        };
        if !target.is_array() {
            return Ok(None);
        }
        arr_trim_at(v, start, stop).map(Some)
    })
}

/// TOGGLE on one boolean: its new value.
pub(crate) fn bool_toggle_at(v: PathValue<'_, '_>) -> RedisResult<bool> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    if let DestructuredMut::Bool(mut bool_mut) = v.destructure_mut() {
        //Using DestructuredMut in order to modify a `Bool` variant
        let val = bool_mut.get() ^ true;
        bool_mut.set(val);
        Ok(val)
    } else {
        Err(err_json("bool"))
    }
}

/// ARRINSERT on one array: its new length.
pub(crate) fn arr_insert_at(
    v: PathValue<'_, '_>,
    depth: usize,
    args: &[IValue],
    idx: i64,
    operand_depth: usize,
) -> RedisResult<usize> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    v.as_array_mut()
        .map(|arr| {
            let idx = crate::array_index::insertion_index(idx, arr.len() as usize)?;
            if depth + 1 + operand_depth >= MAX_DEPTH {
                return Err(err_recursion_limit_exceeded());
            }

            arr.try_extend(args.iter().cloned())
                .map_err(|e| RedisError::String(e.to_string()))?;
            use ijson::array::ArraySliceMut::*;
            match arr.as_mut_slice() {
                Heterogeneous(slice) => slice[idx as _..].rotate_right(args.len()),
                I8(slice) => slice[idx as _..].rotate_right(args.len()),
                U8(slice) => slice[idx as _..].rotate_right(args.len()),
                I16(slice) => slice[idx as _..].rotate_right(args.len()),
                U16(slice) => slice[idx as _..].rotate_right(args.len()),
                F16(slice) => slice[idx as _..].rotate_right(args.len()),
                BF16(slice) => slice[idx as _..].rotate_right(args.len()),
                I32(slice) => slice[idx as _..].rotate_right(args.len()),
                U32(slice) => slice[idx as _..].rotate_right(args.len()),
                F32(slice) => slice[idx as _..].rotate_right(args.len()),
                I64(slice) => slice[idx as _..].rotate_right(args.len()),
                U64(slice) => slice[idx as _..].rotate_right(args.len()),
                F64(slice) => slice[idx as _..].rotate_right(args.len()),
            };
            Ok(arr.len() as usize)
        })
        .unwrap_or_else(|| Err(err_json("array")))
}

/// ARRPOP on one array: the element removed (none for an empty array).
pub(crate) fn arr_pop_at(v: PathValue<'_, '_>, index: i64) -> RedisResult<Option<IValue>> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    v.as_array_mut()
        .map(|array| {
            if array.is_empty() {
                return None;
            }
            // Verify legal index in bounds
            let len = array.len() as i64;
            let index = normalize_arr_start_index(index, len) as usize;
            array.remove(index)
        })
        .ok_or_else(|| err_json("array"))
}

/// ARRTRIM on one array: its new length.
pub(crate) fn arr_trim_at(v: PathValue<'_, '_>, start: i64, stop: i64) -> RedisResult<usize> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    v.as_array_mut()
        .map(|array| {
            let range = crate::array_index::trim_range(start, stop, array.len() as usize);

            use ijson::array::ArraySliceMut::*;
            match array.as_mut_slice() {
                Heterogeneous(slice) => slice[0..].rotate_left(range.start),
                I8(slice) => slice[0..].rotate_left(range.start),
                U8(slice) => slice[0..].rotate_left(range.start),
                I16(slice) => slice[0..].rotate_left(range.start),
                U16(slice) => slice[0..].rotate_left(range.start),
                F16(slice) => slice[0..].rotate_left(range.start),
                BF16(slice) => slice[0..].rotate_left(range.start),
                I32(slice) => slice[0..].rotate_left(range.start),
                U32(slice) => slice[0..].rotate_left(range.start),
                F32(slice) => slice[0..].rotate_left(range.start),
                I64(slice) => slice[0..].rotate_left(range.start),
                U64(slice) => slice[0..].rotate_left(range.start),
                F64(slice) => slice[0..].rotate_left(range.start),
            };
            array.truncate(range.end - range.start);
            array.len() as usize
        })
        .ok_or_else(|| err_json("array"))
}

/// CLEAR on one match: 1 when it was cleared, 0 when it holds nothing to clear.
fn clear_at(v: PathValue<'_, '_>) -> RedisResult<usize> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    match v.destructure_mut() {
        DestructuredMut::Object(obj) => {
            obj.clear();
            Ok(1)
        }
        DestructuredMut::Array(arr) => {
            arr.clear();
            Ok(1)
        }
        DestructuredMut::Number(n) if n.has_decimal_point() => {
            *n = INumber::try_from(0.0).map_err(|_| crate::manager::err_not_a_number())?;
            Ok(1)
        }
        DestructuredMut::Number(n) => {
            *n = INumber::from(0);
            Ok(1)
        }
        _ => Ok(0),
    }
}

/// Whether `pred` holds for the value at `v`, read as the path evaluator reads it (a
/// typed-array element as an owned number).
fn takes(v: &PathValue<'_, '_>, pred: impl Fn(&IValue) -> bool) -> bool {
    match v {
        PathValue::IValue(target) => pred(target),
        PathValue::I8(arr, i)
        | PathValue::U8(arr, i)
        | PathValue::I16(arr, i)
        | PathValue::U16(arr, i)
        | PathValue::F16(arr, i)
        | PathValue::BF16(arr, i)
        | PathValue::I32(arr, i)
        | PathValue::U32(arr, i)
        | PathValue::F32(arr, i)
        | PathValue::I64(arr, i)
        | PathValue::U64(arr, i)
        | PathValue::F64(arr, i) => {
            SelectValue::get_index(<IArray as AsRef<IValue>>::as_ref(arr), *i)
                .is_some_and(|e| pred(&e))
        }
    }
}

/// STRAPPEND on one string.
fn str_append_at(v: PathValue<'_, '_>, s: &str) -> RedisResult<usize> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    v.as_string_mut()
        .map(|v_str| {
            let new_str = [v_str.as_str(), s].concat();
            *v_str = IString::intern(&new_str);
            Ok(new_str.len())
        })
        .unwrap_or_else(|| Err(err_json("string")))
}

/// ARRAPPEND on one array.
pub(crate) fn arr_append_at(
    v: PathValue<'_, '_>,
    depth: usize,
    args: impl IntoIterator<Item = IValue>,
    operand_depth: usize,
) -> RedisResult<usize> {
    let PathValue::IValue(v) = v else {
        return Err(crate::manager::err_bad_object());
    };
    v.as_array_mut()
        .map(|arr| {
            crate::auto_create::validate_array_depth(depth, operand_depth)?;

            arr.try_extend(args)
                .map_err(|e| RedisError::String(e.to_string()))?;
            Ok(arr.len() as usize)
        })
        .unwrap_or_else(|| Err(err_json("array")))
}

/// Decode a STRAPPEND operand: it must be a JSON string.
fn str_append_operand(val: &str) -> RedisResult<String> {
    match serde_json::from_str(val)? {
        serde_json::Value::String(s) => Ok(s),
        _ => Err(err_json("string")),
    }
}

/// Decode the suffix once, only if the path matches a string.
pub(crate) fn str_append_operation(
    json: &str,
) -> impl FnMut(PathValue<'_, '_>) -> RedisResult<usize> + '_ {
    let mut operand = None;
    move |target| {
        let suffix = match &operand {
            Some(value) => value,
            None => operand.insert(str_append_operand(json)?),
        };
        str_append_at(target, suffix)
    }
}

enum NumOpResult {
    INumber(INumber),
    U64(u64),
    I64(i64),
    F64(f64),
}

/// A decoded NUMINCRBY / NUMMULTBY / NUMPOWBY operand.
pub(crate) struct NumOperand {
    value: serde_json::Value,
    as_f64: f64,
}

impl NumOperand {
    pub(crate) fn parse(num: &str) -> RedisResult<Self> {
        let value = serde_json::from_str(num)?;
        let serde_json::Value::Number(n) = &value else {
            return Err(RedisError::Str("bad input number"));
        };
        let as_f64 = n.as_f64().ok_or(crate::manager::err_not_a_number())?;
        Ok(Self { value, as_f64 })
    }

    pub(crate) fn apply(&self, target: PathValue<'_, '_>, op: NumOp) -> RedisResult<Number> {
        match op {
            NumOp::Incr => num_op_at(target, self, i128::checked_add, |a, b| a + b),
            NumOp::Mult => num_op_at(target, self, i128::checked_mul, |a, b| a * b),
            NumOp::Pow => num_op_at(
                target,
                self,
                |a, b| a.checked_pow(u32::try_from(b).ok()?),
                f64::powf,
            ),
        }?
        .into_number()
    }

    pub(crate) fn operation(
        num: &str,
        op: NumOp,
    ) -> impl FnMut(PathValue<'_, '_>) -> RedisResult<Number> + '_ {
        // Preserve the existing no-match behavior for invalid operands.
        let mut operand = None;
        move |target| {
            let parsed = match &operand {
                Some(o) => o,
                None => operand.insert(Self::parse(num)?),
            };
            parsed.apply(target, op)
        }
    }
}

impl NumOpResult {
    fn into_number(self) -> RedisResult<Number> {
        match self {
            Self::INumber(n) => if n.has_decimal_point() {
                n.to_f64().and_then(serde_json::Number::from_f64)
            } else {
                n.to_i64().map(Into::into)
            }
            .ok_or(crate::manager::err_not_a_number()),
            Self::U64(n) => Ok(n.into()),
            Self::I64(n) => Ok(n.into()),
            Self::F64(n) => {
                Ok(serde_json::Number::from_f64(n).ok_or(crate::manager::err_not_a_number())?)
            }
        }
    }
}

/// Apply a number operation to one number (a document value or a typed-array element).
fn num_op_at<F1, F2>(
    v: PathValue<'_, '_>,
    operand: &NumOperand,
    op_int: F1,
    op_float: F2,
) -> RedisResult<NumOpResult>
where
    F1: Fn(i128, i128) -> Option<i128>,
    F2: Fn(f64, f64) -> f64,
{
    let in_value = &operand.value;
    use half::{bf16, f16};

    // Macro to generate repetitive match arms for different numeric array types
    macro_rules! generate_array_match_arms {
        (
            $v:expr,
            $in_value_f64:expr,
            integer: [$($int_variant:ident => $int_type:ty),* $(,)?],
            half_float: [$($hf_variant:ident => $hf_type:ty),* $(,)?],
            float: [$($f_variant:ident => $f_type:ty),* $(,)?]
        ) => {
            match $v {
                PathValue::IValue(v) => {
                    let new_val = number_op_result(v, in_value, op_int, op_float)?;
                    *v = IValue::from(new_val.clone());
                    Ok(NumOpResult::INumber(new_val))
                }
                $(
                    PathValue::$int_variant(num1_slice, index) => {
                        let num2_i128 = in_value.as_i64().map(|v| v as i128)
                            .or_else(|| in_value.as_u64().map(|v| v as i128));

                        let new_val = match num2_i128 {
                            Some(num2) => {
                                // SAFETY: index is in bounds and type is checked at creation of PathValue
                                let current = num1_slice
                                    .as_mut_slice_of::<$int_type>()
                                    .unwrap()
                                    .get_mut(index)
                                    .unwrap();
                                let result = op_int(*current as i128, num2)
                                    .ok_or(crate::manager::err_numeric_overflow())?;
                                let ret = i64::try_from(result).map(NumOpResult::I64)
                                    .or_else(|_| u64::try_from(result).map(NumOpResult::U64))
                                    .map_err(|_| crate::manager::err_numeric_overflow())?;
                                if let Ok(fit_val) = <$int_type>::try_from(result) {
                                    *current = fit_val;
                                } else {
                                    // If the result is not a $int_type, we need remove the current value and insert the new value
                                    // Promotion mechanism will promote the array to the smallest type that can fit the result
                                    num1_slice.remove(index);
                                    match ret {
                                        NumOpResult::I64(v) => num1_slice.insert(index, v)?,
                                        NumOpResult::U64(v) => num1_slice.insert(index, v)?,
                                        _ => unreachable!(),
                                    }
                                }
                                ret
                            }
                            // Not an integer
                            None => {
                                let num1 = num1_slice
                                    .as_mut_slice_of::<$int_type>()
                                    .unwrap()
                                    .get(index)
                                    .unwrap().clone();
                                let new_val = op_float(num1 as f64, $in_value_f64).try_into()?;
                                num1_slice.remove(index);
                                num1_slice.insert(index, new_val)?;
                                NumOpResult::F64(new_val)
                            }
                        };
                        Ok(new_val)
                    }
                )*
                $(
                    PathValue::$hf_variant(num1_slice, index) => {
                        let num1 = num1_slice
                            .as_mut_slice_of::<$hf_type>()
                            .unwrap()
                            .get_mut(index)
                            .unwrap();
                        let new_val = op_float(f64::from(*num1), $in_value_f64);
                        if !new_val.is_finite() {
                            return Err(crate::manager::err_not_a_number());
                        }
                        let narrowed = <$hf_type>::from_f64(new_val);
                        if narrowed.is_finite() {
                            *num1 = narrowed;
                            Ok(NumOpResult::F64(f64::from(narrowed)))
                        } else {
                            num1_slice.remove(index);
                            num1_slice.insert(index, new_val)?;
                            Ok(NumOpResult::F64(new_val))
                        }
                    }
                )*
                $(
                    PathValue::$f_variant(num1_slice, index) => {
                        let num1 = num1_slice
                            .as_mut_slice_of::<$f_type>()
                            .unwrap()
                            .get_mut(index)
                            .unwrap();
                        let new_val = op_float(f64::from(*num1), $in_value_f64);
                        if !new_val.is_finite() {
                            return Err(crate::manager::err_numeric_overflow());
                        }
                        let narrowed = new_val as $f_type;
                        if narrowed.is_finite() {
                            *num1 = narrowed;
                            Ok(NumOpResult::F64(narrowed as f64))
                        } else {
                            num1_slice.remove(index);
                            num1_slice.insert(index, new_val)?;
                            Ok(NumOpResult::F64(new_val))
                        }
                    }
                )*
            }
        };
    }

    // SAFETY: index is in bounds and type is checked at creation of PathValue
    generate_array_match_arms!(
        v,
        operand.as_f64,
        integer: [
            I8 => i8, U8 => u8, I16 => i16, U16 => u16,
            I32 => i32, U32 => u32, I64 => i64, U64 => u64,
        ],
        half_float: [F16 => f16, BF16 => bf16],
        float: [F32 => f32, F64 => f64]
    )
}

impl<'a> IValueKeyHolderWrite<'a> {
    fn do_op<F, T>(&mut self, paths: Vec<String>, op_fun: F) -> RedisResult<T>
    where
        F: FnOnce(PathValue<'_, '_>, usize) -> RedisResult<T>,
    {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        update(paths, root, op_fun)
    }

    fn do_num_op(&mut self, path: Vec<String>, num: &str, op: NumOp) -> RedisResult<Number> {
        let operand = NumOperand::parse(num)?;
        self.do_op(path, |target, _| operand.apply(target, op))
    }

    fn get_json_holder(&mut self) -> RedisResult<()> {
        if self.val.is_none() {
            self.val = self.key.get_value::<RedisJSON<IValue>>(&REDIS_JSON_TYPE)?;
        }
        Ok(())
    }

    fn set_root(&mut self, data: IValue) -> RedisResult<bool> {
        self.get_json_holder()?;
        if let Some(val) = &mut self.val {
            val.data = data
        } else {
            self.key.set_value(&REDIS_JSON_TYPE, RedisJSON { data })?
        }
        Ok(true)
    }
}

impl WriteValue for IValue {
    type Slot<'a> = PathValue<'a, 'a>;
    fn slot(&mut self) -> Self::Slot<'_> {
        PathValue::IValue(self)
    }
    fn empty_object() -> Self {
        IObject::new().into()
    }
    fn empty_array() -> Self {
        IArray::new().into()
    }
    fn fields(&self) -> Option<impl Iterator<Item = (&str, &Self)>> {
        self.as_object()
            .map(|object| object.iter().map(|(key, v)| (key.as_str(), v)))
    }
    fn can_merge(&self, patch: &Self, depth: usize) -> bool {
        can_merge(self, patch, depth)
    }
    fn merge(&mut self, patch: Self) {
        merge(self, patch)
    }
    fn merge_at(&mut self, path: Vec<String>, patch: &Self, depth: usize) -> bool {
        match follow_path(path, self) {
            Some((PathValue::IValue(node), _)) => {
                if node.can_merge(patch, depth) {
                    node.merge(patch.clone());
                }
            }
            Some(_) => return false,
            None => {}
        }
        true
    }
    fn toggle(value: Self::Slot<'_>) -> RedisResult<bool> {
        bool_toggle_at(value)
    }
    fn num_operation(
        number: &str,
        op: NumOp,
    ) -> impl FnMut(Self::Slot<'_>) -> RedisResult<Number> + '_ {
        NumOperand::operation(number, op)
    }
    fn str_append_operation(json: &str) -> impl FnMut(Self::Slot<'_>) -> RedisResult<usize> + '_ {
        str_append_operation(json)
    }
    fn insert_values(
        &mut self,
        level: usize,
        values: &[Self],
        index: Option<i64>,
        depth: usize,
    ) -> RedisResult<usize> {
        match index {
            Some(i) => arr_insert_at(self.slot(), level, values, i, depth),
            None => arr_append_at(self.slot(), level, values.iter().cloned(), depth),
        }
    }
    fn pop_value(&mut self, index: i64) -> RedisResult<Option<Self>> {
        arr_pop_at(self.slot(), index)
    }
    fn trim_values(&mut self, start: i64, stop: i64) -> RedisResult<usize> {
        arr_trim_at(self.slot(), start, stop)
    }
    fn prepare_packed<T>(
        &self,
        matches: &mut [(PTracker, usize, ValueRef<'_, Self>)],
        apply: &mut impl FnMut(Self::Slot<'_>) -> RedisResult<T>,
        replies: &mut [Option<T>],
        replacements: &mut SmallVec<[(PTracker, Self); 4]>,
        promotions: &mut Vec<(usize, Self)>,
    ) -> RedisResult<()> {
        packed::prepare(self, matches, apply, replies, replacements, promotions)
    }
    fn promote(&mut self, path: &[PTrackerElement], value: Self) -> RedisResult<()> {
        packed::promote(self, path, value)
    }
    fn store(&mut self, path: &[PTrackerElement], value: Self) -> RedisResult<()> {
        packed::store(self, path, value)
    }
    /// Apply a nested assignment to a detached value, preserving legacy add vs replace.
    fn assign_below(
        &mut self,
        path: &[PTrackerElement],
        add: bool,
        value: IValue,
    ) -> RedisResult<()> {
        let mut path = PTracker {
            elements: path.to_vec(),
        }
        .to_string_path();
        let field = path.pop().expect("non-root assignment");
        let Some((PathValue::IValue(parent), _)) = follow_path(path, self) else {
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

    fn node_mut(&mut self, path: &[PTrackerElement]) -> RedisResult<&mut Self> {
        path.iter().try_fold(self, |node, step| {
            match step {
                PTrackerElement::Key(name) => node
                    .as_object_mut()
                    .and_then(|obj| obj.get_mut(name.as_str())),
                PTrackerElement::Index(i) => node.as_array_mut().and_then(|arr| arr.get_mut(*i)),
            }
            .ok_or_else(crate::manager::err_bad_object)
        })
    }
}

impl<'a> WriteHolder<IValue, IValue> for IValueKeyHolderWrite<'a> {
    fn notify_keyspace_event(&mut self, ctx: &Context, command: &str) -> RedisResult<()> {
        if ctx.notify_keyspace_event(NotifyEvent::MODULE, command, &self.key_name) != Status::Ok {
            Err(RedisError::Str("failed notify key space event"))
        } else {
            Ok(())
        }
    }

    fn delete(&mut self) -> RedisResult<()> {
        self.key.delete()?;
        Ok(())
    }

    fn get_value(&mut self) -> RedisResult<Option<&mut IValue>> {
        self.get_json_holder()?;

        match &mut self.val {
            Some(v) => Ok(Some(&mut v.data)),
            None => Ok(None),
        }
    }

    fn set_value(&mut self, path: Vec<String>, mut v: IValue) -> RedisResult<bool> {
        // Macro to generate repetitive match arms for array types
        macro_rules! handle_array_types {
            ($val:expr, $v:expr, $depth:expr, $($variant:ident),+ $(,)?) => {
                {
                    let patch_depth = $v.calculate_value_depth();
                    if $depth + patch_depth >= MAX_DEPTH {
                        return Err(err_recursion_limit_exceeded());
                    }
                    match $val {
                        PathValue::IValue(val) => Ok(*val = $v.take()),
                        $(
                            PathValue::$variant(iarray, index) => {
                                iarray
                                    .remove(index)
                                    .ok_or(RedisError::Str("index out of bounds for array set"))?;
                                iarray.insert(index, $v.take()).map_err(|e| RedisError::String(e.to_string()))
                            }
                        )+
                    }
                }
            };
        }

        if path.is_empty() {
            // update the root
            self.set_root(v)
        } else {
            let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
            Ok(update(path, root, |val, depth| {
                handle_array_types!(
                    val, v, depth, I8, U8, I16, U16, F16, BF16, I32, U32, F32, I64, U64, F64
                )
            })
            .is_ok())
        }
    }

    fn merge_value(&mut self, path: Vec<String>, mut v: IValue) -> RedisResult<bool> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        update(path, root, |current, depth| {
            let PathValue::IValue(current) = current else {
                return Err(crate::manager::err_bad_object());
            };
            if can_merge(current, &v, depth) {
                merge(current, v.take());
                Ok(true)
            } else {
                Ok(false)
            }
        })
        .or_else(|e| {
            // If update fails because follow_path returned None (path doesn't exist or can't be traversed),
            // return Ok(false) instead of propagating error. This allows JSON.MERGE to continue with
            // other paths when using $.. expressions, where some paths might not be valid for merging.
            // TODO: Properly handle this
            if e.to_string() == err_invalid_path().to_string() {
                Ok(false)
            } else {
                Err(e)
            }
        })
    }

    fn dict_add(&mut self, path: Vec<String>, key: &str, mut v: IValue) -> RedisResult<bool> {
        self.do_op(path, |val: PathValue<'_, '_>, depth| {
            let PathValue::IValue(val) = val else {
                return Err(crate::manager::err_bad_object());
            };
            let patch_depth = v.calculate_value_depth();
            if depth + 1 + patch_depth >= MAX_DEPTH {
                return Err(err_recursion_limit_exceeded());
            }
            val.as_object_mut().map_or(Ok(false), |o| {
                let res = !o.contains_key(key);
                if res {
                    o.insert(key.to_string(), v.take())
                        .map_err(|e| RedisError::String(e.to_string()))?;
                }
                Ok(res)
            })
        })
    }

    fn delete_path(&mut self, path: Vec<String>) -> RedisResult<bool> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        Ok(remove(path, root))
    }

    fn incr_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number> {
        self.do_num_op(path, num, NumOp::Incr)
    }

    fn mult_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number> {
        self.do_num_op(path, num, NumOp::Mult)
    }

    fn pow_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number> {
        self.do_num_op(path, num, NumOp::Pow)
    }

    fn bool_toggle(&mut self, path: Vec<String>) -> RedisResult<bool> {
        self.do_op(path, |v, _depth| bool_toggle_at(v))
    }

    fn str_append(&mut self, path: Vec<String>, val: String) -> RedisResult<usize> {
        let s = str_append_operand(&val)?;
        self.do_op(path, |v, _depth| str_append_at(v, &s))
    }

    fn arr_append(
        &mut self,
        path: Vec<String>,
        args: Vec<IValue>,
        operand_depth: usize,
    ) -> RedisResult<usize> {
        self.do_op(path, |v, depth| {
            arr_append_at(v, depth, args, operand_depth)
        })
    }

    fn arr_insert(&mut self, paths: Vec<String>, args: &[IValue], idx: i64) -> RedisResult<usize> {
        let operand_depth = args
            .iter()
            .map(SelectValue::calculate_value_depth)
            .max()
            .unwrap_or(0);
        self.arr_insert_with_depth(paths, args, idx, operand_depth)
    }

    fn arr_insert_with_depth(
        &mut self,
        paths: Vec<String>,
        args: &[IValue],
        idx: i64,
        operand_depth: usize,
    ) -> RedisResult<usize> {
        self.do_op(paths, |v, depth| {
            arr_insert_at(v, depth, args, idx, operand_depth)
        })
    }

    fn arr_pop<C>(&mut self, path: Vec<String>, index: i64, serialize_callback: C) -> RedisResult
    where
        C: FnOnce(Option<&IValue>) -> RedisResult,
    {
        let res = self.do_op(path, |v, _depth| arr_pop_at(v, index))?;
        serialize_callback(res.as_ref())
    }

    fn arr_trim(&mut self, path: Vec<String>, start: i64, stop: i64) -> RedisResult<usize> {
        self.do_op(path, |v, _depth| arr_trim_at(v, start, stop))
    }

    fn str_append_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        val: &str,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        let mut append = str_append_operation(val);
        for_each_match(root, steps, |v, _depth| {
            let PathValue::IValue(target) = &v else {
                return Ok(None);
            };
            if !target.is_string() {
                return Ok(None);
            }
            append(v).map(Some)
        })
        .map(Some)
    }

    fn arr_append_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        args: &[IValue],
        operand_depth: usize,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        for_each_match(root, steps, |v, depth| {
            let PathValue::IValue(target) = &v else {
                return Ok(None);
            };
            if !target.is_array() {
                return Ok(None);
            }
            arr_append_at(v, depth, args.iter().cloned(), operand_depth).map(Some)
        })
        .map(Some)
    }

    fn num_op_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        num: &str,
        op: NumOp,
    ) -> RedisResult<Option<Vec<Option<Number>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        let mut apply = NumOperand::operation(num, op);
        for_each_match(root, steps, |v, _| {
            if matches!(&v,PathValue::IValue(target) if !target.is_number()) {
                return Ok(None);
            }
            apply(v).map(Some)
        })
        .map(Some)
    }

    fn clear(&mut self, path: Vec<String>) -> RedisResult<usize> {
        self.do_op(path, |v, _depth| clear_at(v))
    }

    fn bool_toggle_steps(
        &mut self,
        steps: &[WriteStep<'_>],
    ) -> RedisResult<Option<Vec<Option<bool>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        bool_toggle_walk(root, steps).map(Some)
    }

    fn clear_steps(&mut self, steps: &[WriteStep<'_>]) -> RedisResult<Option<usize>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        clear_walk(root, steps)
    }

    fn arr_insert_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        args: &[IValue],
        index: i64,
        operand_depth: usize,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        arr_insert_walk(root, steps, args, index, operand_depth).map(Some)
    }

    fn arr_pop_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        index: i64,
    ) -> RedisResult<Option<Vec<Option<Option<IValue>>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        arr_pop_walk(root, steps, index).map(Some)
    }

    fn arr_trim_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        start: i64,
        stop: i64,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        arr_trim_walk(root, steps, start, stop).map(Some)
    }
}

pub struct IValueKeyHolderRead {
    key: RedisKey,
}

impl ReadHolder<IValue> for IValueKeyHolderRead {
    fn get_value(&self) -> RedisResult<Option<&IValue>> {
        let key_value = self.key.get_value::<RedisJSON<IValue>>(&REDIS_JSON_TYPE)?;
        key_value.map_or(Ok(None), |v| Ok(Some(&v.data)))
    }
}

pub(crate) fn can_merge(doc: &IValue, patch: &IValue, current_depth: usize) -> bool {
    if current_depth >= MAX_DEPTH {
        return false;
    }

    if !patch.is_object() {
        return current_depth + patch.calculate_value_depth() < MAX_DEPTH;
    }

    if !doc.is_object() {
        return current_depth + patch.calculate_value_depth() < MAX_DEPTH;
    }

    let map = doc.as_object().unwrap();
    patch.as_object().unwrap().into_iter().all(|(key, value)| {
        if value.is_null() {
            true
        } else {
            can_merge(
                map.get(key.as_str()).unwrap_or(&IValue::NULL),
                value,
                current_depth + 1,
            )
        }
    })
}

pub(crate) fn merge(doc: &mut IValue, mut patch: IValue) {
    if !patch.is_object() {
        *doc = patch;
        return;
    }

    if !doc.is_object() {
        *doc = IObject::new().into();
    }
    let map = doc.as_object_mut().unwrap();
    patch
        .as_object_mut()
        .unwrap()
        .into_iter()
        .for_each(|(key, value)| {
            if value.is_null() {
                map.remove(key.as_str());
            } else {
                merge(
                    // Since entry now will only fail on allocation error, and the alternative is to propagate the error,
                    // which means copying the value before the operation, I prefer to unwrap here(same behavior as before).
                    map.entry(key.as_str()).unwrap().or_insert(IValue::NULL),
                    value.take(),
                )
            }
        })
}

pub struct RedisIValueJsonKeyManager<'a> {
    pub phantom: PhantomData<&'a u64>,
}

impl<'a> Manager for RedisIValueJsonKeyManager<'a> {
    type WriteHolder = IValueKeyHolderWrite<'a>;
    type ReadHolder = IValueKeyHolderRead;
    type V = IValue;
    type O = IValue;

    fn open_key_read(&self, ctx: &Context, key: &RedisString) -> RedisResult<IValueKeyHolderRead> {
        let key = ctx.open_key(key);
        Ok(IValueKeyHolderRead { key })
    }

    fn open_key_read_with_flags(
        &self,
        ctx: &Context,
        key: &RedisString,
        flags: KeyFlags,
    ) -> RedisResult<Self::ReadHolder> {
        let key = ctx.open_key_with_flags(key, flags);
        Ok(IValueKeyHolderRead { key })
    }

    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    fn get_value_from_handle(&self, key: *mut RedisModuleKey) -> *const IValue {
        let value = unsafe { rawmod::RedisModule_ModuleTypeGetValue.unwrap()(key) }
            .cast::<RedisJSON<IValue>>();
        if value.is_null() {
            return null();
        }

        unsafe { &(*value).data }
    }

    fn open_key_write(
        &self,
        ctx: &Context,
        key: RedisString,
    ) -> RedisResult<IValueKeyHolderWrite<'a>> {
        let key_ptr = ctx.open_key_writable(&key);
        Ok(IValueKeyHolderWrite {
            key: key_ptr,
            key_name: key,
            val: None,
        })
    }
    /**
     * This function is used to apply changes to the slave and AOF.
     * It is called after the command is executed.
     */
    fn apply_changes(&self, ctx: &Context) {
        ctx.replicate_verbatim();
    }

    fn from_str(
        &self,
        val: &str,
        format: Format,
        limit_depth: bool,
        fpha_type: Option<FloatType>,
    ) -> RedisResult<Self::O> {
        match format {
            Format::JSON | Format::STRING => {
                let mut deserializer = serde_json::Deserializer::from_str(val);
                if !limit_depth {
                    deserializer.disable_recursion_limit();
                }
                let fpha_config = fpha_type.map(FPHAConfig::new_with_type);
                let result = IValueDeserSeed::new(fpha_config)
                    .deserialize_compact_objects(&mut deserializer)
                    .map_err(|e| RedisError::String(e.to_string()))?;
                deserializer
                    .end()
                    .map_err(|e| RedisError::String(e.to_string()))?;
                Ok(result)
            }
            Format::BSON => from_document({
                let mut cursor = Cursor::new(val.as_bytes());
                let document = Document::from_reader(&mut cursor)
                    .map_err(|e| RedisError::String(e.to_string()))?;
                if cursor.position() != val.len() as u64 {
                    return Err(err_bson_trailing_bytes());
                }
                document
            })
            .map_or_else(
                |e| Err(RedisError::String(e.to_string())),
                |docs: Document| {
                    docs.iter().next().map_or(Ok(IValue::NULL), |(_, b)| {
                        let v: serde_json::Value = b.clone().into();
                        let mut out = serde_json::Serializer::new(Vec::new());
                        v.serialize(&mut out)
                            .map_err(|e| RedisError::String(e.to_string()))?;
                        let s = String::from_utf8(out.into_inner())
                            .map_err(|e| RedisError::String(e.to_string()))?;
                        self.from_str(&s, Format::JSON, limit_depth, fpha_type)
                    })
                },
            ),
        }
    }

    fn clone_value(&self, value: &IValue) -> IValue {
        value.clone()
    }

    fn create_object(&self, fields: Vec<(String, IValue)>) -> RedisResult<IValue> {
        let mut object =
            IObject::with_capacity(fields.len()).map_err(|e| RedisError::String(e.to_string()))?;
        for (name, value) in fields {
            object
                .insert(name.as_str(), value)
                .map_err(|e| RedisError::String(e.to_string()))?;
        }
        Ok(object.into())
    }

    fn get_memory(v: &Self::V) -> RedisResult<usize> {
        // Preserve fractional string shares until rounding the final byte count.
        Ok((v.mem_allocated() + size_of::<IValue>() as f64).round() as usize)
    }

    fn is_json(&self, key: *mut RedisModuleKey) -> RedisResult<bool> {
        match verify_type(key, &REDIS_JSON_TYPE) {
            Ok(_) => Ok(true),
            Err(_) => Ok(false),
        }
    }
}

// a unit test for get_memory
#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_create::nest_in_objects;
    use json_path::json_path::UserPathTracker;
    use json_path::select_value::SelectValueType;

    static SINGLE_THREAD_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn manager() -> RedisIValueJsonKeyManager<'static> {
        RedisIValueJsonKeyManager {
            phantom: PhantomData,
        }
    }

    fn keys(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    /// The paths the one-walk writes are checked on: keys, unions, indexes, slices and
    /// wildcards, over objects, heterogeneous arrays and typed arrays.
    const ONE_WALK_PATHS: &[&str] = &[
        "$",
        "$.s",
        "$.n",
        "$.a",
        "$.a[0]",
        "$.a[-1]",
        "$.a[7]",
        "$.t[*]",
        "$.t[0,0,-1]",
        "$.t[1:3]",
        "$.t[::2]",
        "$.t[-2:]",
        "$.f[*]",
        "$.items[*].name",
        "$.items[*].extra",
        "$.items[*].qty",
        "$.items[*].*",
        "$.items[0,1,0].name",
        "$.items[1:].extra",
        "$.*",
        "$.*.*",
        "$['s','n','s']",
        "$.o['x','y','x']",
        "$.items[*].missing",
        "$.s[0]",
        "$.n.x",
        "$.t[*].x",
        "$[*]",
    ];

    const ONE_WALK_DOC: &str = r#"{
        "s": "str", "n": 7, "a": [[1, 2], "x", [true]], "t": [1, 2, 3, 120],
        "f": [1.5, 2.25, -3.0],
        "items": [
            {"name": "Item", "qty": 3, "extra": [1, 2, 3, 4, 5, 6, 7, 8]},
            {"name": "Other", "qty": 2.5, "extra": ["a"]},
            {"qty": 9223372036854775807, "extra": 4}
        ],
        "o": {"x": "1", "y": [2], "z": 3}
    }"#;

    /// Compile `path` until the compiled-path cache has lowered it, so the one-walk form
    /// is available.
    fn one_walk_steps(path: &str, f: impl FnOnce(&[WriteStep<'_>])) {
        for _ in 0..4 {
            let mut query = json_path::compile(path).unwrap();
            let steps = query.write_steps();
            if let Some(steps) = steps {
                f(&steps);
                return;
            }
            let _ = json_path::calc_once_paths(json_path::compile(path).unwrap(), &IValue::NULL);
        }
        panic!("{path}: no one-walk form");
    }

    /// Apply `op` to each match of `path` the two-phase way (collect concrete paths,
    /// then re-walk each from the root) and the one-walk way, on two copies of the
    /// document; the replies and the resulting documents must be equal.
    fn check_one_walk<T: PartialEq + std::fmt::Debug>(
        path: &str,
        accepts: impl Fn(SelectValueType) -> bool,
        op: impl Fn(PathValue<'_, '_>, usize) -> RedisResult<T>,
    ) {
        let mut two_phase: IValue = serde_json::from_str(ONE_WALK_DOC).unwrap();
        let mut one_walk = two_phase.clone();
        let paths: Vec<_> =
            json_path::calc_once_with_paths(json_path::compile(path).unwrap(), &two_phase)
                .into_iter()
                .map(|m| {
                    accepts(m.res.get_type()).then(|| m.path_tracker.unwrap().to_string_path())
                })
                .collect();
        let expected: RedisResult<Vec<Option<T>>> = paths
            .into_iter()
            .map(|p| p.map(|p| update(p, &mut two_phase, &op)).transpose())
            .collect();
        one_walk_steps(path, |steps| {
            let got = for_each_match(&mut one_walk, steps, |v, depth| {
                let take = match &v {
                    PathValue::IValue(v) => accepts(v.get_type()),
                    _ => accepts(SelectValueType::Long),
                };
                take.then(|| op(v, depth)).transpose()
            });
            assert_eq!(
                format!("{expected:?}"),
                format!("{got:?}"),
                "{path}: replies differ"
            );
        });
        assert_eq!(two_phase, one_walk, "{path}: documents differ");
    }

    #[test]
    fn one_walk_writes_match_the_two_phase_writes() {
        let _guard = SINGLE_THREAD_TEST_MUTEX.lock().unwrap();
        for path in ONE_WALK_PATHS {
            check_one_walk(
                path,
                |t| t == SelectValueType::String,
                |v, _| str_append_at(v, "-x"),
            );
            let args: Vec<IValue> = vec![IValue::from("tag"), IValue::from(9)];
            check_one_walk(
                path,
                |t| t == SelectValueType::Array,
                |v, depth| arr_append_at(v, depth, args.iter().cloned(), 0),
            );
            for (num, int, float) in [
                (
                    "1",
                    i128::checked_add as fn(i128, i128) -> Option<i128>,
                    (|a, b| a + b) as fn(f64, f64) -> f64,
                ),
                ("200", i128::checked_add, |a, b| a + b),
                ("0.5", i128::checked_add, |a, b| a + b),
                ("3", i128::checked_mul, |a, b| a * b),
                ("9223372036854775807", i128::checked_mul, |a, b| a * b),
            ] {
                let operand = NumOperand::parse(num).unwrap();
                check_one_walk(
                    path,
                    |t| matches!(t, SelectValueType::Long | SelectValueType::Double),
                    |v, _| num_op_at(v, &operand, int, float).and_then(NumOpResult::into_number),
                );
            }
        }
    }

    const R4C_DOC: &str = r#"{
        "s": "str", "n": 7, "z": 0, "zf": 0.0, "e": [], "eo": {},
        "a": [[1, 2], "x", [true], [], [0]],
        "t": [1, 0, 3, 120], "tz": [0, 0], "f": [1.5, 0.0, -3.0],
        "b": [true, false, true],
        "items": [
            {"name": "Item", "qty": 3, "active": true, "tags": ["a", "b", "c"], "extra": [1, 2, 3, 4, 5, 6, 7, 8]},
            {"name": "Other", "qty": 0, "active": false, "tags": [], "extra": ["a"]},
            {"qty": 9223372036854775807, "active": "no", "tags": [1], "extra": 4}
        ],
        "o": {"x": "1", "y": [2], "z": 3, "a,b": [1, 2], "w": true, "1": [5, 6]},
        "c": {"a": {"b": [1]}, "a,b": {"b": [2, 3]}}
    }"#;

    const R4C_PATHS: &[&str] = &[
        "$.items[*].active",
        "$.items[*].tags",
        "$.items[*].qty",
        "$.items[*]",
        "$.items[0,1,0].tags",
        "$.items[2,0].active",
        "$.b[*]",
        "$.b[0,0]",
        "$.t[*]",
        "$.t[1]",
        "$.t[0]",
        "$.tz[*]",
        "$.f[*]",
        "$.a[*]",
        "$.a[1:]",
        "$.o.*",
        "$.o['y','a,b','y']",
        "$.c.*.b",
        "$.c['a,b'].b",
        "$.*",
        "$.e",
        "$.z",
        "$.zf",
        "$.n",
    ];

    /// One-walk TOGGLE / CLEAR / ARRINSERT / ARRPOP / ARRTRIM against the two-phase
    /// commands as `commands.rs` runs them: concrete paths collected and filtered first,
    /// ARRINSERT validated on every array first, ARR* applied in
    /// `sort_paths_for_mutation` order with replies in match order, TOGGLE and CLEAR in
    /// match order. Replies (incl. errors) and documents must be equal.
    #[test]
    fn r4c_one_walk_writes_match_the_two_phase_commands() {
        let _guard = SINGLE_THREAD_TEST_MUTEX.lock().unwrap();
        let paths: Vec<&str> = ONE_WALK_PATHS.iter().chain(R4C_PATHS).copied().collect();
        let doc: IValue = serde_json::from_str(R4C_DOC).unwrap();
        // The document holds typed arrays: the typed-element cases are exercised.
        assert!(doc["t"].as_array().unwrap().as_slice().type_tag() != ArrayTag::Heterogeneous);

        /// Matches of `path` in `doc` as (value, concrete path).
        fn matches(doc: &IValue, path: &str) -> Vec<(IValue, Vec<String>)> {
            json_path::calc_once_with_paths(json_path::compile(path).unwrap(), doc)
                .into_iter()
                .map(|m| {
                    (
                        m.res.inner_cloned(),
                        m.path_tracker.unwrap().to_string_path(),
                    )
                })
                .collect()
        }

        /// The two-phase ARR* loop: `op` on the accepted paths in mutation order, the
        /// replies back in match order.
        fn sorted_apply<T: Clone>(
            doc: &mut IValue,
            found: Vec<(IValue, Vec<String>)>,
            mut op: impl FnMut(&mut IValue, Vec<String>) -> RedisResult<T>,
        ) -> RedisResult<Vec<Option<T>>> {
            let mut res = vec![None; found.len()];
            let mut indexed: Vec<(usize, Vec<String>)> = found
                .into_iter()
                .enumerate()
                .filter(|(_, (v, _))| v.is_array())
                .map(|(i, (_, p))| (i, p))
                .collect();
            crate::commands::sort_paths_for_mutation(&mut indexed);
            for (i, p) in indexed {
                res[i] = Some(op(doc, p)?);
            }
            Ok(res)
        }

        let mut checked = 0;
        for path in &paths {
            let base: IValue = serde_json::from_str(R4C_DOC).unwrap();
            let same = |what: &str, a: &dyn std::fmt::Debug, b: &dyn std::fmt::Debug| {
                assert_eq!(format!("{a:?}"), format!("{b:?}"), "{path}: {what} differ");
            };
            one_walk_steps(path, |steps| {
                // TOGGLE
                let (mut two, mut one) = (base.clone(), base.clone());
                let found = matches(&two, path);
                let expected: RedisResult<Vec<Option<bool>>> = found
                    .into_iter()
                    .map(|(v, p)| {
                        (v.get_type() == SelectValueType::Bool)
                            .then(|| update(p, &mut two, |v, _| bool_toggle_at(v)))
                            .transpose()
                    })
                    .collect();
                same(
                    "TOGGLE replies",
                    &expected,
                    &bool_toggle_walk(&mut one, steps),
                );
                same("TOGGLE documents", &two, &one);

                // CLEAR (one walk only without a union; the command falls back otherwise)
                if !crate::commands::has_union(steps) {
                    let (mut two, mut one) = (base.clone(), base.clone());
                    let found: Vec<_> = matches(&two, path)
                        .into_iter()
                        .filter(|(v, _)| crate::commands::clear_takes(v))
                        .collect();
                    let expected = found.into_iter().try_fold(0, |acc, (_, p)| {
                        update(p, &mut two, |v, _| clear_at(v)).map(|n| acc + n)
                    });
                    match clear_walk(&mut one, steps) {
                        // Left to the two-phase command: only for a path that fails
                        // on a typed-array element, and before changing anything.
                        Ok(None) => {
                            assert!(
                                expected.is_err(),
                                "{path}: CLEAR fell back without an error"
                            );
                            same("CLEAR fallback document", &base, &one);
                        }
                        got => {
                            same("CLEAR replies", &expected, &got.map(Option::unwrap));
                            same("CLEAR documents", &two, &one);
                        }
                    }
                }

                // ARRINSERT
                let args = vec![IValue::from("v"), IValue::from(7)];
                for index in [0, 1, -1, 2, 5, -10] {
                    for operand_depth in [0, MAX_DEPTH - 3] {
                        let (mut two, mut one) = (base.clone(), base.clone());
                        let found = matches(&two, path);
                        let valid: RedisResult<()> = found.iter().try_for_each(|(v, p)| {
                            if v.is_array() {
                                crate::array_index::insertion_index(index, v.len().unwrap())?;
                                crate::auto_create::validate_array_depth(p.len(), operand_depth)?;
                            }
                            Ok(())
                        });
                        let expected = valid.and_then(|()| {
                            sorted_apply(&mut two, found, |doc, p| {
                                update(p, doc, |v, depth| {
                                    arr_insert_at(v, depth, &args, index, operand_depth)
                                })
                            })
                        });
                        let got = arr_insert_walk(&mut one, steps, &args, index, operand_depth);
                        same("ARRINSERT replies", &expected, &got);
                        same("ARRINSERT documents", &two, &one);
                    }
                }

                // ARRPOP
                for index in [-1, 0, 1, 100, -100] {
                    let (mut two, mut one) = (base.clone(), base.clone());
                    let found = matches(&two, path);
                    let expected = sorted_apply(&mut two, found, |doc, p| {
                        update(p, doc, |v, _| arr_pop_at(v, index))
                    });
                    let got = arr_pop_walk(&mut one, steps, index);
                    same("ARRPOP replies", &expected, &got);
                    same("ARRPOP documents", &two, &one);
                }

                // ARRTRIM
                for (start, stop) in [(0, 1), (1, -1), (5, 10), (-2, -1), (2, 1), (0, 0)] {
                    let (mut two, mut one) = (base.clone(), base.clone());
                    let found = matches(&two, path);
                    let expected = sorted_apply(&mut two, found, |doc, p| {
                        update(p, doc, |v, _| arr_trim_at(v, start, stop))
                    });
                    let got = arr_trim_walk(&mut one, steps, start, stop);
                    same("ARRTRIM replies", &expected, &got);
                    same("ARRTRIM documents", &two, &one);
                }
                checked += 1;
            });
        }
        assert_eq!(checked, paths.len());
    }

    #[test]
    fn nest_in_objects_returns_the_value_when_there_are_no_keys() {
        let value: IValue = serde_json::from_str("5").unwrap();
        let nested = nest_in_objects(&manager(), &[], value.clone()).unwrap();
        assert_eq!(nested, value);
    }

    #[test]
    fn nest_in_objects_builds_the_chain_outermost_key_first() {
        let value: IValue = serde_json::from_str("5").unwrap();
        let nested = nest_in_objects(&manager(), &keys(&["b", "c"]), value).unwrap();
        let expected: IValue = serde_json::from_str(r#"{"b":{"c":5}}"#).unwrap();
        assert_eq!(nested, expected);
    }

    #[test]
    fn nest_in_objects_preserves_a_container_value() {
        let value: IValue = serde_json::from_str(r#"{"x":[1,2]}"#).unwrap();
        let nested = nest_in_objects(&manager(), &keys(&["a"]), value).unwrap();
        let expected: IValue = serde_json::from_str(r#"{"a":{"x":[1,2]}}"#).unwrap();
        assert_eq!(nested, expected);
    }

    #[test]
    fn nest_in_objects_adds_one_depth_per_key() {
        // This is what makes `dict_add`'s pre-mutation depth check exact for a
        // whole created chain: patch_depth grows by one per level.
        let value: IValue = serde_json::from_str(r#"{"x":1}"#).unwrap();
        assert_eq!(value.calculate_value_depth(), 1);
        for n in 0..4 {
            let nested = nest_in_objects(&manager(), &keys(&["k"; 4][..n]), value.clone()).unwrap();
            assert_eq!(nested.calculate_value_depth(), 1 + n, "{n} keys");
        }
    }

    #[test]
    fn nest_in_objects_keeps_keys_that_need_escaping() {
        let value: IValue = serde_json::from_str("1").unwrap();
        let nested = nest_in_objects(&manager(), &keys(&["a b", "c\"d"]), value).unwrap();
        let expected: IValue = serde_json::from_str(r#"{"a b":{"c\"d":1}}"#).unwrap();
        assert_eq!(nested, expected);
    }

    #[test]
    fn test_shared_string_memory_across_keys() {
        let _guard = SINGLE_THREAD_TEST_MUTEX.lock().unwrap();
        let first = IValue::from("abcdefghijklmnopqrstuvwxyz123456789");
        let allocation = first.mem_allocated();
        let copies: Vec<_> = (0..9).map(|_| first.clone()).collect();
        let expected = (allocation / 10.0 + size_of::<IValue>() as f64).round() as usize;
        for value in std::iter::once(&first).chain(copies.iter()) {
            assert_eq!(
                RedisIValueJsonKeyManager::get_memory(value).unwrap(),
                expected
            );
        }
        drop(copies);
        assert_eq!(
            RedisIValueJsonKeyManager::get_memory(&first).unwrap(),
            (allocation + size_of::<IValue>() as f64).round() as usize
        );
    }

    #[test]
    fn test_compact_objects_preserve_depth_policy() {
        let _guard = SINGLE_THREAD_TEST_MUTEX.lock().unwrap();
        let manager = RedisIValueJsonKeyManager {
            phantom: PhantomData,
        };
        let json = format!(
            "{{\"a\":1,\"b\":2,\"c\":3,\"d\":4,\"nested\":{}0{}}}",
            "[".repeat(130),
            "]".repeat(130),
        );
        assert!(manager.from_str(&json, Format::JSON, true, None).is_err());
        let value = manager.from_str(&json, Format::JSON, false, None).unwrap();
        // Compact allocation must also work when the caller disables the depth limit.
        assert_eq!(value.as_object().unwrap().capacity(), 5);
        assert_eq!(serde_json::to_string(&value).unwrap(), json);
        assert!(manager
            .from_str(&(json + " {}"), Format::JSON, false, None)
            .is_err());
    }

    #[test]
    fn test_get_memory() {
        let _guard = SINGLE_THREAD_TEST_MUTEX.lock();

        let json = r#"{
                            "a": 100.12,
                            "b": "foo",
                            "c": true,
                            "d": 126,
                            "e": -112,
                            "f": 7388608,
                            "g": -6388608,
                            "h": 9388608,
                            "i": -9485608,
                            "j": [],
                            "k": {},
                            "l": [1, "asas", {"a": 1}],
                            "m": {"t": "f"}
                        }"#;
        let value = serde_json::from_str(json).unwrap();
        let res = RedisIValueJsonKeyManager::get_memory(&value).unwrap();
        assert_eq!(res, 480);
    }

    /// Tests the deserialiser of IValue for a string with unicode
    /// characters, to ensure that the deserialiser can handle
    /// unicode characters well.
    #[test]
    fn test_unicode_characters() {
        let _guard = SINGLE_THREAD_TEST_MUTEX.lock();

        let json = r#""\u00a0\u00a0\u00a0\u00a0\u00a0\u00a0\u00a0""#;
        let value: IValue = serde_json::from_str(json).expect("IValue parses fine.");
        assert_eq!(
            value.as_string().unwrap(),
            "\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}"
        );

        let json = r#"{"\u00a0\u00a0\u00a0\u00a0\u00a0\u00a0\u00a0":"\u00a0\u00a0\u00a0\u00a0\u00a0\u00a0\u00a0"}"#;
        let value: IValue = serde_json::from_str(json).expect("IValue parses fine.");
        assert_eq!(
            value
                .as_object()
                .unwrap()
                .get("\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}")
                .unwrap()
                .as_string()
                .unwrap(),
            "\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}"
        );
    }
}
