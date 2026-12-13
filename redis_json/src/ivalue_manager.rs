/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use crate::manager::{
    err_invalid_path, err_json, err_recursion_limit_exceeded, Manager, ReadHolder, WriteHolder,
};
use crate::number::number_op_result;
use crate::redisjson::normalize_arr_start_index;
use crate::Format;
use crate::REDIS_JSON_TYPE;
use bson::{from_document, Document};
use ijson::array::{ArrayTag, IArray, TryExtend};
use ijson::{
    DestructuredMut, FPHAConfig, FloatType, INumber, IObject, IString, IValue, IValueDeserSeed,
};
use json_path::select_value::{SelectValue, MAX_DEPTH};
use redis_module::key::{verify_type, KeyFlags, RedisKey, RedisKeyWritable};
use redis_module::raw::{self as rawmod, RedisModuleKey, Status};
use redis_module::RedisError;
use redis_module::{Context, NotifyEvent, RedisResult, RedisString};
use serde::Serialize;
use serde_json::Number;
use std::io::Cursor;
use std::marker::PhantomData;
use std::mem::size_of;
use std::ptr::null;

use crate::redisjson::RedisJSON;

use crate::array_index::ArrayIndex;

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
    fn get_from_array(array: &'b mut IArray, index: usize) -> Option<Self> {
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

fn follow_path(path: Vec<String>, root: &mut IValue) -> Option<(PathValue<'_, '_>, usize)> {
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

fn remove_member_path(mut root: &mut IValue, path: &[String]) -> Option<IValue> {
    // A missing field or non-object parent is already a no-op; no existence check is needed.
    let (field, parents) = path.split_last()?;
    for name in parents {
        root = root.as_object_mut()?.get_mut(name.as_str())?;
    }
    root.as_object_mut()?.remove(field.as_str())
}

enum NumOpResult {
    INumber(INumber),
    U64(u64),
    I64(i64),
    F64(f64),
}

impl<'a> IValueKeyHolderWrite<'a> {
    fn do_op<F, T>(&mut self, paths: Vec<String>, op_fun: F) -> RedisResult<T>
    where
        F: FnOnce(PathValue<'_, '_>, usize) -> RedisResult<T>,
    {
        let root = self.get_value()?.ok_or(RedisError::nonexistent_key())?;
        update(paths, root, op_fun)
    }

    fn do_num_op<F1, F2>(
        &mut self,
        path: Vec<String>,
        num: &str,
        op_int: F1,
        op_float: F2,
    ) -> RedisResult<Number>
    where
        F1: FnOnce(i128, i128) -> Option<i128>,
        F2: FnOnce(f64, f64) -> f64,
    {
        let in_value = &serde_json::from_str(num)?;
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

        if let serde_json::Value::Number(in_value) = in_value {
            let in_value_f64 = in_value
                .as_f64()
                .ok_or(crate::manager::err_not_a_number())?;
            let n = self.do_op(path, |v, _depth| {
                // SAFETY: index is in bounds and type is checked at creation of PathValue
                generate_array_match_arms!(
                    v,
                    in_value_f64,
                    integer: [
                        I8 => i8, U8 => u8, I16 => i16, U16 => u16,
                        I32 => i32, U32 => u32, I64 => i64, U64 => u64,
                    ],
                    half_float: [F16 => f16, BF16 => bf16],
                    float: [F32 => f32, F64 => f64]
                )
            })?;
            match n {
                NumOpResult::INumber(n) => if n.has_decimal_point() {
                    n.to_f64().and_then(serde_json::Number::from_f64)
                } else {
                    n.to_i64().map(Into::into)
                }
                .ok_or(crate::manager::err_not_a_number()),
                NumOpResult::U64(n) => Ok(n.into()),
                NumOpResult::I64(n) => Ok(n.into()),
                NumOpResult::F64(n) => {
                    Ok(serde_json::Number::from_f64(n).ok_or(crate::manager::err_not_a_number())?)
                }
            }
        } else {
            Err(RedisError::Str("bad input number"))
        }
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

    fn delete_member_path(&mut self, path: &[String]) -> RedisResult<bool> {
        Ok(self
            .get_value()?
            .and_then(|root| remove_member_path(root, path))
            .is_some())
    }

    fn incr_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number> {
        self.do_num_op(path, num, i128::checked_add, |f1, f2| f1 + f2)
    }

    fn mult_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number> {
        self.do_num_op(path, num, i128::checked_mul, |f1, f2| f1 * f2)
    }

    fn pow_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number> {
        self.do_num_op(
            path,
            num,
            |i1, i2| i1.checked_pow(u32::try_from(i2).ok()?),
            f64::powf,
        )
    }

    fn bool_toggle(&mut self, path: Vec<String>) -> RedisResult<bool> {
        self.do_op(path, |v, _depth| {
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
        })
    }

    fn str_append(&mut self, path: Vec<String>, val: String) -> RedisResult<usize> {
        match serde_json::from_str(&val)? {
            serde_json::Value::String(s) => self.do_op(path, |v, _depth| {
                let PathValue::IValue(v) = v else {
                    return Err(crate::manager::err_bad_object());
                };
                v.as_string_mut()
                    .map(|v_str| {
                        let new_str = [v_str.as_str(), s.as_str()].concat();
                        *v_str = IString::intern(&new_str);
                        Ok(new_str.len())
                    })
                    .unwrap_or_else(|| Err(err_json("string")))
            }),
            _ => Err(err_json("string")),
        }
    }

    fn arr_append(
        &mut self,
        path: Vec<String>,
        args: Vec<IValue>,
        operand_depth: usize,
    ) -> RedisResult<usize> {
        self.do_op(path, |v, depth| {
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
        })
    }

    fn arr_pop<C>(&mut self, path: Vec<String>, index: i64, serialize_callback: C) -> RedisResult
    where
        C: FnOnce(Option<&IValue>) -> RedisResult,
    {
        let res = self.do_op(path, |v, _depth| {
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
        })?;
        serialize_callback(res.as_ref())
    }

    fn arr_trim(&mut self, path: Vec<String>, start: i64, stop: i64) -> RedisResult<usize> {
        self.do_op(path, |v, _depth| {
            let PathValue::IValue(v) = v else {
                return Err(crate::manager::err_bad_object());
            };
            v.as_array_mut()
                .map(|array| {
                    let len = array.len() as i64;
                    let stop = stop.normalize(len);
                    let start = if start < 0 || start < len {
                        start.normalize(len)
                    } else {
                        stop + 1 //  start >=0 && start >= len
                    };
                    let range = if start > stop || len == 0 {
                        0..0 // Return an empty array
                    } else {
                        start..(stop + 1)
                    };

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
        })
    }

    fn clear(&mut self, path: Vec<String>) -> RedisResult<usize> {
        self.do_op(path, |v, _depth| {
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
                DestructuredMut::Number(n) => {
                    *n = INumber::from(0);
                    Ok(1)
                }
                _ => Ok(0),
            }
        })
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

fn can_merge(doc: &IValue, patch: &IValue, current_depth: usize) -> bool {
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

fn merge(doc: &mut IValue, mut patch: IValue) {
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
            Format::BSON => from_document(
                Document::from_reader(&mut Cursor::new(val.as_bytes()))
                    .map_err(|e| RedisError::String(e.to_string()))?,
            )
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

    fn clone_without_members(&self, value: &IValue, paths: &[&[String]]) -> RedisResult<IValue> {
        let mut visible = value.clone();
        for path in paths {
            remove_member_path(&mut visible, path);
        }
        Ok(visible)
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

    static SINGLE_THREAD_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn manager() -> RedisIValueJsonKeyManager<'static> {
        RedisIValueJsonKeyManager {
            phantom: PhantomData,
        }
    }

    fn keys(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn remove_member_path_follows_only_object_keys() {
        let mut doc: IValue =
            serde_json::from_str(r#"{"obj":{"0":{"a.b":1}},"arr":[{"a.b":2}]}"#).unwrap();
        let path = keys(&["obj", "0", "a.b"]);
        assert_eq!(remove_member_path(&mut doc, &path), Some(1.into()));
        assert_eq!(remove_member_path(&mut doc, &path), None);
        assert_eq!(
            remove_member_path(&mut doc, &keys(&["arr", "0", "a.b"])),
            None
        );
        assert_eq!(remove_member_path(&mut doc, &keys(&["arr", "0"])), None);
        assert_eq!(
            serde_json::to_string(&doc).unwrap(),
            r#"{"obj":{"0":{}},"arr":[{"a.b":2}]}"#
        );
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
