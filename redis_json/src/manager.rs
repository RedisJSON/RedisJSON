/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

pub use crate::schema::{HasSchemaRegistry, SchemaRegistry};
pub use ijson::FloatType;
use json_path::json_path::{PTracker, PTrackerElement, WriteStep};
use json_path::select_value::{SelectValue, ValueRef};
use json_path::{compile, json_path::Query};
use redis_module::key::KeyFlags;
use serde_json::Number;
use smallvec::SmallVec;
use std::borrow::Borrow;

use redis_module::raw::RedisModuleKey;
use redis_module::RedisError;
use redis_module::{Context, RedisResult, RedisString};

use crate::Format;

pub type SchemaRegistryGuard<V> = redis_module::RedisGILGuard<SchemaRegistry<V>>;

pub struct SetUpdateInfo<P = Vec<String>> {
    pub path: P,
}

pub struct AddUpdateInfo<P = Vec<String>> {
    pub path: P,
    pub key: String,
}

pub enum UpdateInfo<P = Vec<String>> {
    SUI(SetUpdateInfo<P>),
    AUI(AddUpdateInfo<P>),
}

/// The arithmetic of JSON.NUMINCRBY, JSON.NUMMULTBY and JSON.NUMPOWBY.
#[derive(Debug, Clone, Copy)]
pub enum NumOp {
    Incr,
    Mult,
    Pow,
}

/// Storage operations needed to project and apply edits without serializing the document.
pub trait WriteValue: HasSchemaRegistry + From<i32> + From<f64> {
    /// A mutable scalar, which may be a slot in a packed numeric array.
    type Slot<'a>;
    fn slot(&mut self) -> Self::Slot<'_>;
    fn empty_object() -> Self;
    fn empty_array() -> Self;
    /// Borrow patch fields without allocating a boxed iterator.
    fn fields(&self) -> Option<impl Iterator<Item = (&str, &Self)>>;
    fn node_mut(&mut self, path: &[PTrackerElement]) -> RedisResult<&mut Self>;
    fn assign_below(&mut self, path: &[PTrackerElement], add: bool, value: Self)
        -> RedisResult<()>;
    fn can_merge(&self, patch: &Self, depth: usize) -> bool;
    fn merge(&mut self, patch: Self);
    /// Return false when a packed target stops the writer.
    fn merge_at(&mut self, path: Vec<String>, patch: &Self, depth: usize) -> bool;

    fn toggle(value: Self::Slot<'_>) -> RedisResult<bool>;
    fn num_operation(
        number: &str,
        op: NumOp,
    ) -> impl FnMut(Self::Slot<'_>) -> RedisResult<Number> + '_;
    fn str_append_operation(json: &str) -> impl FnMut(Self::Slot<'_>) -> RedisResult<usize> + '_;
    fn insert_values(
        &mut self,
        level: usize,
        values: &[Self],
        index: Option<i64>,
        depth: usize,
    ) -> RedisResult<usize>;
    fn pop_value(&mut self, index: i64) -> RedisResult<Option<Self>>;
    fn trim_values(&mut self, start: i64, stop: i64) -> RedisResult<usize>;

    fn prepare_packed<T>(
        &self,
        matches: &mut [(PTracker, usize, ValueRef<'_, Self>)],
        apply: &mut impl FnMut(Self::Slot<'_>) -> RedisResult<T>,
        replies: &mut [Option<T>],
        replacements: &mut SmallVec<[(PTracker, Self); 4]>,
        promotions: &mut Vec<(usize, Self)>,
    ) -> RedisResult<()>;
    fn promote(&mut self, path: &[PTrackerElement], value: Self) -> RedisResult<()>;
    fn store(&mut self, path: &[PTrackerElement], value: Self) -> RedisResult<()>;
}

pub trait ReadHolder<V: SelectValue> {
    fn get_value(&self) -> RedisResult<Option<&V>>;
}

pub trait WriteHolder<O: Clone, V: SelectValue> {
    fn delete(&mut self) -> RedisResult<()>;
    fn get_value(&mut self) -> RedisResult<Option<&mut V>>;
    fn set_value(&mut self, path: Vec<String>, v: O) -> RedisResult<bool>;
    fn merge_value(&mut self, path: Vec<String>, v: O) -> RedisResult<bool>;
    fn dict_add(&mut self, path: Vec<String>, key: &str, v: O) -> RedisResult<bool>;
    fn delete_path(&mut self, path: Vec<String>) -> RedisResult<bool>;
    fn incr_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number>;
    fn mult_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number>;
    fn pow_by(&mut self, path: Vec<String>, num: &str) -> RedisResult<Number>;
    fn bool_toggle(&mut self, path: Vec<String>) -> RedisResult<bool>;
    fn str_append(&mut self, path: Vec<String>, val: String) -> RedisResult<usize>;
    /// Append using the maximum depth already calculated for `args`.
    fn arr_append(
        &mut self,
        path: Vec<String>,
        args: Vec<O>,
        operand_depth: usize,
    ) -> RedisResult<usize>;
    fn arr_insert(&mut self, path: Vec<String>, args: &[O], index: i64) -> RedisResult<usize>;
    /// Insert using the maximum depth already calculated for `args`.
    /// Each backend must implement this method explicitly to reuse the supplied depth.
    fn arr_insert_with_depth(
        &mut self,
        path: Vec<String>,
        args: &[O],
        index: i64,
        operand_depth: usize,
    ) -> RedisResult<usize>;

    fn arr_pop<C: FnOnce(Option<&V>) -> RedisResult>(
        &mut self,
        path: Vec<String>,
        index: i64,
        serialize_callback: C,
    ) -> RedisResult;
    fn arr_trim(&mut self, path: Vec<String>, start: i64, stop: i64) -> RedisResult<usize>;
    fn clear(&mut self, path: Vec<String>) -> RedisResult<usize>;

    // Multi-target forms. Each applies its operation to every node `steps` selects, in
    // match order, during one walk of the document, and replies per match: `None` for a
    // match of a type the operation does not take. The operand is decoded at the first
    // match that takes it. The first error stops the walk and is returned; earlier
    // matches keep their change, as with the per-path methods called in a loop.
    //
    // A holder that does not implement one-walk writes keeps the default, `Ok(None)`:
    // the command then runs its two-phase path (collect the matching paths, then call
    // the per-path method on each), exactly as it does with auto-create enabled.

    /// [`WriteHolder::str_append`] on every match.
    fn str_append_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
        _val: &str,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        Ok(None)
    }
    /// [`WriteHolder::arr_append`] on every match; `operand_depth` is checked once, at the
    /// first array matched, since every match of `steps` has the same depth.
    fn arr_append_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
        _args: &[O],
        _operand_depth: usize,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        Ok(None)
    }
    /// [`WriteHolder::incr_by`] (or `mult_by`, `pow_by`) on every number matched.
    fn num_op_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
        _num: &str,
        _op: NumOp,
    ) -> RedisResult<Option<Vec<Option<Number>>>> {
        Ok(None)
    }

    /// [`WriteHolder::bool_toggle`] on every boolean matched: the new value.
    fn bool_toggle_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
    ) -> RedisResult<Option<Vec<Option<bool>>>> {
        Ok(None)
    }
    /// [`WriteHolder::clear`] on every match that [`crate::commands::clear_takes`] (as
    /// the match is when the walk reaches it): the number of matches cleared. A
    /// typed-array element it takes is an error that stops the walk, as `clear` is. The
    /// caller must not pass steps that can select one position twice (a union): the
    /// two-phase command filters every match before it clears any.
    fn clear_steps(&mut self, _steps: &[WriteStep<'_>]) -> RedisResult<Option<usize>> {
        Ok(None)
    }
    /// [`WriteHolder::arr_insert_with_depth`] on every array matched. Every array is
    /// checked (index, then depth, in match order) before any is changed, as the
    /// two-phase command validates all its paths first.
    fn arr_insert_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
        _args: &[O],
        _index: i64,
        _operand_depth: usize,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        Ok(None)
    }
    /// [`WriteHolder::arr_pop`] on every array matched: `Some(popped)` per array
    /// (`Some(None)` for an empty one), `None` for a match that is not an array.
    fn arr_pop_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
        _index: i64,
    ) -> RedisResult<Option<Vec<Option<Option<O>>>>> {
        Ok(None)
    }
    /// [`WriteHolder::arr_trim`] on every array matched: the new length.
    fn arr_trim_steps(
        &mut self,
        _steps: &[WriteStep<'_>],
        _start: i64,
        _stop: i64,
    ) -> RedisResult<Option<Vec<Option<usize>>>> {
        Ok(None)
    }

    fn notify_keyspace_event(&mut self, ctx: &Context, command: &str) -> RedisResult<()>;
}

pub trait Manager {
    /* V - SelectValue that the json path library can work on
     * O - SelectValue Holder
     * Naive implementation is that V and O are from the same type but its not
     * always possible so they are separated
     */
    type V: SelectValue;
    /// An owned JSON value that can be assembled before attachment to a key.
    /// The borrowed view may have a different type and need not support mutable children.
    type O: Clone + Borrow<Self::V>;
    type WriteHolder: WriteHolder<Self::O, Self::V>;
    type ReadHolder: ReadHolder<Self::V>;
    fn open_key_read(&self, ctx: &Context, key: &RedisString) -> RedisResult<Self::ReadHolder>;
    fn open_key_read_with_flags(
        &self,
        ctx: &Context,
        key: &RedisString,
        flags: KeyFlags,
    ) -> RedisResult<Self::ReadHolder>;
    fn get_value_from_handle(&self, key: *mut RedisModuleKey) -> *const Self::V;
    fn open_key_write(&self, ctx: &Context, key: RedisString) -> RedisResult<Self::WriteHolder>;
    fn apply_changes(&self, ctx: &Context);
    #[allow(clippy::wrong_self_convention)]
    fn from_str(
        &self,
        val: &str,
        format: Format,
        limit_depth: bool,
        fpha_type: Option<FloatType>,
    ) -> RedisResult<Self::O>;

    /// Copy a JSON value into detached storage, preserving its value representation.
    fn clone_value(&self, value: &Self::V) -> Self::O;

    /// Construct an object from unique fields, in the supplied order, taking ownership
    /// of their values. On failure, release any values already consumed.
    /// Implementations must not mutate stored documents or emit replication effects.
    fn create_object(&self, fields: Vec<(String, Self::O)>) -> RedisResult<Self::O>;

    fn get_memory(v: &Self::V) -> RedisResult<usize>;
    fn is_json(&self, key: *mut RedisModuleKey) -> RedisResult<bool>;
}

pub fn err_json(expected_value: &'static str) -> RedisError {
    RedisError::String(format!(
        "WRONGTYPE wrong type of path value - expected {expected_value}"
    ))
}

pub fn err_syntax() -> RedisError {
    RedisError::Str("ERR syntax error")
}

pub fn err_invalid_path() -> RedisError {
    RedisError::Str("ERR Path does not exist")
}

pub fn err_projection_readonly() -> RedisError {
    RedisError::Str(
        "ERR computed/projection expressions are only supported by JSON.GET/JSON.MGET/JSON.RESP",
    )
}

/// Compile `path` for a command that addresses existing nodes, rejecting a
/// computed/projection expression (only JSON.GET/JSON.MGET/JSON.RESP evaluate those).
pub fn compile_readonly(path: &str) -> RedisResult<Query<'_>> {
    let query = compile(path)?;
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    Ok(query)
}

pub fn err_invalid_path_or(or: &str) -> RedisError {
    RedisError::String(format!("ERR Path does not exist or {or}"))
}

pub(crate) const ERR_RECURSION_LIMIT_EXCEEDED: &str = "ERR recursion limit exceeded";

pub fn err_recursion_limit_exceeded() -> RedisError {
    RedisError::Str(ERR_RECURSION_LIMIT_EXCEEDED)
}

pub fn err_numeric_overflow() -> RedisError {
    RedisError::Str("ERR numeric overflow")
}

pub fn err_not_a_number() -> RedisError {
    RedisError::Str("ERR result is not a number")
}

pub fn err_bad_object() -> RedisError {
    RedisError::Str("ERR bad object type")
}

pub fn err_bson_trailing_bytes() -> RedisError {
    RedisError::Str("ERR malformed BSON: unexpected bytes after the document")
}

pub fn err_copy_source_key() -> RedisError {
    RedisError::Str("ERR source key does not exist")
}

pub fn err_copy_source_path() -> RedisError {
    RedisError::Str("ERR source path does not exist")
}

pub fn err_copy_multiple_source_matches() -> RedisError {
    RedisError::Str("ERR source path must match exactly one value")
}

/// A prepared COPY target must belong to its original match list.
pub fn err_copy_target_not_found() -> RedisError {
    RedisError::Str("ERR internal JSON.COPY error: prepared target not found in matches")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ijson::IValue;

    /// A holder that implements only the per-path methods, as a backend written before
    /// the multi-target forms does. None of them is reached by the calls below.
    struct PerPathOnly;

    impl WriteHolder<IValue, IValue> for PerPathOnly {
        fn delete(&mut self) -> RedisResult<()> {
            unreachable!()
        }
        fn get_value(&mut self) -> RedisResult<Option<&mut IValue>> {
            unreachable!()
        }
        fn set_value(&mut self, _: Vec<String>, _: IValue) -> RedisResult<bool> {
            unreachable!()
        }
        fn merge_value(&mut self, _: Vec<String>, _: IValue) -> RedisResult<bool> {
            unreachable!()
        }
        fn dict_add(&mut self, _: Vec<String>, _: &str, _: IValue) -> RedisResult<bool> {
            unreachable!()
        }
        fn delete_path(&mut self, _: Vec<String>) -> RedisResult<bool> {
            unreachable!()
        }
        fn incr_by(&mut self, _: Vec<String>, _: &str) -> RedisResult<Number> {
            unreachable!()
        }
        fn mult_by(&mut self, _: Vec<String>, _: &str) -> RedisResult<Number> {
            unreachable!()
        }
        fn pow_by(&mut self, _: Vec<String>, _: &str) -> RedisResult<Number> {
            unreachable!()
        }
        fn bool_toggle(&mut self, _: Vec<String>) -> RedisResult<bool> {
            unreachable!()
        }
        fn str_append(&mut self, _: Vec<String>, _: String) -> RedisResult<usize> {
            unreachable!()
        }
        fn arr_append(&mut self, _: Vec<String>, _: Vec<IValue>, _: usize) -> RedisResult<usize> {
            unreachable!()
        }
        fn arr_insert(&mut self, _: Vec<String>, _: &[IValue], _: i64) -> RedisResult<usize> {
            unreachable!()
        }
        fn arr_insert_with_depth(
            &mut self,
            _: Vec<String>,
            _: &[IValue],
            _: i64,
            _: usize,
        ) -> RedisResult<usize> {
            unreachable!()
        }
        fn arr_pop<C: FnOnce(Option<&IValue>) -> RedisResult>(
            &mut self,
            _: Vec<String>,
            _: i64,
            _: C,
        ) -> RedisResult {
            unreachable!()
        }
        fn arr_trim(&mut self, _: Vec<String>, _: i64, _: i64) -> RedisResult<usize> {
            unreachable!()
        }
        fn clear(&mut self, _: Vec<String>) -> RedisResult<usize> {
            unreachable!()
        }
        fn notify_keyspace_event(&mut self, _: &Context, _: &str) -> RedisResult<()> {
            unreachable!()
        }
    }

    /// The default multi-target methods touch nothing and report that they did not run,
    /// so a command on such a holder takes its two-phase path.
    #[test]
    fn default_multi_target_writes_are_not_handled() {
        let steps = [WriteStep::Key("a"), WriteStep::All];
        let mut holder = PerPathOnly;
        assert!(holder.str_append_steps(&steps, "\"x\"").unwrap().is_none());
        assert!(holder
            .arr_append_steps(&steps, &[IValue::NULL], 0)
            .unwrap()
            .is_none());
        for op in [NumOp::Incr, NumOp::Mult, NumOp::Pow] {
            assert!(holder.num_op_steps(&steps, "1", op).unwrap().is_none());
        }
        assert!(holder.bool_toggle_steps(&steps).unwrap().is_none());
        assert!(holder.clear_steps(&steps).unwrap().is_none());
        assert!(holder
            .arr_insert_steps(&steps, &[IValue::NULL], 0, 0)
            .unwrap()
            .is_none());
        assert!(holder.arr_pop_steps(&steps, -1).unwrap().is_none());
        assert!(holder.arr_trim_steps(&steps, 0, -1).unwrap().is_none());
    }
}
