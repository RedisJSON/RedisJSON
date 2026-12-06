/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

pub use ijson::FloatType;
use json_path::json_path::WriteStep;
use json_path::select_value::SelectValue;
use json_path::{compile, json_path::Query};
use redis_module::key::KeyFlags;
use serde_json::Number;
use std::borrow::Borrow;

use redis_module::raw::RedisModuleKey;
use redis_module::RedisError;
use redis_module::{Context, RedisResult, RedisString};

use crate::Format;

pub struct SetUpdateInfo {
    pub path: Vec<String>,
}

pub struct AddUpdateInfo {
    pub path: Vec<String>,
    pub key: String,
}

pub enum UpdateInfo {
    SUI(SetUpdateInfo),
    AUI(AddUpdateInfo),
}

/// The arithmetic of JSON.NUMINCRBY, JSON.NUMMULTBY and JSON.NUMPOWBY.
#[derive(Debug, Clone, Copy)]
pub enum NumOp {
    Incr,
    Mult,
    Pow,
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

    /// [`WriteHolder::str_append`] on every match.
    fn str_append_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        val: &str,
    ) -> RedisResult<Vec<Option<usize>>>;
    /// [`WriteHolder::arr_append`] on every match; `operand_depth` is checked once, at the
    /// first array matched, since every match of `steps` has the same depth.
    fn arr_append_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        args: &[O],
        operand_depth: usize,
    ) -> RedisResult<Vec<Option<usize>>>;
    /// [`WriteHolder::incr_by`] (or `mult_by`, `pow_by`) on every number matched.
    fn num_op_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        num: &str,
        op: NumOp,
    ) -> RedisResult<Vec<Option<Number>>>;

    /// [`WriteHolder::bool_toggle`] on every boolean matched: the new value.
    fn bool_toggle_steps(&mut self, steps: &[WriteStep<'_>]) -> RedisResult<Vec<Option<bool>>>;
    /// [`WriteHolder::clear`] on every match that [`crate::commands::clear_takes`] (as
    /// the match is when the walk reaches it): the number of matches cleared. A
    /// typed-array element it takes is an error that stops the walk, as `clear` is. The
    /// caller must not pass steps that can select one position twice (a union): the
    /// two-phase command filters every match before it clears any.
    fn clear_steps(&mut self, steps: &[WriteStep<'_>]) -> RedisResult<usize>;
    /// [`WriteHolder::arr_insert_with_depth`] on every array matched. Every array is
    /// checked (index, then depth, in match order) before any is changed, as the
    /// two-phase command validates all its paths first.
    fn arr_insert_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        args: &[O],
        index: i64,
        operand_depth: usize,
    ) -> RedisResult<Vec<Option<usize>>>;
    /// [`WriteHolder::arr_pop`] on every array matched: `Some(popped)` per array
    /// (`Some(None)` for an empty one), `None` for a match that is not an array.
    fn arr_pop_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        index: i64,
    ) -> RedisResult<Vec<Option<Option<O>>>>;
    /// [`WriteHolder::arr_trim`] on every array matched: the new length.
    fn arr_trim_steps(
        &mut self,
        steps: &[WriteStep<'_>],
        start: i64,
        stop: i64,
    ) -> RedisResult<Vec<Option<usize>>>;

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
