/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use crate::select_value::{is_equal, SelectValue, SelectValueType, ValueRef};
use itertools::Itertools;
use log::trace;
use pest::iterators::{Pair, Pairs};
use pest::Parser;
use pest_derive::Parser;
use redis_module::rediserror::RedisError;
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Debug;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

/// Cached mirror of Redis' `hide-user-data-from-log` server config.
///
/// Defaults to `false`, which is Redis core's own default for the config. The
/// RedisJSON module keeps it in sync — once at load time and again on every
/// `CONFIG SET` (see `sync_hide_user_data_from_log` in the `redis_json`
/// crate). When this crate is used outside the module (the standalone
/// `jsonpath` binary or the unit tests) there is no server to read from, so
/// the default preserves the previous, fully verbose tracing behaviour.
static HIDE_USER_DATA_FROM_LOG: AtomicBool = AtomicBool::new(false);

/// Update the cached value of Redis' `hide-user-data-from-log` server config.
// Unused by the standalone `jsonpath` binary, which has no server to read from.
#[allow(dead_code)]
pub fn set_hide_user_data_from_log(hide: bool) {
    HIDE_USER_DATA_FROM_LOG.store(hide, AtomicOrdering::Relaxed);
}

/// Whether user data must be kept out of the logs, mirroring Redis core's
/// `hide-user-data-from-log` server config. Used to gate trace logs whose
/// arguments would otherwise expose document values, query literals or paths.
#[must_use]
pub fn hide_user_data_from_log() -> bool {
    HIDE_USER_DATA_FROM_LOG.load(AtomicOrdering::Relaxed)
}

/// `trace!` for log messages whose formatted arguments may contain user data —
/// document values, query literals or JSON paths. Mirrors Redis core's
/// `hide-user-data-from-log`: the message is emitted only while that server
/// config is disabled (see [`hide_user_data_from_log`]), so enabling it
/// keeps user data out of the logs. Structural traces (grammar rule names,
/// "missing operand" diagnostics, …) stay on plain `trace!` and are unaffected.
macro_rules! trace_user_data {
    ($($arg:tt)*) => {
        if !crate::json_path::hide_user_data_from_log() {
            ::log::trace!($($arg)*);
        }
    };
}

// Macro to handle items() iterator for both Borrowed and Owned ValueRef cases
macro_rules! value_ref_items {
    ($value_ref:expr) => {{
        match $value_ref {
            ValueRef::Borrowed(borrowed_val) => {
                // For borrowed values, convert keys to owned for consistent return type.
                // Empty when `get_type` and `items()` disagree (defensive).
                // This branch now borrows keys and iterates lazily, avoiding a temporary Vec.
                match borrowed_val.items() {
                    Some(iter) => Box::new(iter.map(|(k, v)| (Cow::Borrowed(k), v)))
                        as Box<dyn Iterator<Item = (Cow<'_, str>, ValueRef<'_, S>)>>,
                    None => Box::new(std::iter::empty())
                        as Box<dyn Iterator<Item = (Cow<'_, str>, ValueRef<'_, S>)>>,
                }
            }
            ValueRef::Owned(owned_val) => {
                // For owned values, collect first to avoid lifetime issues
                let collected = owned_val
                    .items()
                    .map(|iter| {
                        iter.map(|(k, v)| {
                            (Cow::Owned(k.to_string()), ValueRef::Owned(v.inner_cloned()))
                        })
                        .collect_vec()
                    })
                    .unwrap_or_default();
                Box::new(collected.into_iter())
                    as Box<dyn Iterator<Item = (Cow<'_, str>, ValueRef<'_, S>)>>
            }
        }
    }};
}

// Macro to handle values() iterator for both Borrowed and Owned ValueRef cases
macro_rules! value_ref_values {
    ($value_ref:expr) => {{
        match $value_ref {
            ValueRef::Borrowed(borrowed_val) => {
                // Empty iterator when not a container; filter branch uses `get_type` but values may be absent.
                match borrowed_val.values() {
                    Some(iter) => Box::new(iter) as Box<dyn Iterator<Item = ValueRef<'_, S>>>,
                    None => Box::new(std::iter::empty()) as Box<dyn Iterator<Item = ValueRef<'_, S>>>,
                }
            }
            ValueRef::Owned(owned_val) => {
                let collected = owned_val
                    .values()
                    .map(|iter| iter.map(|v| ValueRef::Owned(v.inner_cloned())).collect_vec())
                    .unwrap_or_default();
                Box::new(collected.into_iter()) as Box<dyn Iterator<Item = ValueRef<'_, S>>>
            }
        }
    }};
}

macro_rules! value_ref_get_key {
    ($value_ref:expr, $curr:expr) => {{
        match &$value_ref {
            ValueRef::Borrowed(v) => v.get_key($curr),
            ValueRef::Owned(v) => v.get_key($curr).map(|v| ValueRef::Owned(v.inner_cloned())),
        }
    }};
}

macro_rules! value_ref_get_index {
    ($value_ref:expr, $i:expr) => {{
        match &$value_ref {
            ValueRef::Borrowed(v) => v.get_index($i),
            ValueRef::Owned(v) => v.get_index($i).map(|v| ValueRef::Owned(v.inner_cloned())),
        }
    }};
}

#[derive(Parser)]
#[grammar = "grammar.pest"]
pub struct JsonPathParser;

#[derive(Debug, PartialEq, Eq)]
pub enum JsonPathToken {
    String,
    Number,
}

/// One segment of a static path recognized by `scan_static_path`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticStep<'i> {
    /// `.key`, `['key']` or `["key"]` (without escapes): one object key.
    Key(&'i str),
    /// `[n]` / `.[n]`: one array index. `text` is the index as written (for `pop_last`),
    /// `value` the index parsed exactly as the pest path parses it.
    Index { text: &'i str, value: i64 },
}

/// One segment of a path whose matches all sit at the same depth (see
/// [`Query::write_steps`]).
#[allow(dead_code)] // The standalone binary does not write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStep<'a> {
    /// `.key`: one object member.
    Key(&'a str),
    /// `['a','b']`: object members, in the order written (repeats included).
    Keys(&'a [Box<str>]),
    /// `[n]`, `[n,m]`: array elements, in the order written; resolve each with
    /// [`WriteStep::abs_index`].
    Indexes(&'a [i64]),
    /// `*`: every member or element, in order.
    All,
    /// A slice of an array (see [`WriteStep::range_indexes`]).
    Range {
        start: Option<i64>,
        end: Option<i64>,
        step: usize,
    },
}

#[allow(dead_code)]
impl WriteStep<'_> {
    /// The element an index written in a path selects in an array of `len` elements, as
    /// the evaluator resolves it (a result `>= len` selects nothing).
    #[must_use]
    pub fn abs_index(index: i64, len: usize) -> usize {
        calc_abs_index(index, len)
    }

    /// The elements a slice selects in an array of `len` elements, in order.
    pub fn range_indexes(
        start: Option<i64>,
        end: Option<i64>,
        step: usize,
        len: usize,
    ) -> impl Iterator<Item = usize> {
        let start = start.map_or(0, |i| calc_abs_index(i, len));
        let end = end.map_or(len, |i| calc_abs_index(i, len));
        (start..end).step_by(step)
    }
}

/// The segments of a compiled path.
#[derive(Debug, Clone)]
pub enum QueryRoot<'i> {
    /// The pest parse tree (every path the static scanner does not accept).
    Pest(Pairs<'i, Rule>),
    /// A static path (`$`, `$.a.b`, `$[7]`, `$.a['b'][0]`): scanned without pest.
    /// It selects at most one node.
    Static(Vec<StaticStep<'i>>),
    /// An owned form of a non-static path (see [`PathIr`]), shared with the compiled-path
    /// cache. It borrows nothing from the path string.
    Ir(IrPath),
}

/// One segment of a path in owned form: the pest `root` children, one for one.
#[derive(Debug)]
enum IrSeg {
    /// `..`: the next segment applies to this node and to every descendant.
    FullScan,
    /// `*`: every member or element.
    All,
    /// `.key` (`Rule::literal`).
    Key(Box<str>),
    /// `['a']`, `["a",'b']` (`Rule::string_list`), unescaped.
    Strings(Vec<Box<str>>),
    /// `[n]`, `[n,m]` (`Rule::numbers_list`). `first_text` is the first index as written
    /// (for `pop_last`); `values` are parsed as the interpreter parses them.
    Indexes {
        first_text: Box<str>,
        values: Vec<i64>,
    },
    /// A slice (`Rule::numbers_range`).
    Range(IrRange),
    /// An owned filter evaluated by the cached path (see [`FastFilter`]).
    Filter(FastFilter),
}

/// A slice, as `calc_range` reads it: `None` bounds are the start / the end of the array.
#[derive(Debug)]
struct IrRange {
    start: Option<i64>,
    end: Option<i64>,
    step: usize,
}

/// A whole path in owned form. Every valid path whose segments are keys, indexes, unions,
/// slices, `*`, `..` and filters the fast path can lower has one; a path with any other
/// filter, and every projection, keeps its pest tree. It holds no reference to the path
/// string and no `Rc`, so it can be shared between threads and kept in the compiled-path
/// cache.
#[derive(Debug)]
pub struct PathIr {
    segs: Vec<IrSeg>,
}

/// An owned path and how many of its leading segments are still part of the query
/// (`pop_last` / `pop_last_object_key` shorten the query without copying the path).
#[derive(Debug, Clone)]
pub struct IrPath {
    ir: Arc<PathIr>,
    len: usize,
}

impl IrPath {
    fn segs(&self) -> &[IrSeg] {
        &self.ir.segs[..self.len]
    }
}

/// A compiled JSONPath. Write preparation can peel the object-key suffix from a
/// clone and retain the original query for validation.
#[derive(Debug, Clone)]
pub struct Query<'i> {
    pub root: QueryRoot<'i>,
    is_static: Option<bool>,
    size: Option<usize>,
    /// For a projection query (e.g. `$.a + 1`, `$arr.length()`) this holds the top-level
    /// `arith_expr` to evaluate; `None` for a plain path. A projection is read-only (it has
    /// no document path) and is evaluated via `PathCalculator::eval_projection` — `root` is
    /// left empty and unused.
    #[allow(dead_code)]
    projection: Option<Pair<'i, Rule>>,
    /// Whether by-value evaluation can record this path and admit it when repeated.
    /// The parse tree already retains its original input string.
    admit: bool,
}

#[derive(Debug)]
pub struct QueryCompilationError {
    location: usize,
    message: String,
}

impl From<QueryCompilationError> for RedisError {
    fn from(e: QueryCompilationError) -> Self {
        Self::String(e.to_string())
    }
}

impl<'i> Query<'i> {
    /// A by-value evaluation can admit a repeated path, then use its owned form.
    #[inline]
    #[allow(dead_code)] // The standalone binary evaluates through `PathCalculator` only.
    pub(crate) fn take_admission(&mut self) {
        if self.admit {
            self.admit_now();
        }
    }

    #[cold]
    #[inline(never)]
    #[allow(dead_code)]
    fn admit_now(&mut self) {
        self.admit = false;
        if let QueryRoot::Pest(root) = &self.root {
            if let Some(ir) = path_cache_admit(root.get_input(), root) {
                self.root = QueryRoot::Ir(ir);
            }
        }
    }

    /// Pop the last element from the compiled json path.
    /// For example, if the json path is $.foo.bar then `pop_last`
    /// will return bar and leave the json path query with $.foo
    #[allow(dead_code)]
    pub fn pop_last(&mut self) -> Option<(String, JsonPathToken)> {
        // The shortened query no longer means the admitted path.
        self.admit = false;
        let root = match &mut self.root {
            QueryRoot::Pest(root) => root,
            QueryRoot::Static(steps) => {
                return steps.pop().map(|last| match last {
                    StaticStep::Key(key) => (key.to_string(), JsonPathToken::String),
                    StaticStep::Index { text, .. } => (text.to_string(), JsonPathToken::Number),
                })
            }
            QueryRoot::Ir(path) => {
                // Like `next_back` on the pest tree: the segment is consumed even when it
                // is not a key or an index.
                let last = path.segs().last()?;
                let popped = match last {
                    IrSeg::Key(key) => Some((key.to_string(), JsonPathToken::String)),
                    IrSeg::Indexes { first_text, .. } => {
                        Some((first_text.to_string(), JsonPathToken::Number))
                    }
                    IrSeg::Strings(keys) => keys
                        .first()
                        .map(|key| (key.to_string(), JsonPathToken::String)),
                    _ => None,
                };
                path.len -= 1;
                return popped;
            }
        };
        root.next_back().and_then(|last| match last.as_rule() {
            Rule::literal => Some((last.as_str().to_string(), JsonPathToken::String)),
            Rule::number => Some((last.as_str().to_string(), JsonPathToken::Number)),
            Rule::numbers_list => last.into_inner().next().map(|rule| {
                let stringified = rule.as_str().to_string();
                (stringified, JsonPathToken::Number)
            }),
            Rule::string_list => last.into_inner().next().map(|rule| {
                let unescaped = unescape_string_value(rule).into_owned();
                (unescaped, JsonPathToken::String)
            }),
            _ => None,
        })
    }

    /// Pop the last path segment, but only when it names exactly one object key
    /// -- `foo` in `$.a.foo`, `$.a["foo"]` or `$..foo`.
    ///
    /// Returns `None` and leaves the query untouched for every segment that
    /// could address more than one member (`*`, `..`, a filter, a slice, an
    /// index list, a multi-name union) or that addresses an array index. This
    /// lets a caller peel the trailing run of plain object keys off a path and
    /// keep the rest as a prefix to evaluate.
    ///
    /// Unlike [`Self::pop_last`], which returns the *first* name of a
    /// multi-name union such as `$['a','b']`, this rejects such a segment --
    /// and it invalidates the cached `is_static`/`size`, so a later call
    /// reflects the truncated query rather than the original.
    #[allow(dead_code)]
    pub fn pop_last_object_key(&mut self) -> Option<String> {
        let root = match &mut self.root {
            QueryRoot::Pest(root) => root,
            QueryRoot::Static(steps) => {
                let StaticStep::Key(key) = *steps.last()? else {
                    return None;
                };
                steps.pop();
                self.is_static = None;
                self.size = None;
                return Some(key.to_string());
            }
            QueryRoot::Ir(path) => {
                let key = match path.segs().last()? {
                    IrSeg::Key(key) => key.to_string(),
                    IrSeg::Strings(keys) if keys.len() == 1 => keys[0].to_string(),
                    _ => return None,
                };
                path.len -= 1;
                self.is_static = None;
                self.size = None;
                return Some(key);
            }
        };
        let mut remaining = root.clone();
        let last = remaining.next_back()?;
        let key = match last.as_rule() {
            Rule::literal => last.as_str().to_string(),
            Rule::string_list => {
                let mut names = last.into_inner();
                let first = names.next()?;
                if names.next().is_some() {
                    return None;
                }
                unescape_string_value(first).into_owned()
            }
            _ => return None,
        };
        self.admit = false;
        *root = remaining;
        self.is_static = None;
        self.size = None;
        Some(key)
    }

    /// Returns the amount of elements in the json path
    /// Example: $.foo.bar has 2 elements
    #[allow(dead_code)]
    pub fn size(&mut self) -> usize {
        if self.size.is_none() {
            self.is_static();
        }
        self.size.unwrap_or(0)
    }

    /// Returns whether the compiled json path is static
    /// A static path is a path that is promised to have at most a single result.
    /// Example:
    ///     static path: $.foo.bar
    ///     non-static path: $.*.bar
    #[allow(dead_code)]
    pub fn is_static(&mut self) -> bool {
        if let Some(b) = self.is_static {
            return b;
        }
        let root_copy = match &self.root {
            QueryRoot::Pest(root) => root.clone(),
            QueryRoot::Static(steps) => {
                self.size = Some(steps.len());
                self.is_static = Some(true);
                return true;
            }
            QueryRoot::Ir(path) => {
                let segs = path.segs();
                let is_static = segs.iter().all(|seg| match seg {
                    IrSeg::Key(_) => true,
                    IrSeg::Strings(keys) => keys.len() <= 1,
                    IrSeg::Indexes { values, .. } => values.len() <= 1,
                    _ => false,
                });
                self.size = Some(segs.len());
                self.is_static = Some(is_static);
                return is_static;
            }
        };
        let mut size = 0;
        let mut is_static = true;
        for n in root_copy {
            size += 1;
            match n.as_rule() {
                Rule::literal | Rule::number => continue,
                Rule::numbers_list | Rule::string_list => {
                    let inner = n.into_inner();
                    if inner.count() > 1 {
                        is_static = false;
                    }
                }
                _ => is_static = false,
            }
        }
        self.size = Some(size);
        self.is_static = Some(is_static);
        is_static
    }

    /// The segments of a path whose matches are all at the same depth, for a write that
    /// mutates each match in one walk instead of collecting concrete paths first: `None`
    /// for a projection, for a path with `..` or a filter, and for a path the
    /// compiled-path cache has not lowered (the caller then evaluates it as before).
    ///
    /// Every match of such a path is a distinct position at depth `len()` (or the same
    /// position again, for a repeated union member), so mutating one match cannot add,
    /// remove or reorder another. The steps select the same nodes, in the same order, as
    /// `calc_once_with_paths` on this query.
    #[allow(dead_code)]
    pub fn write_steps(&mut self) -> Option<Vec<WriteStep<'_>>> {
        if self.projection.is_some() {
            return None;
        }
        self.take_admission();
        match &self.root {
            QueryRoot::Pest(_) => None,
            QueryRoot::Static(steps) => Some(
                steps
                    .iter()
                    .map(|step| match step {
                        StaticStep::Key(key) => WriteStep::Key(key),
                        StaticStep::Index { value, .. } => {
                            WriteStep::Indexes(std::slice::from_ref(value))
                        }
                    })
                    .collect(),
            ),
            QueryRoot::Ir(path) => path
                .segs()
                .iter()
                .map(|seg| match seg {
                    IrSeg::FullScan | IrSeg::Filter(_) => None,
                    IrSeg::All => Some(WriteStep::All),
                    IrSeg::Key(key) => Some(WriteStep::Key(key)),
                    IrSeg::Strings(keys) => Some(WriteStep::Keys(keys)),
                    IrSeg::Indexes { values, .. } => Some(WriteStep::Indexes(values)),
                    IrSeg::Range(range) => Some(WriteStep::Range {
                        start: range.start,
                        end: range.end,
                        step: range.step,
                    }),
                })
                .collect(),
        }
    }

    /// Whether this query is a projection (a computed expression such as `$.a + 1` or
    /// `$arr.length()`) rather than a plain path. Projections are read-only.
    #[allow(dead_code)]
    pub fn is_projection(&self) -> bool {
        self.projection.is_some()
    }

    /// The pest segments of a query the static scanner did not take (unit tests drive
    /// `calc_internal` directly with them).
    #[cfg(test)]
    pub(crate) fn pest_root(&self) -> Pairs<'i, Rule> {
        match &self.root {
            QueryRoot::Pest(root) => root.clone(),
            QueryRoot::Static(_) => panic!("static path has no pest segments"),
            QueryRoot::Ir(_) => panic!("a path in owned form has no pest segments"),
        }
    }

    /// The top-level `arith_expr` of a projection query, if any (for `eval_projection`).
    #[allow(dead_code)]
    pub(crate) fn projection_expr(&self) -> Option<&Pair<'i, Rule>> {
        self.projection.as_ref()
    }
}

impl std::fmt::Display for QueryCompilationError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        write!(
            f,
            "Error occurred at position {}, {}",
            self.location, self.message
        )
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        match self {
            Self::literal => write!(f, "<string>"),
            Self::all => write!(f, "'*'"),
            Self::full_scan => write!(f, "'..'"),
            Self::numbers_list => write!(f, "'<number>[,<number>,...]'"),
            Self::string_list => write!(f, "'<string>[,<string>,...]'"),
            Self::numbers_range => write!(f, "['start:end:steps']"),
            Self::number => write!(f, "'<number>'"),
            Self::filter => write!(f, "'[?(filter_expression)]'"),
            _ => write!(f, "{self:?}"),
        }
    }
}

fn unescape_string_value<'a>(pair: Pair<'a, Rule>) -> Cow<'a, str> {
    let s = pair.as_str();
    match pair.as_rule() {
        Rule::string_value => Cow::Borrowed(s),
        Rule::string_value_escape_1 => Cow::Owned(s.replace("\\\\", "\\").replace("\\\"", "\"")),
        Rule::string_value_escape_2 => Cow::Owned(s.replace("\\\\", "\\").replace("\\'", "'")),
        other => unreachable!(
            "unescape_string_value: unexpected rule {:?} (expected string leaf rule)",
            other
        ),
    }
}

// Test-only counter of `build_literal` invocations on the current thread. Lets tests
// assert that a constant filter literal is materialized once per query (cached) rather
// than once per element. Thread-local so parallel tests don't interfere — evaluation is
// synchronous, so every call runs on the thread that started the query.
#[cfg(test)]
thread_local! {
    pub(crate) static BUILD_LITERAL_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Test-only counter of actual `Regex::new` compilations (cache misses) on the current
// thread. Mirrors `BUILD_LITERAL_CALLS` for the regex cache: lets tests assert a constant
// pattern is compiled once per query, including when it lives inside a nested subquery.
#[cfg(test)]
thread_local! {
    pub(crate) static REGEX_COMPILE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Recursively build an owned JSON `Value` from an array/object literal parse subtree
/// (e.g. `[1,{"a":2}]`). Used for structured filter operands; compared against the
/// document value via the cross-type `is_equal`.
///
fn build_literal(pair: Pair<Rule>) -> Value {
    #[cfg(test)]
    BUILD_LITERAL_CALLS.with(|c| c.set(c.get() + 1));
    match pair.as_rule() {
        Rule::array_literal => Value::Array(pair.into_inner().map(build_literal).collect()),
        Rule::object_literal => Value::Object(
            pair.into_inner()
                .map(|member| {
                    let mut it = member.into_inner();
                    let key = it
                        .next()
                        .map(|k| unescape_string_value(k).into_owned())
                        .unwrap_or_default();
                    let value = it.next().map_or(Value::Null, build_literal);
                    (key, value)
                })
                .collect(),
        ),
        Rule::decimal => {
            let s = pair.as_str();
            if let Ok(i) = s.parse::<i64>() {
                Value::from(i)
            } else if let Some(n) = s.parse::<f64>().ok().and_then(serde_json::Number::from_f64) {
                Value::Number(n)
            } else {
                Value::Null
            }
        }
        Rule::string_value | Rule::string_value_escape_1 | Rule::string_value_escape_2 => {
            Value::String(unescape_string_value(pair).into_owned())
        }
        Rule::boolean_true => Value::Bool(true),
        Rule::boolean_false => Value::Bool(false),
        Rule::null => Value::Null,
        other => {
            trace!("build_literal: unexpected rule {other:?}");
            Value::Null
        }
    }
}

/// A numeric value extracted from a term/value for membership comparison.
#[derive(Clone, Copy)]
enum Num {
    Int(i64),
    Float(f64),
}

/// Numeric equality matching `==`: exact for two integers, by `f64` value otherwise.
///
/// NOTE: mixed int/float comparison goes through `f64`, which loses precision above
/// 2^53 — e.g. `9007199254740993` and `9007199254740992` compare equal. This matches
/// the existing `==`/`is_equal` numeric coercion, but `in`/`nin` now route through here
/// too, so large-integer membership can match a near-but-unequal value.
fn numbers_equal(a: Num, b: Num) -> bool {
    match (a, b) {
        (Num::Int(x), Num::Int(y)) => x == y,
        (Num::Float(x), Num::Float(y)) => x == y,
        (Num::Int(x), Num::Float(y)) | (Num::Float(y), Num::Int(x)) => x as f64 == y,
    }
}

/// Numeric view of a `SelectValue` (integer or double), `None` if not a number.
fn value_as_number<V: SelectValue>(v: &V) -> Option<Num> {
    match v.get_type() {
        SelectValueType::Long => v.get_long().map(Num::Int),
        SelectValueType::Double => v.get_double().map(Num::Float),
        _ => None,
    }
}

fn literal_value_term<'i, 'j, S: SelectValue>(v: &Value) -> TermEvaluationResult<'i, 'j, S> {
    match v {
        Value::Number(n) => n.as_i64().map_or_else(
            || {
                n.as_f64()
                    .map_or(TermEvaluationResult::Invalid, TermEvaluationResult::Float)
            },
            TermEvaluationResult::Integer,
        ),
        Value::String(s) => TermEvaluationResult::String(s.clone()),
        Value::Bool(b) => TermEvaluationResult::Bool(*b),
        Value::Null => TermEvaluationResult::Null,
        other => TermEvaluationResult::Literal(Rc::new(other.clone())),
    }
}

/// Equality between two document values with `in`/`nin` number coercion: integers and
/// doubles compare by numeric value (`1` == `1.0`); everything else uses deep `is_equal`
/// equality. Mirrors `equals_value`, so the set operators agree with `in`/`nin`.
fn values_equal<A: SelectValue, B: SelectValue>(a: &A, b: &B) -> bool {
    match (value_as_number(a), value_as_number(b)) {
        (Some(x), Some(y)) => numbers_equal(x, y),
        _ => is_equal(a, b),
    }
}

/// True if `needle` equals any element of the array-shaped term `haystack` (array value,
/// array literal, or nodelist). Comparison coerces numbers like `in`/`nin` (`1` == `1.0`)
/// and uses deep `is_equal` for everything else, so the set operators agree with
/// membership. Non-array `haystack` ⇒ false.
fn value_in_array<'i, 'j, S: SelectValue, V: SelectValue>(
    needle: &V,
    haystack: &TermEvaluationResult<'i, 'j, S>,
) -> bool {
    match haystack {
        TermEvaluationResult::Value(v) if v.as_ref().get_type() == SelectValueType::Array => v
            .as_ref()
            .values()
            .is_some_and(|mut it| it.any(|e| values_equal(needle, e.as_ref()))),
        TermEvaluationResult::Literal(l) => match l.as_ref() {
            Value::Array(items) => items.iter().any(|it| values_equal(needle, it)),
            _ => false,
        },
        TermEvaluationResult::NodeList(list) => {
            list.iter().any(|v| values_equal(needle, v.as_ref()))
        }
        TermEvaluationResult::Results(vs) => vs.iter().any(|v| values_equal(needle, v)),
        _ => false,
    }
}

impl Num {
    fn as_f64(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }
}

/// Apply a binary arithmetic operator to two numbers. Integer operands stay integer
/// for `+ - *` (falling back to float on overflow) and `%`; division is always float.
///
/// Division/modulo by zero returns `None`, which the caller turns into `Invalid`
/// (RFC 9535 "Nothing"): the surrounding comparison then evaluates to false and the
/// node is skipped. NOTE: rather than raising a hard "division by zero" error, we
/// return Nothing because the path evaluator has no error channel — every operand
/// resolves to a value or to Nothing, never to an error — so a single bad element
/// cannot abort the whole command. (Same
/// rule applies to any non-numeric arithmetic operand, e.g. `@.str * 2` → Nothing.)
fn num_binop<'i, 'j, S: SelectValue>(
    operator: Rule,
    a: Num,
    b: Num,
) -> Option<TermEvaluationResult<'i, 'j, S>> {
    use Num::Int;
    match operator {
        Rule::add | Rule::sub | Rule::mul => {
            if let (Int(x), Int(y)) = (a, b) {
                let checked = match operator {
                    Rule::add => x.checked_add(y),
                    Rule::sub => x.checked_sub(y),
                    Rule::mul => x.checked_mul(y),
                    _ => unreachable!("num_binop: outer arm guarantees add/sub/mul"),
                };
                if let Some(v) = checked {
                    return Some(TermEvaluationResult::Integer(v));
                }
            }
            let (x, y) = (a.as_f64(), b.as_f64());
            let v = match operator {
                Rule::add => x + y,
                Rule::sub => x - y,
                Rule::mul => x * y,
                _ => unreachable!("num_binop: outer arm guarantees add/sub/mul"),
            };
            Some(TermEvaluationResult::Float(v))
        }
        Rule::div => {
            let y = b.as_f64();
            (y != 0.0).then(|| TermEvaluationResult::Float(a.as_f64() / y))
        }
        Rule::rem => match (a, b) {
            // `checked_rem` yields None for a zero divisor and for the i64::MIN % -1
            // overflow, both of which become Nothing (rather than panicking).
            (Int(x), Int(y)) => x.checked_rem(y).map(TermEvaluationResult::Integer),
            _ => {
                let y = b.as_f64();
                (y != 0.0).then(|| TermEvaluationResult::Float(a.as_f64() % y))
            }
        },
        _ => None,
    }
}

/// Apply a binary arithmetic operator to two term results (both must be numbers).
fn arith_binop<'i, 'j, S: SelectValue>(
    operator: Rule,
    a: &TermEvaluationResult<'i, 'j, S>,
    b: &TermEvaluationResult<'i, 'j, S>,
) -> TermEvaluationResult<'i, 'j, S> {
    match (a.as_number(), b.as_number()) {
        (Some(x), Some(y)) => num_binop(operator, x, y).unwrap_or(TermEvaluationResult::Invalid),
        _ => TermEvaluationResult::Invalid,
    }
}

/// Apply a unary `+`/`-` to a term result (must be a number).
fn arith_unary<'i, 'j, S: SelectValue>(
    operator: Rule,
    v: TermEvaluationResult<'i, 'j, S>,
) -> TermEvaluationResult<'i, 'j, S> {
    match v.as_number() {
        Some(Num::Int(n)) => match operator {
            Rule::neg => n.checked_neg().map_or_else(
                || TermEvaluationResult::Float(-(n as f64)),
                TermEvaluationResult::Integer,
            ),
            _ => TermEvaluationResult::Integer(n),
        },
        Some(Num::Float(f)) => match operator {
            Rule::neg => TermEvaluationResult::Float(-f),
            _ => TermEvaluationResult::Float(f),
        },
        None => TermEvaluationResult::Invalid,
    }
}

/// RFC 9535 `length()` on a value: chars for strings, element/member count for
/// arrays/objects, `None` (Nothing) otherwise. Generic over any `SelectValue`.
fn value_length<V: SelectValue>(v: &V) -> Option<usize> {
    match v.get_type() {
        SelectValueType::String => v.as_str().map(|s| s.chars().count()),
        SelectValueType::Array | SelectValueType::Object => v.len(),
        _ => None,
    }
}

fn function_length<'i, 'j, S: SelectValue>(
    arg: &TermEvaluationResult<'i, 'j, S>,
) -> TermEvaluationResult<'i, 'j, S> {
    match arg {
        TermEvaluationResult::Str(s) => Some(s.chars().count()),
        TermEvaluationResult::String(s) => Some(s.chars().count()),
        TermEvaluationResult::Value(v) => value_length(v.as_ref()),
        TermEvaluationResult::Literal(l) => value_length(l.as_ref()),
        TermEvaluationResult::NodeList(list) if list.len() == 1 => value_length(list[0].as_ref()),
        TermEvaluationResult::Results(vs) => Some(vs.len()),
        TermEvaluationResult::NodeList(_)
        | TermEvaluationResult::Integer(_)
        | TermEvaluationResult::Float(_)
        | TermEvaluationResult::Bool(_)
        | TermEvaluationResult::Null
        | TermEvaluationResult::Invalid => None,
    }
    .map_or(TermEvaluationResult::Invalid, |n| {
        TermEvaluationResult::Integer(n as i64)
    })
}

/// RFC 9535 `count()`: number of nodes in a nodelist. A single value counts as 1,
/// an empty/absent query (`Invalid`) as 0. A synthesized `Results` list (`keys()`/`~`/
/// `append()`) counts its elements, so `$.obj.keys().count()` is the key count.
fn function_count<'i, 'j, S: SelectValue>(arg: &TermEvaluationResult<'i, 'j, S>) -> i64 {
    match arg {
        TermEvaluationResult::Invalid => 0,
        TermEvaluationResult::NodeList(list) => list.len() as i64,
        TermEvaluationResult::Results(vs) => vs.len() as i64,
        TermEvaluationResult::Integer(_)
        | TermEvaluationResult::Float(_)
        | TermEvaluationResult::Str(_)
        | TermEvaluationResult::String(_)
        | TermEvaluationResult::Value(_)
        | TermEvaluationResult::Literal(_)
        | TermEvaluationResult::Bool(_)
        | TermEvaluationResult::Null => 1,
    }
}

/// RFC 9535 `value()`: the value of a single-node nodelist, otherwise Nothing.
fn function_value<'i, 'j, S: SelectValue>(
    arg: TermEvaluationResult<'i, 'j, S>,
) -> TermEvaluationResult<'i, 'j, S> {
    match arg {
        TermEvaluationResult::NodeList(mut list) if list.len() == 1 => list
            .pop()
            .map_or(TermEvaluationResult::Invalid, TermEvaluationResult::Value),
        v @ TermEvaluationResult::Value(_) => v,
        // A synthesized single-element list (e.g. `keys()` of a one-key object): its lone
        // value, mirroring the single-node nodelist case.
        TermEvaluationResult::Results(mut vs) if vs.len() == 1 => {
            vs.pop().map_or(TermEvaluationResult::Invalid, |v| {
                TermEvaluationResult::Literal(Rc::new(v))
            })
        }
        TermEvaluationResult::NodeList(_)
        | TermEvaluationResult::Integer(_)
        | TermEvaluationResult::Float(_)
        | TermEvaluationResult::Str(_)
        | TermEvaluationResult::String(_)
        | TermEvaluationResult::Literal(_)
        | TermEvaluationResult::Bool(_)
        | TermEvaluationResult::Null
        | TermEvaluationResult::Results(_)
        | TermEvaluationResult::Invalid => TermEvaluationResult::Invalid,
    }
}

/// Borrow the string content of a term result (for `match`/`search` operands).
fn term_as_str<'a, 'i, 'j, S: SelectValue>(
    arg: &'a TermEvaluationResult<'i, 'j, S>,
) -> Option<&'a str> {
    match arg {
        TermEvaluationResult::Str(s) => Some(*s),
        TermEvaluationResult::String(s) => Some(s.as_str()),
        TermEvaluationResult::Value(v) => v.as_ref().as_str(),
        TermEvaluationResult::Literal(l) => l.as_str(),
        TermEvaluationResult::Integer(_)
        | TermEvaluationResult::Float(_)
        | TermEvaluationResult::Bool(_)
        | TermEvaluationResult::Null
        | TermEvaluationResult::NodeList(_)
        | TermEvaluationResult::Results(_)
        | TermEvaluationResult::Invalid => None,
    }
}

// Ordinary paths need no regex maps; initialize them only when a regex is evaluated.
type RegexCache = Option<Box<RegexPatterns>>;

#[derive(Default)]
struct RegexPatterns {
    search: HashMap<String, Option<Regex>>,
    full: HashMap<String, Option<Regex>>,
}

/// Compile `pattern` (caching the result in `cache`) and test it against `s`. `full`
/// anchors the pattern for RFC 9535 `match()`; otherwise it is a substring search
/// (`search()` / the `=~` operator). A constant pattern is invariant across the elements
/// of a filter, so the cache compiles it once per query instead of once per element.
fn regex_matches(cache: &mut RegexCache, pattern: &str, full: bool, s: &str) -> bool {
    // Past the cap we compile uncached; already-cached patterns (the common constant case) still hit.
    const MAX_REGEX_CACHE: usize = 64;
    let cache = cache.get_or_insert_with(Default::default);
    let can_cache = cache.search.len() + cache.full.len() < MAX_REGEX_CACHE;
    let entries = if full {
        &mut cache.full
    } else {
        &mut cache.search
    };
    if let Some(regex) = entries.get(pattern) {
        return regex.as_ref().is_some_and(|re| re.is_match(s));
    }
    #[cfg(test)]
    REGEX_COMPILE_CALLS.with(|c| c.set(c.get() + 1));
    let regex = if full {
        Regex::new(&format!("^(?:{pattern})$")).ok()
    } else {
        Regex::new(pattern).ok()
    };
    let matched = regex.as_ref().is_some_and(|re| re.is_match(s));
    if can_cache {
        entries.insert(pattern.to_owned(), regex);
    }
    matched
}

/// Convert a finite `f64` to `i64`, returning `None` when it falls outside the `i64`
/// range (rather than saturating, as a bare `as i64` would). Callers round or truncate
/// first; this enforces the overflow/range policy in one place.
fn f64_to_i64(v: f64) -> Option<i64> {
    // `i64::MAX` is not exactly representable in f64: `i64::MAX as f64` rounds up to 2^63
    // (one past MAX), so the upper bound must be strict `<` to reject it. `i64::MIN`
    // (-2^63) is exact, so `>=` is correct there.
    (v.is_finite() && v >= i64::MIN as f64 && v < i64::MAX as f64).then_some(v as i64)
}

/// Dispatch a filter-expression function call to its RFC 9535 implementation.
/// `ceiling(n)`/`floor(n)`: round a number to an integer using `round`
/// (`f64::ceil`/`f64::floor`). Integers pass through unchanged; a non-numeric argument
/// or a result outside the `i64` range is Nothing.
fn function_round<'i, 'j, S: SelectValue>(
    arg: Option<&TermEvaluationResult<'i, 'j, S>>,
    round: fn(f64) -> f64,
) -> TermEvaluationResult<'i, 'j, S> {
    match arg.and_then(TermEvaluationResult::as_number) {
        Some(Num::Int(n)) => TermEvaluationResult::Integer(n),
        Some(Num::Float(f)) => f64_to_i64(round(f))
            .map_or(TermEvaluationResult::Invalid, TermEvaluationResult::Integer),
        None => TermEvaluationResult::Invalid,
    }
}

/// `abs(n)`: absolute value. Integers stay integers (i64::MIN overflows -> Nothing);
/// doubles stay doubles. A non-numeric argument is Nothing.
fn function_abs<'i, 'j, S: SelectValue>(
    arg: Option<&TermEvaluationResult<'i, 'j, S>>,
) -> TermEvaluationResult<'i, 'j, S> {
    match arg.and_then(TermEvaluationResult::as_number) {
        Some(Num::Int(n)) => n
            .checked_abs()
            .map_or(TermEvaluationResult::Invalid, TermEvaluationResult::Integer),
        Some(Num::Float(f)) => TermEvaluationResult::Float(f.abs()),
        None => TermEvaluationResult::Invalid,
    }
}

/// `concat(s1, s2, ...)`: concatenate string arguments into one string. Any non-string
/// argument yields Nothing.
fn function_concat<'i, 'j, S: SelectValue>(
    args: &[TermEvaluationResult<'i, 'j, S>],
) -> TermEvaluationResult<'i, 'j, S> {
    let mut out = String::new();
    for a in args {
        match term_as_str(a) {
            Some(s) => out.push_str(s),
            None => return TermEvaluationResult::Invalid,
        }
    }
    TermEvaluationResult::String(out)
}

/// Collect the elements of an array-shaped term (array value, array literal, or
/// nodelist) as `f64`s for the numeric aggregations. Nothing (`None`) if the term is not
/// an array, is empty, or contains a non-numeric element.
fn term_number_seq<'i, 'j, S: SelectValue>(
    arg: &TermEvaluationResult<'i, 'j, S>,
) -> Option<Vec<f64>> {
    let mut out = Vec::new();
    match arg {
        TermEvaluationResult::Value(v) if v.as_ref().get_type() == SelectValueType::Array => {
            for e in v.as_ref().values()? {
                out.push(value_as_number(e.as_ref())?.as_f64());
            }
        }
        TermEvaluationResult::Literal(l) => match l.as_ref() {
            Value::Array(items) => {
                for it in items {
                    out.push(value_as_number(it)?.as_f64());
                }
            }
            _ => return None,
        },
        TermEvaluationResult::NodeList(list) => {
            for v in list {
                out.push(value_as_number(v.as_ref())?.as_f64());
            }
        }
        TermEvaluationResult::Results(vs) => {
            for v in vs {
                out.push(value_as_number(v)?.as_f64());
            }
        }
        _ => return None,
    }
    (!out.is_empty()).then_some(out)
}

fn agg_sum(s: &[f64]) -> f64 {
    s.iter().sum()
}
fn agg_min(s: &[f64]) -> f64 {
    s.iter().copied().fold(f64::INFINITY, f64::min)
}
fn agg_max(s: &[f64]) -> f64 {
    s.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}
fn agg_avg(s: &[f64]) -> f64 {
    // Guaranteed non-empty by `term_number_seq` (returns Nothing for an empty array).
    debug_assert!(!s.is_empty(), "agg over an empty sequence");
    s.iter().sum::<f64>() / s.len() as f64
}
/// Population standard deviation (divides by N).
fn agg_stddev(s: &[f64]) -> f64 {
    debug_assert!(!s.is_empty(), "agg over an empty sequence");
    let mean = agg_avg(s);
    let variance = s.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / s.len() as f64;
    variance.sqrt()
}

/// `min`/`max`/`avg`/`sum`/`stddev`: reduce an array of numbers to a double. A non-array
/// argument, a non-numeric element, or an empty array is Nothing.
fn function_aggregate<'i, 'j, S: SelectValue>(
    arg: Option<&TermEvaluationResult<'i, 'j, S>>,
    agg: fn(&[f64]) -> f64,
) -> TermEvaluationResult<'i, 'j, S> {
    match arg.and_then(term_number_seq) {
        Some(seq) => TermEvaluationResult::Float(agg(&seq)),
        None => TermEvaluationResult::Invalid,
    }
}

/// `first(a)`/`last(a)`/`index(a, n)`: the element at a (possibly negative) index of an
/// array. Out-of-range, non-array, or non-integer index is Nothing. Takes the argument by
/// value so the element can be moved/borrowed out with the document lifetime `'j`.
fn function_index<'i, 'j, S: SelectValue>(
    arg: Option<TermEvaluationResult<'i, 'j, S>>,
    idx: i64,
) -> TermEvaluationResult<'i, 'j, S> {
    // Map a signed index (negative counts from the end) into `0..len`. A negative result
    // fails `try_from` (-> None); the filter then bounds-checks against `len`.
    fn resolve(idx: i64, len: usize) -> Option<usize> {
        let i = if idx < 0 { idx + len as i64 } else { idx };
        usize::try_from(i).ok().filter(|&u| u < len)
    }
    match arg {
        Some(TermEvaluationResult::Value(v)) if v.as_ref().get_type() == SelectValueType::Array => {
            let Some(i) = resolve(idx, v.as_ref().len().unwrap_or(0)) else {
                return TermEvaluationResult::Invalid;
            };
            match v {
                // A borrowed array yields an element borrowed for the same `'j`.
                ValueRef::Borrowed(r) => r
                    .get_index(i)
                    .map_or(TermEvaluationResult::Invalid, TermEvaluationResult::Value),
                // An owned array must clone the element out before it is dropped.
                ValueRef::Owned(s) => s.get_index(i).map_or(TermEvaluationResult::Invalid, |e| {
                    TermEvaluationResult::Value(ValueRef::Owned(e.inner_cloned()))
                }),
            }
        }
        Some(TermEvaluationResult::Literal(l)) => match l.as_ref() {
            Value::Array(items) => match resolve(idx, items.len()) {
                Some(i) => TermEvaluationResult::Literal(Rc::new(items[i].clone())),
                None => TermEvaluationResult::Invalid,
            },
            _ => TermEvaluationResult::Invalid,
        },
        Some(TermEvaluationResult::NodeList(mut list)) => match resolve(idx, list.len()) {
            Some(i) => TermEvaluationResult::Value(list.swap_remove(i)),
            None => TermEvaluationResult::Invalid,
        },
        Some(TermEvaluationResult::Results(mut vs)) => match resolve(idx, vs.len()) {
            Some(i) => TermEvaluationResult::Literal(Rc::new(vs.swap_remove(i))),
            None => TermEvaluationResult::Invalid,
        },
        _ => TermEvaluationResult::Invalid,
    }
}

/// `obj.keys()` / `obj~`: the object's member names as a flat list of synthesized string
/// results (`Results`). A multi-match receiver yields the keys of each matched object,
/// flattened (mirroring how `append()` expands a multi-node receiver). A non-object receiver
/// is Nothing.
fn function_keys<'i, 'j, S: SelectValue>(
    arg: Option<&TermEvaluationResult<'i, 'j, S>>,
) -> TermEvaluationResult<'i, 'j, S> {
    // Append an object's member names to `out`; a non-object contributes nothing.
    fn collect_keys<V: SelectValue>(v: &V, out: &mut Vec<Value>) {
        if v.get_type() == SelectValueType::Object {
            if let Some(it) = v.keys() {
                out.extend(it.map(|k| Value::String(k.to_owned())));
            }
        }
    }
    match arg {
        Some(TermEvaluationResult::Value(v))
            if v.as_ref().get_type() == SelectValueType::Object =>
        {
            let mut out = Vec::new();
            collect_keys(v.as_ref(), &mut out);
            TermEvaluationResult::Results(out)
        }
        Some(TermEvaluationResult::Literal(l)) => match l.as_ref() {
            Value::Object(map) => TermEvaluationResult::Results(
                map.keys().map(|k| Value::String(k.clone())).collect(),
            ),
            _ => TermEvaluationResult::Invalid,
        },
        Some(TermEvaluationResult::NodeList(list)) => {
            let mut out = Vec::new();
            for node in list {
                collect_keys(node.as_ref(), &mut out);
            }
            TermEvaluationResult::Results(out)
        }
        _ => TermEvaluationResult::Invalid,
    }
}

/// `path.append(x)`: enrich the reply by appending `x` as a single element after the
/// receiver's sequence, WITHOUT modifying the document. The receiver is taken as a sequence —
/// a matched array's elements (so `$.arr.append(x)` -> `[...arr, x]`), or the matched node
/// list for a multi-result receiver (so `$.a[?...].append(x)` -> `[...matched, x]`). A single
/// non-array node is appended alongside (`[node, x]`); an absent/Nothing receiver yields just
/// `[x]`. `x` itself is appended as ONE element: a multi-value `x` (a multi-node path or a
/// synthesized list) is wrapped in an array, and a Nothing `x` makes the whole result Nothing.
/// `append(x1, x2, ...)` appends each argument in order, each as one element.
fn function_append<'i, 'j, S: SelectValue>(
    receiver: Option<TermEvaluationResult<'i, 'j, S>>,
    xs: impl Iterator<Item = TermEvaluationResult<'i, 'j, S>>,
) -> TermEvaluationResult<'i, 'j, S> {
    // The values to append, each as one `serde_json::Value`. A Nothing argument (e.g. a
    // non-matching `append($.missing)`) propagates -> the whole append is Nothing.
    let Some(to_append) = xs.map(append_operand).collect::<Option<Vec<Value>>>() else {
        return TermEvaluationResult::Invalid;
    };
    let mut out = match receiver {
        // Multiple matched nodes (e.g. a filter result): each node is one element.
        Some(TermEvaluationResult::NodeList(list)) => list
            .iter()
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
            .collect(),
        // A single matched array is appended INTO — its elements are the sequence.
        Some(TermEvaluationResult::Value(v)) if v.as_ref().get_type() == SelectValueType::Array => {
            v.as_ref().values().map_or_else(Vec::new, |it| {
                it.map(|e| serde_json::to_value(&e).unwrap_or_default())
                    .collect()
            })
        }
        Some(TermEvaluationResult::Literal(l)) => match l.as_ref() {
            Value::Array(items) => items.clone(),
            other => vec![other.clone()],
        },
        Some(TermEvaluationResult::Results(vs)) => vs,
        Some(TermEvaluationResult::Invalid) | None => Vec::new(),
        // A single non-array node / scalar: appended alongside as one element.
        Some(other) => term_to_outputs(other),
    };
    out.extend(to_append);
    TermEvaluationResult::Results(out)
}

/// One `append()` argument as the single element to append, or `None` (Nothing).
fn append_operand<S: SelectValue>(x: TermEvaluationResult<'_, '_, S>) -> Option<Value> {
    match x {
        TermEvaluationResult::Invalid => None,
        // Wrap a multi-value argument so it is appended as a single collection (consistent
        // for both a multi-node path and a synthesized `keys()`/`append()` list).
        TermEvaluationResult::NodeList(list) => Some(Value::Array(
            list.iter()
                .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
                .collect(),
        )),
        TermEvaluationResult::Results(vs) => Some(Value::Array(vs)),
        // e.g. a non-finite float argument -> Nothing.
        other => term_to_outputs(other).into_iter().next(),
    }
}
const FN_LENGTH: &str = "length";
const FN_COUNT: &str = "count";
const FN_VALUE: &str = "value";
const FN_CEILING: &str = "ceiling";
const FN_FLOOR: &str = "floor";
const FN_ABS: &str = "abs";
const FN_CONCAT: &str = "concat";
const FN_SUM: &str = "sum";
const FN_MIN: &str = "min";
const FN_MAX: &str = "max";
const FN_AVG: &str = "avg";
const FN_STDDEV: &str = "stddev";
const FN_KEYS: &str = "keys";
const FN_APPEND: &str = "append";
const FN_FIRST: &str = "first";
const FN_LAST: &str = "last";
const FN_INDEX: &str = "index";
const FN_MATCH: &str = "match";
const FN_SEARCH: &str = "search";
const FN_SUBSETOF: &str = "subsetof";
const FN_ANYOF: &str = "anyof";
const FN_NONEOF: &str = "noneof";

fn eval_function<'i, 'j, S: SelectValue>(
    name: &str,
    mut args: Vec<TermEvaluationResult<'i, 'j, S>>,
    cache: &mut RegexCache,
) -> TermEvaluationResult<'i, 'j, S> {
    // Reject the wrong number of arguments (-> Nothing) for this PR's functions, so a
    // malformed query like `ceiling(@, 9)` or `concat()` doesn't silently operate on a
    // subset of its arguments instead of failing.
    let arity_ok = match name {
        FN_CONCAT => !args.is_empty(),
        // `index` takes the receiver plus one explicit argument.
        FN_INDEX | FN_SUBSETOF | FN_ANYOF | FN_NONEOF => args.len() == 2,
        // `append` takes the receiver plus one or more values.
        FN_APPEND => args.len() >= 2,
        FN_LENGTH | FN_COUNT | FN_CEILING | FN_FLOOR | FN_ABS | FN_SUM | FN_MIN | FN_MAX
        | FN_AVG | FN_STDDEV | FN_FIRST | FN_LAST | FN_KEYS => args.len() == 1,
        _ => true,
    };
    if !arity_ok {
        return TermEvaluationResult::Invalid;
    }
    match name {
        FN_SUBSETOF => TermEvaluationResult::Bool(args[0].subset_of(&args[1])),
        FN_ANYOF => TermEvaluationResult::Bool(args[0].any_of(&args[1])),
        FN_NONEOF => TermEvaluationResult::Bool(!args[0].any_of(&args[1])),
        FN_LENGTH => args
            .first()
            .map_or(TermEvaluationResult::Invalid, function_length),
        FN_COUNT => args.first().map_or(TermEvaluationResult::Invalid, |a| {
            TermEvaluationResult::Integer(function_count(a))
        }),
        FN_VALUE if args.len() == 1 => function_value(args.pop().unwrap()),
        FN_CEILING => function_round(args.first(), f64::ceil),
        FN_FLOOR => function_round(args.first(), f64::floor),
        FN_ABS => function_abs(args.first()),
        FN_CONCAT => function_concat(&args),
        FN_SUM => function_aggregate(args.first(), agg_sum),
        FN_MIN => function_aggregate(args.first(), agg_min),
        FN_MAX => function_aggregate(args.first(), agg_max),
        FN_AVG => function_aggregate(args.first(), agg_avg),
        FN_STDDEV => function_aggregate(args.first(), agg_stddev),
        FN_KEYS => function_keys(args.first()),
        FN_APPEND => {
            let mut it = args.into_iter();
            function_append(it.next(), it)
        }
        FN_FIRST => function_index(args.into_iter().next(), 0),
        FN_LAST => function_index(args.into_iter().next(), -1),
        FN_INDEX => {
            // index(array, n) — a fractional n is truncated toward zero; a non-numeric n
            // is Nothing.
            let mut it = args.into_iter();
            let array = it.next();
            let idx = it.next().and_then(|a| match a.as_number() {
                Some(Num::Int(n)) => Some(n),
                Some(Num::Float(f)) => f64_to_i64(f.trunc()),
                _ => None,
            });
            idx.map_or(TermEvaluationResult::Invalid, |n| function_index(array, n))
        }
        FN_MATCH | FN_SEARCH => {
            let full = name == FN_MATCH;
            let s = args.first().and_then(term_as_str);
            let re = args.get(1).and_then(term_as_str);
            match (s, re) {
                (Some(s), Some(re)) => {
                    TermEvaluationResult::Bool(regex_matches(cache, re, full, s))
                }
                _ => TermEvaluationResult::Bool(false),
            }
        }
        other => {
            trace_user_data!("eval_function: unknown function {other:?}");
            TermEvaluationResult::Invalid
        }
    }
}

/// Convert a projection's evaluated `TermEvaluationResult` into the flat list of output
/// values (impl-independent `serde_json::Value`s) for the reply. A single computed value
/// yields a 1-element list (serialized as `[v]`); `Results` (from `keys()`/`~`/`append()`)
/// yields its values flat; Nothing yields the empty list.
fn term_to_outputs<'i, 'j, S: SelectValue>(term: TermEvaluationResult<'i, 'j, S>) -> Vec<Value> {
    match term {
        TermEvaluationResult::Integer(n) => vec![Value::from(n)],
        // A non-finite float (overflow / div-by-zero result) is Nothing -> empty.
        TermEvaluationResult::Float(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .into_iter()
            .collect(),
        TermEvaluationResult::Str(s) => vec![Value::from(s)],
        TermEvaluationResult::String(s) => vec![Value::from(s)],
        TermEvaluationResult::Bool(b) => vec![Value::from(b)],
        TermEvaluationResult::Null => vec![Value::Null],
        TermEvaluationResult::Literal(v) => {
            vec![Rc::try_unwrap(v).unwrap_or_else(|rc| (*rc).clone())]
        }
        // A real document node (e.g. `$.a.first()`, `value($.a)`): serialize it to a Value.
        TermEvaluationResult::Value(vref) => {
            vec![serde_json::to_value(&vref).unwrap_or(Value::Null)]
        }
        // INTENTIONAL asymmetry with `Results` below: a `NodeList` is ONE computed value that
        // happens to be a multi-node match, so it renders as a single JSON array (one output
        // element). A `Results` IS the output sequence, so it spreads. (A parenthesized path is
        // classified as a path, so a `NodeList` is rarely reached here for a projection.)
        TermEvaluationResult::NodeList(list) => vec![Value::Array(
            list.iter()
                .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
                .collect(),
        )],
        // Synthesized multi-value output (`keys()`/`~`/`append()`) is THE result list: spread
        // flat (not wrapped) — see the `NodeList` note above.
        TermEvaluationResult::Results(vs) => vs,
        // Nothing -> empty result.
        TermEvaluationResult::Invalid => vec![],
    }
}

/// Result of classifying a top-level `arith_expr`.
enum QueryClass<'i> {
    /// A plain path; the inner value is the `root` segments to walk.
    Path(Pairs<'i, Rule>),
    /// A computed projection; evaluated via `eval_projection`.
    Projection,
}

/// Recognize a bare path without treating arithmetic or computed booleans as existence tests.
fn existence_path(mut expr: Pair<'_, Rule>) -> Option<Pair<'_, Rule>> {
    loop {
        match expr.as_rule() {
            Rule::from_current | Rule::from_root => return Some(expr),
            Rule::arith_expr | Rule::arith_term | Rule::arith_factor => {
                let mut inner = expr.into_inner();
                let only = inner.next()?;
                if inner.next().is_some() {
                    return None;
                }
                expr = only;
            }
            _ => return None,
        }
    }
}

/// Classify a top-level `arith_expr`. It is a plain *path* iff it is a single bare
/// `from_root` term: no arithmetic operator, no unary sign, no method call, not a function
/// call, not parenthesized, and not `@`-rooted. Anything else is a projection. `empty` is a
/// guaranteed-empty `Pairs` (the EOI subtree) reused as the `root` for a bare `$`.
fn classify_query<'i>(expr: &Pair<'i, Rule>, empty: &Pairs<'i, Rule>) -> QueryClass<'i> {
    let mut terms = expr.clone().into_inner(); // arith_term (add/sub arith_term)*
    let Some(term) = terms.next() else {
        return QueryClass::Projection;
    };
    if terms.next().is_some() {
        return QueryClass::Projection; // a top-level + / - operator
    }
    let mut factors = term.into_inner(); // arith_factor (mul/div/rem arith_factor)*
    let Some(factor) = factors.next() else {
        return QueryClass::Projection;
    };
    if factors.next().is_some() {
        return QueryClass::Projection; // a * / % operator
    }
    let mut inner = factor.into_inner(); // unary_op? arith_primary
    let Some(prim) = inner.next() else {
        return QueryClass::Projection;
    };
    if matches!(prim.as_rule(), Rule::neg | Rule::pos) {
        return QueryClass::Projection; // unary +/-
    }
    if !inner.is_empty() {
        return QueryClass::Projection; // postfix method or terminal get-keys operator
    }
    match prim.as_rule() {
        // A lone `$` / `$.path`: walk its `root` segments (empty for a bare `$`).
        Rule::from_root => match prim.into_inner().next() {
            Some(root) => QueryClass::Path(root.into_inner()),
            None => QueryClass::Path(empty.clone()),
        },
        // A fully-parenthesized expression with no surrounding operator/sign/method reduces to
        // its inner expression: `($..x)` is the same query as `$..x`. Recurse so a wrapped lone
        // path classifies as a path — otherwise the projection serializer collapses a multi-node
        // result into one array and then wraps it again (`($..x)` -> `[[..]]` instead of `[..]`).
        Rule::arith_expr => classify_query(&prim, empty),
        // from_current (`@`), method_chain, function_call, literals.
        _ => QueryClass::Projection,
    }
}

/// Maximum bracket/paren nesting depth of `path`, ignoring brackets inside a quoted string
/// literal (a key or regex) since those are not structural.
fn max_bracket_depth(path: &str) -> usize {
    let (mut depth, mut max_depth) = (0usize, 0usize);
    let mut string_quote: Option<u8> = None; // the opening quote while inside a string literal
    let mut escaped = false; // previous byte was a `\` inside a string
    for &b in path.as_bytes() {
        match string_quote {
            // Inside a string: walk to the matching quote, honoring `\` escapes (`\"`, `\\`).
            Some(quote) => match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                _ if b == quote => string_quote = None,
                _ => {}
            },
            // Outside a string: open a literal, or count structural brackets.
            None => match b {
                b'\'' | b'"' => string_quote = Some(b),
                b'(' | b'[' => {
                    depth += 1;
                    max_depth = max_depth.max(depth);
                }
                b')' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            },
        }
    }
    max_depth
}

/// Scan a static path without pest: `$` followed by `.key`, `[n]`, `.[n]`, `['key']` or
/// `["key"]` segments, where `key` in `.key` uses the grammar's `literal` charset, a quoted
/// key holds no quote or backslash and does not start with a space, and `n` is a grammar
/// `number`. Every such path parses
/// with pest to a lone `from_root` whose `root` holds exactly these `literal` /
/// single-entry `numbers_list` / single-entry `string_list` segments, so the result is the
/// same. Anything else (whitespace, `..`, `*`, filters, ranges, unions, escapes,
/// projections, every invalid path) returns `None`, and `compile` uses pest, so its
/// results and error messages are unchanged. A rejected path allocates nothing.
fn scan_static_path(path: &str) -> Option<Vec<StaticStep<'_>>> {
    let mut count = 0;
    scan_static_steps(path, |_| count += 1)?;
    let mut steps = Vec::with_capacity(count);
    scan_static_steps(path, |step| steps.push(step))
        .expect("the counting pass accepted the same path");
    Some(steps)
}

/// The scanner of [`scan_static_path`]: calls `emit` for each segment, `None` on reject.
fn scan_static_steps<'p>(path: &'p str, mut emit: impl FnMut(StaticStep<'p>)) -> Option<()> {
    fn is_literal(b: u8) -> bool {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'`' | b'+' | b'#' | b'%' | b'$' | b'^' | b'/' | b':'
            )
    }
    let b = path.as_bytes();
    if b.first() != Some(&b'$') {
        return None;
    }
    let mut i = 1;
    while i < b.len() {
        if b[i] == b'.' {
            i += 1;
            if b.get(i) != Some(&b'[') {
                let start = i;
                while i < b.len() && is_literal(b[i]) {
                    i += 1;
                }
                if start == i {
                    return None; // `..`, `.*`, `.` at the end, ...
                }
                emit(StaticStep::Key(&path[start..i]));
                continue;
            }
        }
        if b[i] != b'[' {
            return None; // `(`, `~`, whitespace, an operator, ...
        }
        i += 1;
        match *b.get(i)? {
            q @ (b'\'' | b'"') => {
                let start = i + 1;
                let len = b[start..].iter().position(|&c| c == q)?;
                let key = &b[start..start + len];
                if key.iter().any(|&c| matches!(c, b'\'' | b'"' | b'\\')) {
                    return None; // escapes and the other quote take pest's escape rules
                }
                if key.first() == Some(&b' ') {
                    // The `string` rule is not atomic: pest skips a leading WHITESPACE
                    // after the opening quote, so `[" a"]` names the key `a`.
                    return None;
                }
                i = start + len + 1;
                emit(StaticStep::Key(&path[start..start + len]));
            }
            _ => {
                // number = "-"? ~ ASCII_NONZERO_DIGIT ~ ASCII_DIGIT* | "-"? ~ ASCII_DIGIT
                let start = i;
                if b.get(i) == Some(&b'-') {
                    i += 1;
                }
                match b.get(i)? {
                    b'0' => i += 1,
                    b'1'..=b'9' => {
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    _ => return None,
                }
                let text = &path[start..i];
                emit(StaticStep::Index {
                    text,
                    value: parse_index(text),
                });
            }
        }
        if b.get(i) != Some(&b']') {
            return None;
        }
        i += 1;
    }
    Some(())
}

/// Parse an index as i64, saturating to i64::MAX or i64::MIN on overflow (see
/// `PathCalculator::parse_index`).
fn parse_index(s: &str) -> i64 {
    s.parse::<i64>().unwrap_or_else(|_| {
        if s.starts_with('-') {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

/// Parse a slice step as usize, saturating to usize::MAX on overflow (see
/// `PathCalculator::parse_step`).
fn parse_step(s: &str) -> usize {
    s.parse::<usize>().unwrap_or(usize::MAX)
}

/// An index counted from the start (`i >= 0`) or the end (`i < 0`) of an array of `n`
/// elements, clamped to `0..=n` (see `PathCalculator::calc_abs_index`).
fn calc_abs_index(i: i64, n: usize) -> usize {
    if i >= 0 {
        (i as usize).min(n)
    } else {
        (i + n as i64).max(0) as usize
    }
}

/// Paths the compiled-path cache of one thread holds.
const PATH_CACHE_ENTRIES: usize = 64;
// `PathCache::seen_rejected` has one bit per slot of the miss ring.
const _: () = assert!(PATH_CACHE_ENTRIES <= u64::BITS as usize);
/// A longer path is compiled every time.
const PATH_CACHE_MAX_PATH_BYTES: usize = 256;
/// A path whose key plus owned form takes more heap than this is compiled every time, so
/// the cache of one thread holds at most 64 x 1,024 bytes besides its fixed tables.
const PATH_CACHE_MAX_ENTRY_BYTES: usize = 1024;

struct PathCacheEntry {
    /// `PathCache::tick` at the last hit or at the insert: the smallest is evicted.
    used: u64,
    bytes: usize,
    path: Box<str>,
    ir: Arc<PathIr>,
}

/// Counters of the calling thread's compiled-path cache (see [`path_cache_stats`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PathCacheStats {
    /// Compiles answered from the cache.
    pub hits: u64,
    /// Compiles of a non-static path that was not in the cache.
    pub misses: u64,
    /// Paths added, and paths removed to make room.
    pub inserts: u64,
    pub evictions: u64,
    /// Paths not added because they exceed the size limits.
    pub oversize: u64,
    /// Admitted paths with no owned form (a filter the lowering does not cover).
    pub rejected: u64,
    /// Paths held now, and the heap bytes of their keys and owned forms.
    pub entries: usize,
    pub bytes: usize,
}

/// The calling thread's cache of owned dynamic paths, matched by exact path bytes.
/// A miss becomes eligible for admission on its second by-value evaluation while
/// its first evaluation remains in the 64-slot ring. Compiling a query to inspect
/// its projection or its shape leaves the ring untouched. Rejected paths stay
/// ineligible while their hash remains in the ring.
///
/// The hash has fixed constants. Two paths with one hash are still told apart by their
/// bytes; at worst the second is admitted sooner.
struct PathCache {
    tick: u64,
    stats: PathCacheStats,
    /// Hashes of the last paths that missed without being admitted, oldest overwritten.
    seen: [u64; PATH_CACHE_ENTRIES],
    /// Bit `i` is set when the path of `seen[i]` was admitted and could not be cached.
    seen_rejected: u64,
    seen_next: usize,
}

/// The entries of the cache, in a thread-local of their own: this one needs a destructor,
/// which the thread registers on its first admission attempt. The slot buffers are
/// allocated only when the thread actually inserts an entry.
struct PathCacheSlots {
    /// `hashes[i]` is the hash of `slots[i].path`; scanned on every lookup.
    hashes: Vec<u64>,
    slots: Vec<PathCacheEntry>,
}

thread_local! {
    static PATH_CACHE: RefCell<PathCache> = const {
        RefCell::new(PathCache {
            tick: 0,
            stats: PathCacheStats {
                hits: 0,
                misses: 0,
                inserts: 0,
                evictions: 0,
                oversize: 0,
                rejected: 0,
                entries: 0,
                bytes: 0,
            },
            seen: [0; PATH_CACHE_ENTRIES],
            seen_rejected: 0,
            seen_next: 0,
        })
    };
    static PATH_CACHE_SLOTS: RefCell<PathCacheSlots> = const {
        RefCell::new(PathCacheSlots {
            hashes: Vec::new(),
            slots: Vec::new(),
        })
    };
}

fn path_cache_hash(path: &str) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = K ^ path.len() as u64;
    for chunk in path.as_bytes().chunks(8) {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        h = (h ^ u64::from_le_bytes(word)).wrapping_mul(K);
        h ^= h >> 29;
    }
    // Zero denotes an unused slot in the admission ring.
    h.max(1)
}

/// Run `f` on the calling thread's cache. `None` while the thread is shutting down (its
/// thread-locals are gone): the caller then compiles as if the cache were empty.
fn with_path_cache<R>(f: impl FnOnce(&mut PathCache) -> R) -> Option<R> {
    PATH_CACHE.try_with(|cache| f(&mut cache.borrow_mut())).ok()
}

/// Find an already compiled path. Merely inspecting a query must not admit it.
fn path_cache_lookup(path: &str) -> Option<Arc<PathIr>> {
    with_path_cache(|cache| {
        cache.tick += 1;
        if cache.stats.entries > 0 {
            let hash = path_cache_hash(path);
            let tick = cache.tick;
            let hit = PATH_CACHE_SLOTS
                .try_with(|table| {
                    let table = &mut *table.borrow_mut();
                    for (i, _) in table.hashes.iter().enumerate().filter(|(_, h)| **h == hash) {
                        let entry = &mut table.slots[i];
                        if *entry.path == *path {
                            entry.used = tick;
                            return Some(Arc::clone(&entry.ir));
                        }
                    }
                    None
                })
                .ok()
                .flatten();
            if let Some(ir) = hit {
                cache.stats.hits += 1;
                return Some(ir);
            }
        }
        cache.stats.misses += 1;
        None
    })
    .flatten()
}

impl PathCache {
    /// Count evaluations, so a compile used only to inspect a path cannot warm the ring.
    fn should_admit(&mut self, hash: u64) -> bool {
        if let Some(i) = self.seen.iter().position(|h| *h == hash) {
            return self.seen_rejected & (1u64 << i) == 0;
        }
        let i = self.seen_next;
        self.seen[i] = hash;
        self.seen_rejected &= !(1u64 << i);
        self.seen_next = (i + 1) % PATH_CACHE_ENTRIES;
        false
    }

    /// Skip this unsupported path while its first evaluation remains in the ring.
    fn reject(&mut self, hash: u64) {
        if let Some(i) = self.seen.iter().position(|h| *h == hash) {
            self.seen_rejected |= 1u64 << i;
        }
    }
}

/// A repeatedly evaluated path has no owned form: do not lower it
/// again on its next compiles.
fn path_cache_reject(path: &str) {
    let hash = path_cache_hash(path);
    with_path_cache(|cache| {
        cache.stats.rejected += 1;
        cache.reject(hash);
    });
}

/// Add a repeatedly evaluated path, evicting the least recently used
/// one when the cache is full.
fn path_cache_insert(path: &str, ir: &Arc<PathIr>) {
    let bytes = path.len() + ir.heap_bytes();
    let hash = path_cache_hash(path);
    with_path_cache(|cache| {
        if bytes > PATH_CACHE_MAX_ENTRY_BYTES {
            cache.stats.oversize += 1;
            cache.reject(hash);
            return;
        }
        cache.tick += 1;
        let entry = PathCacheEntry {
            used: cache.tick,
            bytes,
            path: path.into(),
            ir: Arc::clone(ir),
        };
        // `Some(bytes of the evicted entry)` once inserted; `None` during thread teardown.
        let inserted = PATH_CACHE_SLOTS.try_with(|table| {
            let table = &mut *table.borrow_mut();
            if table.slots.len() < PATH_CACHE_ENTRIES {
                if table.slots.is_empty() {
                    table.hashes.reserve_exact(PATH_CACHE_ENTRIES);
                    table.slots.reserve_exact(PATH_CACHE_ENTRIES);
                }
                table.hashes.push(hash);
                table.slots.push(entry);
                None
            } else {
                // The table is full: evict the least recently used slot (the first one
                // on a tie). A plain loop keeps the running minimum in registers; the
                // `min_by_key` fold, when it is not inlined (this runs on the cold
                // admission path), carries its accumulator through the stack and stalls
                // on a store-to-load chain, about 1,000 cycles per insert on Neoverse-V2.
                let mut lru = 0;
                let mut oldest = u64::MAX;
                for (i, entry) in table.slots.iter().enumerate() {
                    if entry.used < oldest {
                        oldest = entry.used;
                        lru = i;
                    }
                }
                let evicted = table.slots[lru].bytes;
                table.hashes[lru] = hash;
                table.slots[lru] = entry;
                Some(evicted)
            }
        });
        let Ok(evicted) = inserted else {
            return;
        };
        if let Some(evicted) = evicted {
            cache.stats.evictions += 1;
            cache.stats.entries -= 1;
            cache.stats.bytes -= evicted;
        }
        cache.stats.inserts += 1;
        cache.stats.entries += 1;
        cache.stats.bytes += bytes;
    });
}

/// Build and insert the owned form of an admitted path (see [`Query::take_admission`]).
/// `None` when the path has none or it is too large; the path is then not admitted again.
fn path_cache_admit(path: &str, root: &Pairs<'_, Rule>) -> Option<IrPath> {
    let hash = path_cache_hash(path);
    if !with_path_cache(|cache| cache.should_admit(hash))? {
        return None;
    }
    // A clone of this query may already have admitted it.
    let held = PATH_CACHE_SLOTS
        .try_with(|table| {
            let table = table.borrow();
            table
                .hashes
                .iter()
                .zip(&table.slots)
                .find(|(h, entry)| **h == hash && *entry.path == *path)
                .map(|(_, entry)| Arc::clone(&entry.ir))
        })
        .ok()
        .flatten();
    let ir = match held {
        Some(ir) => ir,
        None => {
            let Some(ir) = lower_path(root) else {
                path_cache_reject(path);
                return None;
            };
            let ir = Arc::new(ir);
            path_cache_insert(path, &ir);
            ir
        }
    };
    Some(IrPath {
        len: ir.segs.len(),
        ir,
    })
}

/// Counters and current size of the calling thread's compiled-path cache.
#[must_use]
#[allow(dead_code)] // The standalone binary does not report them.
pub fn path_cache_stats() -> PathCacheStats {
    with_path_cache(|cache| cache.stats).unwrap_or_default()
}

impl FastOperand {
    fn heap_bytes(&self) -> usize {
        match self {
            FastOperand::Current(steps) => {
                steps.capacity() * std::mem::size_of::<FastStep>()
                    + steps
                        .iter()
                        .map(|step| match step {
                            FastStep::Key(key) => key.len(),
                            FastStep::Index(_) => 0,
                        })
                        .sum::<usize>()
            }
            FastOperand::Const(FastConst::Str(s)) => s.len(),
            FastOperand::Const(_) => 0,
        }
    }
}

impl FastNode {
    fn heap_bytes(&self) -> usize {
        match self {
            FastNode::Test(test) => {
                test.lhs.heap_bytes() + test.cmp.as_ref().map_or(0, |(_, rhs)| rhs.heap_bytes())
            }
            FastNode::Group(filter) => filter.heap_bytes(),
            FastNode::Not(node) => std::mem::size_of::<FastNode>() + node.heap_bytes(),
        }
    }
}

impl FastFilter {
    fn heap_bytes(&self) -> usize {
        self.groups.capacity() * std::mem::size_of::<Vec<FastNode>>()
            + self
                .groups
                .iter()
                .map(|group| {
                    group.capacity() * std::mem::size_of::<FastNode>()
                        + group.iter().map(FastNode::heap_bytes).sum::<usize>()
                })
                .sum::<usize>()
    }
}

impl PathIr {
    /// Heap bytes this path holds (requested sizes), the `Arc` block included.
    fn heap_bytes(&self) -> usize {
        2 * std::mem::size_of::<usize>()
            + std::mem::size_of::<PathIr>()
            + self.segs.capacity() * std::mem::size_of::<IrSeg>()
            + self
                .segs
                .iter()
                .map(|seg| match seg {
                    IrSeg::FullScan | IrSeg::All | IrSeg::Range(_) => 0,
                    IrSeg::Key(key) => key.len(),
                    IrSeg::Strings(keys) => {
                        keys.capacity() * std::mem::size_of::<Box<str>>()
                            + keys.iter().map(|key| key.len()).sum::<usize>()
                    }
                    IrSeg::Indexes { first_text, values } => {
                        first_text.len() + values.capacity() * std::mem::size_of::<i64>()
                    }
                    IrSeg::Filter(filter) => filter.heap_bytes(),
                })
                .sum::<usize>()
    }
}

pub(crate) fn compile(path: &str) -> Result<Query<'_>, QueryCompilationError> {
    if let Some(steps) = scan_static_path(path) {
        return Ok(Query {
            root: QueryRoot::Static(steps),
            is_static: None,
            size: None,
            projection: None,
            admit: false,
        });
    }
    compile_dynamic_path(path)
}

/// Keep cache lookup and pest parsing out of the static scanner’s return path.
#[inline(never)]
fn compile_dynamic_path(path: &str) -> Result<Query<'_>, QueryCompilationError> {
    if path.len() > PATH_CACHE_MAX_PATH_BYTES {
        return compile_with_pest(path, false);
    }
    if let Some(ir) = path_cache_lookup(path) {
        return Ok(Query {
            root: QueryRoot::Ir(IrPath {
                len: ir.segs.len(),
                ir,
            }),
            is_static: None,
            size: None,
            projection: None,
            admit: false,
        });
    }
    compile_with_pest(path, true)
}

/// The pest route of [`compile`]. `admit` enables admission on a repeated evaluation.
pub(crate) fn compile_with_pest(
    path: &str,
    admit: bool,
) -> Result<Query<'_>, QueryCompilationError> {
    const MAX_NESTING_DEPTH: usize = 128;
    if max_bracket_depth(path) > MAX_NESTING_DEPTH {
        return Err(QueryCompilationError {
            location: 0,
            message: format!("JSONPath nesting too deep (max depth {MAX_NESTING_DEPTH})"),
        });
    }
    let query = JsonPathParser::parse(Rule::query, path);
    match query {
        Ok(mut q) => {
            let expr = q.next().ok_or_else(|| QueryCompilationError {
                location: 0,
                message: "internal: empty JSONPath parse result".to_string(),
            })?;
            // EOI follows `arith_expr`; its (empty) inner is reused as the empty `root` for
            // a bare `$` and for projection queries. A successful parse always emits EOI, so
            // a missing one is an internal invariant violation (error), never a fallback to
            // `expr`'s inner — that would wrongly store an `arith_term` as the root.
            let empty = q
                .next()
                .ok_or_else(|| QueryCompilationError {
                    location: 0,
                    message: "internal: JSONPath parse missing EOI".to_string(),
                })?
                .into_inner();
            match classify_query(&expr, &empty) {
                // Only evaluation of a path counts toward admission. Compiling it for
                // an inspection such as `is_projection` never warms the cache.
                QueryClass::Path(root) => Ok(Query {
                    root: QueryRoot::Pest(root),
                    is_static: None,
                    size: None,
                    projection: None,
                    admit,
                }),
                QueryClass::Projection => Ok(Query {
                    root: QueryRoot::Pest(empty),
                    is_static: None,
                    size: None,
                    projection: Some(expr),
                    admit: false,
                }),
            }
        }
        // pest::error::Error
        Err(e) => {
            let location = match e.location {
                pest::error::InputLocation::Pos(pos) => pos,
                pest::error::InputLocation::Span((pos, _end)) => pos,
            };
            let msg = match &e.variant {
                pest::error::ErrorVariant::ParsingError {
                    positives,
                    negatives,
                } => {
                    let p = positives.iter().join(", ");
                    let n = negatives.iter().join(", ");
                    match (p.len(), n.len()) {
                        (0, 0) => "parsing error".to_string(),
                        (_, 0) => format!("expected one of the following: {p}"),
                        (0, _) => format!("unexpected tokens found: {n}"),
                        (_, _) => format!(
                            "expected one of the following: {p}, unexpected tokens found: {n}"
                        ),
                    }
                }
                pest::error::ErrorVariant::CustomError { message } => message.clone(),
            };

            let message = format!("Error at position {}: {}", location, msg);
            Err(QueryCompilationError { location, message })
        }
    }
}

pub trait UserPathTracker {
    fn add_str(&mut self, s: &str);
    fn add_index(&mut self, i: usize);
    fn to_string_path(self) -> Vec<String>;
}

pub trait UserPathTrackerGenerator {
    type PT: UserPathTracker;
    fn generate(&self) -> Self::PT;
}

/* Dummy path tracker, indicating that there is no need to track results paths. */
pub struct DummyTracker;

impl UserPathTracker for DummyTracker {
    fn add_str(&mut self, _s: &str) {}
    fn add_index(&mut self, _i: usize) {}
    fn to_string_path(self) -> Vec<String> {
        Vec::new()
    }
}

/* A dummy path tracker generator, indicating that there is no need to track results paths. */
pub struct DummyTrackerGenerator;

impl UserPathTrackerGenerator for DummyTrackerGenerator {
    type PT = DummyTracker;
    fn generate(&self) -> Self::PT {
        DummyTracker
    }
}

#[allow(dead_code)]
#[derive(Debug, PartialEq, Eq)]
pub enum PTrackerElement {
    Key(String),
    Index(usize),
}

#[allow(dead_code)]
/* An actual representation of a path that the user gets as a result. */
#[derive(Debug, PartialEq, Eq)]
pub struct PTracker {
    pub elements: Vec<PTrackerElement>,
}

impl UserPathTracker for PTracker {
    fn add_str(&mut self, s: &str) {
        self.elements.push(PTrackerElement::Key(s.to_string()));
    }

    fn add_index(&mut self, i: usize) {
        self.elements.push(PTrackerElement::Index(i));
    }

    fn to_string_path(self) -> Vec<String> {
        self.elements
            .into_iter()
            .map(|e| match e {
                PTrackerElement::Key(s) => s,
                PTrackerElement::Index(i) => i.to_string(),
            })
            .collect()
    }
}

#[allow(dead_code)]
/* Used to generate paths trackers. */
pub struct PTrackerGenerator;

impl UserPathTrackerGenerator for PTrackerGenerator {
    type PT = PTracker;
    fn generate(&self) -> Self::PT {
        PTracker {
            elements: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
enum PathTrackerElement<'i> {
    Index(usize),
    Key(Cow<'i, str>),
    Root,
}

/* Struct that used to track paths of query results.
 * This struct is used to hold the path that lead to the
 * current location (when calculating the json path).
 * Once we have a match we can run (in a reverse order)
 * on the path tracker and add the path to the result as
 * a PTracker object. */
#[derive(Clone, Debug)]
struct PathTracker<'i, 'j> {
    parent: Option<&'j PathTracker<'i, 'j>>,
    element: PathTrackerElement<'i>,
}

const fn create_empty_tracker<'i, 'j>() -> PathTracker<'i, 'j> {
    PathTracker {
        parent: None,
        element: PathTrackerElement::Root,
    }
}

fn create_str_tracker<'i, 'j>(
    s: Cow<'i, str>,
    parent: &'j PathTracker<'i, 'j>,
) -> PathTracker<'i, 'j> {
    PathTracker {
        parent: Some(parent),
        element: PathTrackerElement::Key(s),
    }
}

const fn create_index_tracker<'i, 'j>(
    index: usize,
    parent: &'j PathTracker<'i, 'j>,
) -> PathTracker<'i, 'j> {
    PathTracker {
        parent: Some(parent),
        element: PathTrackerElement::Index(index),
    }
}

/* Enum for filter results */
#[derive(Debug, Clone)]
enum TermEvaluationResult<'i, 'j, S: SelectValue> {
    Integer(i64),
    Float(f64),
    Str(&'i str),
    String(String),
    Value(ValueRef<'j, S>),
    /// An array/object literal operand, e.g. `[1,2]` or `{"a":1}` in `?@==[1,2]`.
    Literal(Rc<Value>),
    Bool(bool),
    Null,
    /// Multiple results from a non-singular query (e.g. `@.*`, `@..key`).
    /// Per RFC 9535, comparisons succeed if ANY element satisfies the condition.
    NodeList(Vec<ValueRef<'j, S>>),
    /// A flat list of synthesized, impl-independent output values produced by the
    /// projection-only `keys()`/`~` and `append()` operators.
    Results(Vec<Value>),
    Invalid,
}

enum CmpResult {
    Ord(Ordering),
    NotComparable,
}

impl<'i, 'j, S: SelectValue> TermEvaluationResult<'i, 'j, S> {
    /// The value of a `decimal` literal: an integer when it fits in i64, else a float.
    fn parse_decimal(s: &str) -> Self {
        if let Ok(i) = s.parse::<i64>() {
            TermEvaluationResult::Integer(i)
        } else if let Ok(f) = s.parse::<f64>() {
            TermEvaluationResult::Float(f)
        } else {
            TermEvaluationResult::Invalid
        }
    }

    fn cmp(&self, s: &Self) -> CmpResult {
        match (self, s) {
            (TermEvaluationResult::Integer(n1), TermEvaluationResult::Integer(n2)) => {
                CmpResult::Ord(n1.cmp(n2))
            }
            (TermEvaluationResult::Float(_), TermEvaluationResult::Integer(n2)) => {
                self.cmp(&TermEvaluationResult::Float(*n2 as f64))
            }
            (TermEvaluationResult::Integer(n1), TermEvaluationResult::Float(_)) => {
                TermEvaluationResult::Float(*n1 as f64).cmp(s)
            }
            (TermEvaluationResult::Float(f1), TermEvaluationResult::Float(f2)) => {
                if *f1 > *f2 {
                    CmpResult::Ord(Ordering::Greater)
                } else if *f1 < *f2 {
                    CmpResult::Ord(Ordering::Less)
                } else {
                    CmpResult::Ord(Ordering::Equal)
                }
            }
            (TermEvaluationResult::Str(s1), TermEvaluationResult::Str(s2)) => {
                CmpResult::Ord(s1.cmp(s2))
            }
            (TermEvaluationResult::Str(s1), TermEvaluationResult::String(s2)) => {
                CmpResult::Ord((*s1).cmp(s2))
            }
            (TermEvaluationResult::String(s1), TermEvaluationResult::Str(s2)) => {
                CmpResult::Ord((s1[..]).cmp(s2))
            }
            (TermEvaluationResult::String(s1), TermEvaluationResult::String(s2)) => {
                CmpResult::Ord(s1.cmp(s2))
            }
            (TermEvaluationResult::Bool(b1), TermEvaluationResult::Bool(b2)) => {
                CmpResult::Ord(b1.cmp(b2))
            }
            (TermEvaluationResult::Null, TermEvaluationResult::Null) => {
                CmpResult::Ord(Ordering::Equal)
            }
            (TermEvaluationResult::Value(v), _) => match v.get_type() {
                SelectValueType::Long => v
                    .get_long()
                    .map(|n| TermEvaluationResult::Integer(n).cmp(s))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::Double => v
                    .get_double()
                    .map(|f| TermEvaluationResult::Float(f).cmp(s))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::String => v
                    .as_str()
                    .map(|st| TermEvaluationResult::Str(st).cmp(s))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::Bool => v
                    .get_bool()
                    .map(|b| TermEvaluationResult::Bool(b).cmp(s))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::Null => TermEvaluationResult::Null.cmp(s),
                _ => CmpResult::NotComparable,
            },
            (_, TermEvaluationResult::Value(v)) => match v.get_type() {
                SelectValueType::Long => v
                    .get_long()
                    .map(|n| self.cmp(&TermEvaluationResult::Integer(n)))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::Double => v
                    .get_double()
                    .map(|f| self.cmp(&TermEvaluationResult::Float(f)))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::String => v
                    .as_str()
                    .map(|st| self.cmp(&TermEvaluationResult::Str(st)))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::Bool => v
                    .get_bool()
                    .map(|b| self.cmp(&TermEvaluationResult::Bool(b)))
                    .unwrap_or(CmpResult::NotComparable),
                SelectValueType::Null => self.cmp(&TermEvaluationResult::Null),
                _ => CmpResult::NotComparable,
            },
            (_, _) => CmpResult::NotComparable,
        }
    }
    fn ord_cmp_matches(&self, s: &Self, pred: fn(Ordering) -> bool) -> bool {
        match (self, s) {
            (TermEvaluationResult::NodeList(list), _) => list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).ord_cmp_matches(s, pred)),
            (_, TermEvaluationResult::NodeList(list)) => list
                .iter()
                .any(|v| self.ord_cmp_matches(&TermEvaluationResult::Value(v.clone()), pred)),
            (TermEvaluationResult::Results(vs), _) => vs
                .iter()
                .any(|v| literal_value_term(v).ord_cmp_matches(s, pred)),
            (_, TermEvaluationResult::Results(vs)) => vs
                .iter()
                .any(|v| self.ord_cmp_matches(&literal_value_term(v), pred)),
            _ => match self.cmp(s) {
                CmpResult::Ord(o) => pred(o),
                CmpResult::NotComparable => false,
            },
        }
    }

    fn gt(&self, s: &Self) -> bool {
        self.ord_cmp_matches(s, Ordering::is_gt)
    }

    fn ge(&self, s: &Self) -> bool {
        self.ord_cmp_matches(s, Ordering::is_ge)
    }

    fn lt(&self, s: &Self) -> bool {
        self.ord_cmp_matches(s, Ordering::is_lt)
    }

    fn le(&self, s: &Self) -> bool {
        self.ord_cmp_matches(s, Ordering::is_le)
    }

    fn eq(&self, s: &Self) -> bool {
        match (self, s) {
            (TermEvaluationResult::NodeList(list), _) => list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).eq(s)),
            (_, TermEvaluationResult::NodeList(list)) => list
                .iter()
                .any(|v| self.eq(&TermEvaluationResult::Value(v.clone()))),
            // A synthesized list (`keys()`/`~`/`append()`) compares any-of, like `NodeList`.
            (TermEvaluationResult::Results(vs), _) => {
                vs.iter().any(|v| literal_value_term(v).eq(s))
            }
            (_, TermEvaluationResult::Results(vs)) => {
                vs.iter().any(|v| self.eq(&literal_value_term(v)))
            }
            (TermEvaluationResult::Value(v1), TermEvaluationResult::Value(v2)) => v1 == v2,
            // Structured literal operands deep-compare against the document value
            // (any `SelectValue`) via the cross-type `is_equal`. Like the existing
            // `Value == Value` path above, this is type-strict for numbers: nested
            // integers do not match doubles (e.g. `@ == [1]` does not match `[1.0]`),
            // unlike scalar `==` / `in` which coerce. Kept consistent with `is_equal`.
            (TermEvaluationResult::Value(v), TermEvaluationResult::Literal(l)) => {
                is_equal(v.as_ref(), l.as_ref())
            }
            (TermEvaluationResult::Literal(l), TermEvaluationResult::Value(v)) => {
                is_equal(l.as_ref(), v.as_ref())
            }
            (TermEvaluationResult::Literal(l1), TermEvaluationResult::Literal(l2)) => {
                is_equal(l1.as_ref(), l2.as_ref())
            }
            (_, _) => match self.cmp(s) {
                CmpResult::Ord(o) => o.is_eq(),
                CmpResult::NotComparable => false,
            },
        }
    }

    fn ne(&self, s: &Self) -> bool {
        !self.eq(s)
    }

    /// Numeric view of this term (integer or double), `None` if not a number.
    fn as_number(&self) -> Option<Num> {
        match self {
            TermEvaluationResult::Integer(n) => Some(Num::Int(*n)),
            TermEvaluationResult::Float(f) => Some(Num::Float(*f)),
            TermEvaluationResult::Value(v) => value_as_number(v.as_ref()),
            TermEvaluationResult::Literal(l) => value_as_number(l.as_ref()),
            TermEvaluationResult::Str(_)
            | TermEvaluationResult::String(_)
            | TermEvaluationResult::Bool(_)
            | TermEvaluationResult::Null
            | TermEvaluationResult::NodeList(_)
            | TermEvaluationResult::Results(_)
            | TermEvaluationResult::Invalid => None,
        }
    }

    /// Equality between this term and an arbitrary `SelectValue`, used by membership
    /// (`in`/`nin`). Numbers coerce across integer/float (matching `==`); strings,
    /// booleans, null and structured values use deep (`is_equal`) equality.
    fn equals_value<V: SelectValue>(&self, other: &V) -> bool {
        // Numbers compare by value (int/float coerce), matching `==`.
        if let (Some(a), Some(b)) = (self.as_number(), value_as_number(other)) {
            return numbers_equal(a, b);
        }
        match self {
            TermEvaluationResult::Value(v) => is_equal(v.as_ref(), other),
            TermEvaluationResult::Literal(l) => is_equal(l.as_ref(), other),
            TermEvaluationResult::NodeList(list) => {
                list.iter().any(|v| is_equal(v.as_ref(), other))
            }
            TermEvaluationResult::Str(s) => other.as_str() == Some(*s),
            TermEvaluationResult::String(s) => other.as_str() == Some(s.as_str()),
            TermEvaluationResult::Bool(b) => other.get_bool() == Some(*b),
            TermEvaluationResult::Null => other.get_type() == SelectValueType::Null,
            // self is numeric but `other` is not a number -> not equal
            TermEvaluationResult::Integer(_) | TermEvaluationResult::Float(_) => false,
            TermEvaluationResult::Results(_) | TermEvaluationResult::Invalid => false,
        }
    }

    /// Membership: true if `self` deep-equals any element of `arr`. `arr` must be an
    /// array value, an array literal, or a nodelist; anything else yields false.
    fn member_of(&self, arr: &Self) -> bool {
        match arr {
            TermEvaluationResult::Value(v) if v.as_ref().get_type() == SelectValueType::Array => v
                .as_ref()
                .values()
                .is_some_and(|mut it| it.any(|e| self.equals_value(e.as_ref()))),
            TermEvaluationResult::Literal(l) => match l.as_ref() {
                Value::Array(items) => items.iter().any(|it| self.equals_value(it)),
                _ => false,
            },
            TermEvaluationResult::NodeList(list) => {
                list.iter().any(|v| self.equals_value(v.as_ref()))
            }
            TermEvaluationResult::Results(vs) => vs.iter().any(|v| self.equals_value(v)),
            TermEvaluationResult::Value(_)
            | TermEvaluationResult::Integer(_)
            | TermEvaluationResult::Float(_)
            | TermEvaluationResult::Str(_)
            | TermEvaluationResult::String(_)
            | TermEvaluationResult::Bool(_)
            | TermEvaluationResult::Null
            | TermEvaluationResult::Invalid => false,
        }
    }

    /// Set relation between two arrays (`subsetof`/`anyof`/`noneof`). Folds
    /// `value_in_array(element, rhs)` over the elements of the array-shaped `self`:
    /// `require_all` ⇒ every element must be in `rhs` (empty `self` ⇒ true);
    /// otherwise ⇒ any element is in `rhs` (empty `self` ⇒ false). A non-array `self`
    /// yields false (so `subsetof`/`anyof` are false and `noneof` is true).
    ///
    /// A multi-result (nodelist) left operand is handled any-of per node, matching
    /// `==`/`<`/`in`: the relation holds if any single matched node — itself array-shaped
    /// — satisfies it. (Without this, the nodelist itself would be taken as the left array
    /// and its nodes as elements, so array-valued nodes would never match.)
    fn set_relate(&self, rhs: &Self, require_all: bool) -> bool {
        if let TermEvaluationResult::NodeList(list) = self {
            return list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).set_relate(rhs, require_all));
        }
        fn combine(require_all: bool, mut it: impl Iterator<Item = bool>) -> bool {
            if require_all {
                it.all(|m| m)
            } else {
                it.any(|m| m)
            }
        }
        match self {
            TermEvaluationResult::Value(v) if v.as_ref().get_type() == SelectValueType::Array => {
                v.as_ref().values().is_some_and(|it| {
                    combine(require_all, it.map(|e| value_in_array(e.as_ref(), rhs)))
                })
            }
            TermEvaluationResult::Literal(l) => match l.as_ref() {
                Value::Array(items) => {
                    combine(require_all, items.iter().map(|e| value_in_array(e, rhs)))
                }
                _ => false,
            },
            TermEvaluationResult::NodeList(list) => list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).set_relate(rhs, require_all)),
            // A synthesized list (`keys()`/`~`/`append()`) is the left array directly — its
            // values are the elements (e.g. `$.obj.keys() anyof ["id","name"]`).
            TermEvaluationResult::Results(vs) => {
                combine(require_all, vs.iter().map(|v| value_in_array(v, rhs)))
            }
            _ => false,
        }
    }

    /// `arr1 subsetof arr2`: every element of `self` is a member of `rhs`.
    fn subset_of(&self, rhs: &Self) -> bool {
        self.set_relate(rhs, true)
    }

    /// `arr1 anyof arr2`: `self` and `rhs` have a non-empty intersection.
    fn any_of(&self, rhs: &Self) -> bool {
        self.set_relate(rhs, false)
    }

    /// Length of `self` as a sized sequence — array element count, object member count,
    /// or string char count. `None` for anything else (numbers, bools, null). Used by the
    /// `sizeof`/`empty` operators; a multi-result (nodelist) left operand is handled
    /// any-of by the callers, so it never reaches here.
    fn seq_length(&self) -> Option<usize> {
        fn arr_or_str_len<V: SelectValue>(v: &V) -> Option<usize> {
            match v.get_type() {
                SelectValueType::String => v.as_str().map(|s| s.chars().count()),
                SelectValueType::Array | SelectValueType::Object => v.len(),
                _ => None,
            }
        }
        match self {
            TermEvaluationResult::Str(s) => Some(s.chars().count()),
            TermEvaluationResult::String(s) => Some(s.chars().count()),
            TermEvaluationResult::Value(v) => arr_or_str_len(v.as_ref()),
            TermEvaluationResult::Literal(l) => arr_or_str_len(l.as_ref()),
            TermEvaluationResult::Results(vs) => Some(vs.len()),
            _ => None,
        }
    }

    /// Boolean view of this term, `None` if not a boolean.
    fn as_bool(&self) -> Option<bool> {
        match self {
            TermEvaluationResult::Bool(b) => Some(*b),
            TermEvaluationResult::Literal(l) => match l.as_ref() {
                Value::Bool(b) => Some(*b),
                _ => None,
            },
            TermEvaluationResult::Value(v) if v.as_ref().get_type() == SelectValueType::Bool => {
                v.as_ref().get_bool()
            }
            _ => None,
        }
    }

    /// `left sizeof right`: true if `self` is an array/object/string whose length
    /// (element/member/char count) equals the integer value of `right` (a fractional
    /// `right` is truncated toward zero). A non-numeric `right` or non-array/object/string
    /// `self` yields false.
    fn size_of(&self, rhs: &Self) -> bool {
        // Any-of over a multi-result left operand, matching `==`/`<`/`in`.
        if let TermEvaluationResult::NodeList(list) = self {
            return list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).size_of(rhs));
        }
        // Any-of over a multi-result right operand (the size target), likewise.
        if let TermEvaluationResult::NodeList(list) = rhs {
            return list
                .iter()
                .any(|v| self.size_of(&TermEvaluationResult::Value(v.clone())));
        }
        let target: i64 = match rhs.as_number() {
            Some(Num::Int(n)) => n,
            Some(Num::Float(f)) => match f64_to_i64(f.trunc()) {
                Some(n) => n,
                None => return false,
            },
            None => return false,
        };
        target >= 0 && self.seq_length().is_some_and(|len| len as i64 == target)
    }

    /// `left empty right`: `right` is a boolean — `true` matches an empty array/object/
    /// string, `false` a non-empty one. A non-boolean `right` or non-array/object/string
    /// `self` yields false.
    fn empty_check(&self, rhs: &Self) -> bool {
        // Any-of over a multi-result left operand, matching `==`/`<`/`in`.
        if let TermEvaluationResult::NodeList(list) = self {
            return list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).empty_check(rhs));
        }
        // Any-of over a multi-result right operand (the boolean), likewise.
        if let TermEvaluationResult::NodeList(list) = rhs {
            return list
                .iter()
                .any(|v| self.empty_check(&TermEvaluationResult::Value(v.clone())));
        }
        let (Some(len), Some(want_empty)) = (self.seq_length(), rhs.as_bool()) else {
            return false;
        };
        (len == 0) == want_empty
    }

    fn re_is_match(cache: &mut RegexCache, regex: &str, s: &str) -> bool {
        // Substring match, shared (and cached) with `search()`.
        regex_matches(cache, regex, false, s)
    }

    fn re_match(&self, s: &Self, cache: &mut RegexCache) -> bool {
        // Both operands must be strings. `term_as_str` normalizes every string-shaped term
        // (document string, `Str`/`String` literal, single-string nodelist), so a computed
        // pattern such as `@.s =~ concat(@.a, @.b)` matches like a literal one.
        match (term_as_str(self), term_as_str(s)) {
            (Some(subject), Some(regex)) => Self::re_is_match(cache, regex, subject),
            _ => false,
        }
    }

    fn re(&self, s: &Self, cache: &mut RegexCache) -> bool {
        match (self, s) {
            (TermEvaluationResult::NodeList(list), _) => list
                .iter()
                .any(|v| TermEvaluationResult::Value(v.clone()).re(s, cache)),
            (_, TermEvaluationResult::NodeList(list)) => list
                .iter()
                .any(|v| self.re(&TermEvaluationResult::Value(v.clone()), cache)),
            _ => self.re_match(s, cache),
        }
    }
}

/// Recognize common interpreter-only syntax before constructing any operands: root
/// references, function calls, word operators, wildcards, lists and recursive descent.
/// Skip quoted strings. A conservative match in an unquoted field name also uses
/// the interpreter; unrecognized syntax is still checked by the structural lowering.
fn filter_needs_interpreter(text: &str) -> bool {
    let bytes = text.as_bytes();
    // The last byte before `i` outside quotes and spaces.
    let mut prev = b' ';
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'$' | b'~' | b',' | b'*' | b'{' => return true,
            b'.' if prev == b'.' => return true,
            // A word between two operands (in, anyof, sizeof, etc.). A number,
            // quoted member or scalar on either side keeps its normal handling.
            b'a'..=b'z'
                if i > 0
                    && bytes[i - 1].is_ascii_whitespace()
                    && (prev.is_ascii_alphanumeric()
                        || matches!(prev, b']' | b')' | b'"' | b'\'')) =>
            {
                return true;
            }
            b'(' if prev.is_ascii_alphanumeric() || prev == b'_' => return true,
            b'"' | b'\'' => {
                // Jump to the closing quote: the next one not escaped by an odd run of
                // backslashes. An unclosed quote cannot parse, so it cannot occur here.
                let mut end = i + 1;
                while let Some(at) = text[end..].find(b as char) {
                    end += at;
                    let escapes = bytes[i + 1..end]
                        .iter()
                        .rev()
                        .take_while(|&&c| c == b'\\')
                        .count();
                    if escapes % 2 == 0 {
                        break;
                    }
                    end += 1;
                }
                i = end;
            }
            _ => {}
        }
        if b != b' ' {
            prev = b;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
thread_local! { static CACHED_FILTER_LOWERING_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Deepest `!` / parenthesis nesting admitted into a cached filter (see `lower_filter_at`).
const MAX_LOWERED_DEPTH: usize = 16;

/// Comparison operators evaluated by the filter fast path (see [`FastFilter`]).
#[derive(Clone, Copy, Debug)]
enum FastCmp {
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
    Ne,
}

/// One step of a singular `@` query: an object key (`.k`, `['k']`) or an array index (`[n]`).
#[derive(Debug)]
enum FastStep {
    Key(Box<str>),
    Index(i64),
}

/// A scalar literal of a lowered filter, converted once (see `lower_filter_operand`).
#[derive(Debug)]
enum FastConst {
    Integer(i64),
    Float(f64),
    Str(Box<str>),
    Bool(bool),
    Null,
    Invalid,
}

impl FastConst {
    /// The parser supplies a decimal and an optional unary sign separately.
    /// Share the interpreter's conversion, including integer overflow to float.
    fn decimal(text: &str, sign: Option<Rule>) -> Self {
        let value = TermEvaluationResult::<Value>::parse_decimal(text);
        let value = match sign {
            Some(sign) => arith_unary(sign, value),
            None => value,
        };
        match value {
            TermEvaluationResult::Integer(i) => Self::Integer(i),
            TermEvaluationResult::Float(f) => Self::Float(f),
            _ => Self::Invalid,
        }
    }

    /// The literal as the interpreter's `evaluate_single_term` yields it. A string is a
    /// borrowed `Str` whether or not it had escapes; `Str` and `String` compare alike.
    fn term<'a, 'j, S: SelectValue>(&'a self) -> TermEvaluationResult<'a, 'j, S> {
        match self {
            FastConst::Integer(i) => TermEvaluationResult::Integer(*i),
            FastConst::Float(f) => TermEvaluationResult::Float(*f),
            FastConst::Str(s) => TermEvaluationResult::Str(s),
            FastConst::Bool(b) => TermEvaluationResult::Bool(*b),
            FastConst::Null => TermEvaluationResult::Null,
            FastConst::Invalid => TermEvaluationResult::Invalid,
        }
    }
}

/// A filter operand the fast path evaluates without the interpreter.
#[derive(Debug)]
enum FastOperand {
    /// `@` followed by zero or more single-key / single-index steps.
    Current(Vec<FastStep>),
    /// A scalar literal (number, string, bool, null).
    Const(FastConst),
}

/// A lowered `single_filter`: `lhs` alone is an existence test, `lhs op rhs` is a
/// comparison.
#[derive(Debug)]
struct FastTest {
    lhs: FastOperand,
    cmp: Option<(FastCmp, FastOperand)>,
}

/// One operand of `&&` / `||` in a lowered filter.
#[derive(Debug)]
enum FastNode {
    Test(FastTest),
    /// A parenthesized filter, `(...)`.
    Group(FastFilter),
    /// `!` applied to a test or a parenthesized filter.
    Not(Box<FastNode>),
}

/// A filter whose tests compare singular `@` queries and scalar literals, joined by
/// `&&`, `||`, `!` and parentheses, in owned form ("lowered"): evaluating a candidate
/// walks no parse pairs, builds no sub-query context and re-parses no literal. It is
/// built once per path when the whole path has an owned form ([`PathIr`]), otherwise once
/// per filtered container. Anything else (`$`, functions, arithmetic, methods, regex, set
/// operators, array/object literals, non-singular `@` queries) is not lowered and the
/// whole filter runs through the interpreter unchanged.
/// `groups` is the filter in disjunctive form: OR over groups, AND within a group,
/// which is exactly the AND-before-OR precedence of `evaluate_filter`.
#[derive(Debug)]
struct FastFilter {
    groups: Vec<Vec<FastNode>>,
}

/// Lower one filter operand (an `arith_expr`) when it is a bare `@` query made of single
/// keys / single indexes, or a scalar literal. The literal is converted exactly as
/// `evaluate_single_term` converts it. `None` keeps the filter on the interpreter.
fn lower_filter_operand(expr: Pair<'_, Rule>) -> Option<FastOperand> {
    // arith_expr -> one arith_term -> one arith_factor -> one primary: no arithmetic
    // operator, method / `~` suffix, or parentheses. Numeric literals may carry a sign.
    let mut terms = expr.into_inner();
    let term = terms.next()?;
    if terms.next().is_some() {
        return None;
    }
    let mut factors = term.into_inner();
    let factor = factors.next()?;
    if factors.next().is_some() {
        return None;
    }
    let mut prims = factor.into_inner();
    let prim = prims.next()?;
    if let Some(operand) = prims.next() {
        return (matches!(prim.as_rule(), Rule::neg | Rule::pos)
            && operand.as_rule() == Rule::decimal
            && prims.next().is_none())
        .then(|| FastOperand::Const(FastConst::decimal(operand.as_str(), Some(prim.as_rule()))));
    }
    match prim.as_rule() {
        Rule::from_current => {
            let mut steps = Vec::new();
            if let Some(root) = prim.into_inner().next() {
                let segs = root.into_inner();
                steps.reserve_exact(segs.clone().count());
                for seg in segs {
                    let step = match seg.as_rule() {
                        Rule::literal => FastStep::Key(seg.as_str().into()),
                        Rule::string_list => {
                            let mut names = seg.into_inner();
                            let name = names.next()?;
                            if names.next().is_some() {
                                return None;
                            }
                            FastStep::Key(unescape_string_value(name).into())
                        }
                        Rule::numbers_list => {
                            let mut indexes = seg.into_inner();
                            let index = indexes.next()?;
                            if indexes.next().is_some() {
                                return None;
                            }
                            FastStep::Index(parse_index(index.as_str()))
                        }
                        // `..`, `*`, ranges and nested filters are not singular.
                        _ => return None,
                    };
                    steps.push(step);
                }
            }
            Some(FastOperand::Current(steps))
        }
        Rule::decimal => Some(FastOperand::Const(FastConst::decimal(prim.as_str(), None))),
        Rule::boolean_true => Some(FastOperand::Const(FastConst::Bool(true))),
        Rule::boolean_false => Some(FastOperand::Const(FastConst::Bool(false))),
        Rule::null => Some(FastOperand::Const(FastConst::Null)),
        Rule::string_value | Rule::string_value_escape_1 | Rule::string_value_escape_2 => Some(
            FastOperand::Const(FastConst::Str(unescape_string_value(prim).into())),
        ),
        // `$` operands, functions, array/object literals: interpreter.
        _ => None,
    }
}

/// Lower a `single_filter`: a comparison with one of `> >= < <= == !=` between two
/// lowerable operands, or an existence test on a lowerable `@` query.
fn lower_single_filter(single: Pair<'_, Rule>) -> Option<FastTest> {
    let mut inner = single.into_inner();
    let left = inner.next()?;
    let Some(op) = inner.next() else {
        // A bare literal used as a test keeps the interpreter's truthiness rules.
        let lhs = lower_filter_operand(left)?;
        return matches!(lhs, FastOperand::Current(_)).then_some(FastTest { lhs, cmp: None });
    };
    let cmp = match op.as_rule() {
        Rule::gt => FastCmp::Gt,
        Rule::ge => FastCmp::Ge,
        Rule::lt => FastCmp::Lt,
        Rule::le => FastCmp::Le,
        Rule::eq => FastCmp::Eq,
        Rule::ne => FastCmp::Ne,
        _ => return None,
    };
    let lhs = lower_filter_operand(left)?;
    let rhs = lower_filter_operand(inner.next()?)?;
    Some(FastTest {
        lhs,
        cmp: Some((cmp, rhs)),
    })
}

/// Lower one operand of `&&` / `||` (see `evaluate_filter_operand`).
fn lower_filter_node(part: Pair<'_, Rule>, depth: usize) -> Option<FastNode> {
    if depth > MAX_LOWERED_DEPTH {
        return None;
    }
    match part.as_rule() {
        Rule::single_filter => Some(FastNode::Test(lower_single_filter(part)?)),
        Rule::filter => {
            let mut filter = lower_filter_at(&part, depth + 1)?;
            // `(test)` is the test: no group around a single operand.
            if let [group] = filter.groups.as_mut_slice() {
                if group.len() == 1 {
                    return group.pop();
                }
            }
            Some(FastNode::Group(filter))
        }
        Rule::negation => Some(FastNode::Not(Box::new(lower_filter_node(
            part.into_inner().next()?,
            depth + 1,
        )?))),
        _ => None,
    }
}

/// Lower a whole `filter`. `None` if any part needs the interpreter.
fn lower_filter(filter: &Pair<'_, Rule>) -> Option<FastFilter> {
    #[cfg(test)]
    CACHED_FILTER_LOWERING_CALLS.with(|calls| calls.set(calls.get() + 1));
    if filter_needs_interpreter(filter.as_str()) {
        return None;
    }
    lower_filter_at(filter, 0)
}

/// Stop lowering nested negations and groups before they add deep recursion to the fast path.
fn lower_filter_at(filter: &Pair<'_, Rule>, depth: usize) -> Option<FastFilter> {
    // Most filters are one test: start both vectors at one element.
    let mut groups: Vec<Vec<FastNode>> = Vec::with_capacity(1);
    let mut group = Vec::with_capacity(1);
    for part in filter.clone().into_inner() {
        match part.as_rule() {
            Rule::and => {}
            Rule::or => groups.push(std::mem::replace(&mut group, Vec::with_capacity(1))),
            _ => group.push(lower_filter_node(part, depth)?),
        }
    }
    groups.push(group);
    if groups.iter().any(Vec::is_empty) {
        return None;
    }
    Some(FastFilter { groups })
}

/// Lower a slice to the bounds `calc_range` computes from it.
fn lower_range(range: Pair<'_, Rule>) -> Option<IrRange> {
    let spec = range.into_inner().next()?;
    let rule = spec.as_rule();
    let mut it = spec.into_inner();
    let (start, end) = match rule {
        Rule::right_range => (None, Some(parse_index(it.next()?.as_str()))),
        Rule::all_range => (None, None),
        Rule::left_range => (Some(parse_index(it.next()?.as_str())), None),
        Rule::full_range => {
            let start = parse_index(it.next()?.as_str());
            (Some(start), Some(parse_index(it.next()?.as_str())))
        }
        _ => return None,
    };
    let step = it.next().map_or(1, |s| parse_step(s.as_str()));
    Some(IrRange { start, end, step })
}

/// Lower the segments of a compiled path to their owned form, one segment for one pest
/// `root` child. `None` when a filter needs the interpreter (or a segment is not one the
/// interpreter handles): the path then keeps its pest tree.
fn lower_path(root: &Pairs<'_, Rule>) -> Option<PathIr> {
    let mut segs = Vec::with_capacity(root.clone().count());
    for seg in root.clone() {
        segs.push(match seg.as_rule() {
            Rule::full_scan => IrSeg::FullScan,
            Rule::all => IrSeg::All,
            Rule::literal => IrSeg::Key(seg.as_str().into()),
            Rule::string_list => IrSeg::Strings(
                seg.into_inner()
                    .map(|name| unescape_string_value(name).into())
                    .collect(),
            ),
            Rule::numbers_list => {
                let mut indexes = seg.into_inner();
                let first_text: Box<str> = indexes.next()?.as_str().into();
                let mut values = vec![parse_index(&first_text)];
                values.extend(indexes.map(|index| parse_index(index.as_str())));
                IrSeg::Indexes { first_text, values }
            }
            Rule::numbers_range => IrSeg::Range(lower_range(seg)?),
            Rule::filter => IrSeg::Filter(lower_filter(&seg)?),
            _ => return None,
        });
    }
    Some(PathIr { segs })
}

/// Resolve a singular `@` query against a candidate with direct key / index lookups.
/// Mirrors `calc_literal`, `calc_strings` and `calc_indexes` for a single name/index.
fn fast_resolve<'j, S: SelectValue>(
    steps: &[FastStep],
    json: &ValueRef<'j, S>,
) -> Option<ValueRef<'j, S>> {
    let mut cur = json.clone();
    for step in steps {
        cur = match step {
            FastStep::Key(key) => value_ref_get_key!(cur, key.as_ref())?,
            FastStep::Index(i) => {
                if cur.get_type() != SelectValueType::Array {
                    return None;
                }
                let n = cur.len()?;
                value_ref_get_index!(cur, calc_abs_index(*i, n))?
            }
        };
    }
    Some(cur)
}

fn fast_operand<'a, 'j, S: SelectValue>(
    operand: &'a FastOperand,
    json: &ValueRef<'j, S>,
) -> TermEvaluationResult<'a, 'j, S> {
    match operand {
        FastOperand::Const(c) => c.term(),
        FastOperand::Current(steps) => match fast_resolve(steps, json) {
            Some(v) => TermEvaluationResult::Value(v),
            None => TermEvaluationResult::Invalid,
        },
    }
}

fn fast_test<S: SelectValue>(test: &FastTest, json: &ValueRef<'_, S>) -> bool {
    match &test.cmp {
        // Existence: any selected node counts (`path_exists`).
        None => match &test.lhs {
            FastOperand::Current(steps) => fast_resolve(steps, json).is_some(),
            FastOperand::Const(_) => false, // not lowered
        },
        Some((cmp, rhs)) => {
            let lhs = fast_operand(&test.lhs, json);
            let rhs = fast_operand(rhs, json);
            match cmp {
                FastCmp::Gt => lhs.gt(&rhs),
                FastCmp::Ge => lhs.ge(&rhs),
                FastCmp::Lt => lhs.lt(&rhs),
                FastCmp::Le => lhs.le(&rhs),
                FastCmp::Eq => lhs.eq(&rhs),
                FastCmp::Ne => lhs.ne(&rhs),
            }
        }
    }
}

fn fast_node<S: SelectValue>(node: &FastNode, json: &ValueRef<'_, S>) -> bool {
    match node {
        FastNode::Test(test) => fast_test(test, json),
        FastNode::Group(filter) => fast_filter(filter, json),
        FastNode::Not(node) => !fast_node(node, json),
    }
}

/// Evaluate a lowered filter on one candidate: OR over groups, AND within a group.
fn fast_filter<S: SelectValue>(filter: &FastFilter, json: &ValueRef<'_, S>) -> bool {
    filter
        .groups
        .iter()
        .any(|group| group.iter().all(|node| fast_node(node, json)))
}

/* This struct is used to calculate a json path on a json object.
 * The struct contains the query and the tracker generator that allows to create
 * path tracker to tracker paths that lead to different results. */
#[derive(Debug)]
pub struct PathCalculator<'i, UPTG: UserPathTrackerGenerator> {
    pub query: Option<&'i Query<'i>>,
    pub tracker_generator: Option<UPTG>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CalculationResult<'i, S: SelectValue, UPT: UserPathTracker> {
    pub res: ValueRef<'i, S>,
    pub path_tracker: Option<UPT>,
}

#[cfg(test)]
thread_local! { static FILTER_CLASSIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

// Each binary comparison filter of a query is classified once, keyed by the parse span
// of its left operand, which is unique within the query. A slot also remembers a
// rejection, across all nested subqueries. A query with more comparisons than slots
// evaluates the rest with the interpreter.
#[derive(Clone, Copy, Default)]
enum CachedComparison {
    #[default]
    Empty,
    Unsupported {
        span: u32,
    },
    Ready {
        span: u32,
        key_len: u16,
        operator: Rule,
        rhs: i64,
    },
}

impl CachedComparison {
    fn span(self) -> Option<u32> {
        match self {
            Self::Empty => None,
            Self::Unsupported { span } | Self::Ready { span, .. } => Some(span),
        }
    }
}

/// Comparison slots per query. Four covers a filter on each of four path levels,
/// or a filter with four `&&`/`||` comparisons, without allocating.
const COMPARISON_SLOTS: usize = 4;

#[derive(Default)]
struct QueryCaches {
    literal: HashMap<usize, Rc<Value>>,
    regex: RegexCache,
    comparisons: [CachedComparison; COMPARISON_SLOTS],
}

struct PathCalculatorData<'v, 'i, S: SelectValue, UPT: UserPathTracker> {
    results: Vec<CalculationResult<'i, S, UPT>>,
    visitor: Option<&'v mut dyn FnMut(CalculationResult<'i, S, UPT>) -> ControlFlow<()>>,
    root: ValueRef<'i, S>,
    caches: Rc<RefCell<QueryCaches>>,
    /// Root operands are invariant only within this context; `@` subqueries change the root.
    /// multi-match cache hits clone the vector; share it if copying becomes a bottleneck.
    /// Enabled only for multi-candidate filters; single-use projections cannot reuse it.
    /// For example, `$.rows[?@.score > $.threshold]` with two or more rows reuses
    /// the same `$.threshold` result across candidates.
    /// Boxing keeps uncached subquery contexts small.
    #[allow(clippy::box_collection, reason = "Shrink uncached subquery contexts")]
    root_cache: Option<Box<HashMap<usize, TermEvaluationResult<'static, 'i, S>>>>,
}

impl<'v, 'i, S: SelectValue, UPT: UserPathTracker> PathCalculatorData<'v, 'i, S, UPT> {
    fn cache_root_result(&mut self, key: usize, result: &TermEvaluationResult<'static, 'i, S>) {
        const MAX_ENTRIES: usize = 64;
        const MAX_NODES: usize = 1024;
        if let Some(cache) = &mut self.root_cache {
            if cache.len() < MAX_ENTRIES
                && !matches!(result, TermEvaluationResult::NodeList(nodes) if nodes.len() > MAX_NODES)
            {
                cache.insert(key, result.clone());
            }
        }
    }

    fn emit(&mut self, result: CalculationResult<'i, S, UPT>) -> ControlFlow<()> {
        if let Some(visit) = &mut self.visitor {
            visit(result)
        } else {
            self.results.push(result);
            ControlFlow::Continue(())
        }
    }

    fn new(root: ValueRef<'i, S>) -> Self {
        PathCalculatorData {
            results: Vec::new(),
            visitor: None,
            root,
            caches: Rc::new(RefCell::new(QueryCaches::default())),
            root_cache: None,
        }
    }

    /// A subquery context rooted at `root` that reuses the parent query's constant caches
    /// (literals + regexes). Results start empty; only the caches are shared.
    fn new_sharing(root: ValueRef<'i, S>, caches: Rc<RefCell<QueryCaches>>) -> Self {
        PathCalculatorData {
            results: Vec::new(),
            visitor: None,
            root,
            caches,
            root_cache: None,
        }
    }
}

// The following block of code is used to create a unified iterator for arrays and objects.
// This can be used in places where we need to iterate over both arrays and objects, create a path tracker from them.
enum Item<'a, S: SelectValue> {
    ArrayItem(usize, ValueRef<'a, S>),
    ObjectItem(Cow<'a, str>, ValueRef<'a, S>),
}

impl<'a, S: SelectValue> Item<'a, S> {
    fn value(&self) -> ValueRef<'a, S> {
        match self {
            Item::ArrayItem(_, v) => v.clone(),
            Item::ObjectItem(_, v) => v.clone(),
        }
    }

    fn create_tracker<'i>(&'a self, parent: &'i PathTracker<'a, 'i>) -> PathTracker<'a, 'i> {
        match self {
            Item::ArrayItem(index, _) => create_index_tracker(*index, parent),
            Item::ObjectItem(key, _) => create_str_tracker(key.clone(), parent),
        }
    }
}

enum UnifiedIter<'a, S: SelectValue> {
    Array(std::iter::Enumerate<Box<dyn Iterator<Item = ValueRef<'a, S>> + 'a>>),
    Object(Box<dyn Iterator<Item = (Cow<'a, str>, ValueRef<'a, S>)> + 'a>),
}

impl<'a, S: SelectValue> Iterator for UnifiedIter<'a, S> {
    type Item = Item<'a, S>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            UnifiedIter::Array(iter) => iter.next().map(|(i, v)| Item::ArrayItem(i, v)),
            UnifiedIter::Object(iter) => iter.next().map(|(k, v)| Item::ObjectItem(k, v)),
        }
    }
}

impl<'i, UPTG: UserPathTrackerGenerator> PathCalculator<'i, UPTG> {
    #[must_use]
    pub const fn create(query: &'i Query<'i>) -> PathCalculator<'i, UPTG> {
        PathCalculator {
            query: Some(query),
            tracker_generator: None,
        }
    }

    #[allow(dead_code)]
    pub const fn create_with_generator(
        query: &'i Query<'i>,
        tracker_generator: UPTG,
    ) -> PathCalculator<'i, UPTG> {
        PathCalculator {
            query: Some(query),
            tracker_generator: Some(tracker_generator),
        }
    }

    fn results_to_term<'j, S: SelectValue>(
        mut results: Vec<CalculationResult<'j, S, UPTG::PT>>,
    ) -> TermEvaluationResult<'static, 'j, S> {
        match results.len() {
            0 => TermEvaluationResult::Invalid,
            1 => results
                .pop()
                .map(|r| TermEvaluationResult::Value(r.res))
                .unwrap_or(TermEvaluationResult::Invalid),
            _ => TermEvaluationResult::NodeList(results.into_iter().map(|r| r.res).collect()),
        }
    }

    fn calc_full_scan<'j, 'k, 'l, S: SelectValue>(
        &self,
        pairs: Pairs<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        // The selectors after `..` match nothing on a scalar, so skip scalar descendants.
        match json.get_type() {
            SelectValueType::Object => {
                for (key, val) in value_ref_items!(json) {
                    let is_container = matches!(
                        val.get_type(),
                        SelectValueType::Object | SelectValueType::Array
                    );
                    if !is_container {
                        continue;
                    }
                    let path_tracker = path_tracker.as_ref().map(|pt| create_str_tracker(key, pt));
                    self.calc_internal(
                        pairs.clone(),
                        val.clone(),
                        path_tracker.clone(),
                        calc_data,
                    )?;
                    self.calc_full_scan(pairs.clone(), val, path_tracker, calc_data)?;
                }
            }
            SelectValueType::Array => {
                for (i, v) in value_ref_values!(json).enumerate() {
                    let is_container = matches!(
                        v.get_type(),
                        SelectValueType::Object | SelectValueType::Array
                    );
                    if !is_container {
                        continue;
                    }
                    let path_tracker = path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                    self.calc_internal(pairs.clone(), v.clone(), path_tracker.clone(), calc_data)?;
                    self.calc_full_scan(pairs.clone(), v, path_tracker, calc_data)?;
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn calc_all<'j: 'i, 'k, 'l, S: SelectValue>(
        &self,
        pairs: Pairs<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        match json.get_type() {
            SelectValueType::Object => {
                for (key, val) in value_ref_items!(json) {
                    let new_tracker = path_tracker.as_ref().map(|pt| create_str_tracker(key, pt));
                    self.calc_internal(pairs.clone(), val, new_tracker, calc_data)?;
                }
            }
            SelectValueType::Array => {
                for (i, v) in value_ref_values!(json).enumerate() {
                    let new_tracker = path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                    self.calc_internal(pairs.clone(), v, new_tracker, calc_data)?;
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn calc_literal<'j: 'i, 'k, 'l, S: SelectValue>(
        &self,
        pairs: Pairs<'i, Rule>,
        curr: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        let key = curr.as_str();
        if let Some(val) = value_ref_get_key!(json, key) {
            let new_tracker = path_tracker
                .as_ref()
                .map(|pt| create_str_tracker(Cow::Borrowed(key), pt));
            self.calc_internal(pairs, val, new_tracker, calc_data)?;
        }
        ControlFlow::Continue(())
    }

    fn calc_strings<'j: 'i, 'k, 'l, S: SelectValue>(
        &self,
        pairs: Pairs<'i, Rule>,
        curr: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        for c in curr.into_inner() {
            let unescaped = unescape_string_value(c);
            if let Some(val) = value_ref_get_key!(json, &unescaped) {
                let new_tracker = path_tracker
                    .as_ref()
                    .map(|pt| create_str_tracker(unescaped, pt));
                self.calc_internal(pairs.clone(), val, new_tracker, calc_data)?;
            }
        }
        ControlFlow::Continue(())
    }

    fn calc_abs_index(i: i64, n: usize) -> usize {
        calc_abs_index(i, n)
    }

    /// Parse a string as i64, saturating to i64::MAX or i64::MIN on overflow
    /// instead of panicking. The PEG grammar (`number` rule) already guarantees
    /// the input is well-formed (optional '-' followed by ASCII digits), so
    /// overflow is the only reason parsing can fail.
    fn parse_index(s: &str) -> i64 {
        parse_index(s)
    }

    /// Parse a string as usize, saturating to usize::MAX on overflow. The PEG
    /// grammar (`pos_number` rule) guarantees only ASCII digits reach here, so
    /// overflow is the only reason parsing can fail.
    fn parse_step(s: &str) -> usize {
        parse_step(s)
    }

    fn calc_indexes<'j: 'i, 'k, 'l, S: SelectValue>(
        &self,
        pairs: Pairs<'i, Rule>,
        curr: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        if json.get_type() != SelectValueType::Array {
            return ControlFlow::Continue(());
        }
        let Some(n) = json.len() else {
            return ControlFlow::Continue(());
        };
        for c in curr.into_inner() {
            let i = Self::calc_abs_index(Self::parse_index(c.as_str()), n);
            if let Some(e) = value_ref_get_index!(json, i) {
                let new_tracker = path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                self.calc_internal(pairs.clone(), e, new_tracker, calc_data)?;
            }
        }
        ControlFlow::Continue(())
    }

    fn calc_range<'j: 'i, 'k, 'l, S: SelectValue>(
        &self,
        pairs: Pairs<'i, Rule>,
        curr: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        if json.get_type() != SelectValueType::Array {
            return ControlFlow::Continue(());
        }
        let Some(n) = json.len() else {
            return ControlFlow::Continue(());
        };
        let Some(range_spec) = curr.into_inner().next() else {
            trace!("calc_range: missing range specification");
            return ControlFlow::Continue(());
        };
        let (start, end, step) = match range_spec.as_rule() {
            Rule::right_range => {
                let mut it = range_spec.into_inner();
                let start = 0;
                let Some(p) = it.next() else {
                    trace!("calc_range right_range: missing end index");
                    return ControlFlow::Continue(());
                };
                let end = Self::calc_abs_index(Self::parse_index(p.as_str()), n);
                let step = it.next().map_or(1, |s| Self::parse_step(s.as_str()));
                (start, end, step)
            }
            Rule::all_range => {
                let mut it = range_spec.into_inner();
                let step = it.next().map_or(1, |s| Self::parse_step(s.as_str()));
                (0, n, step)
            }
            Rule::left_range => {
                let mut it = range_spec.into_inner();
                let Some(p) = it.next() else {
                    trace!("calc_range left_range: missing start index");
                    return ControlFlow::Continue(());
                };
                let start = Self::calc_abs_index(Self::parse_index(p.as_str()), n);
                let end = n;
                let step = it.next().map_or(1, |s| Self::parse_step(s.as_str()));
                (start, end, step)
            }
            Rule::full_range => {
                let mut it = range_spec.into_inner();
                let Some(p1) = it.next() else {
                    trace!("calc_range full_range: missing start");
                    return ControlFlow::Continue(());
                };
                let Some(p2) = it.next() else {
                    trace!("calc_range full_range: missing end");
                    return ControlFlow::Continue(());
                };
                let start = Self::calc_abs_index(Self::parse_index(p1.as_str()), n);
                let end = Self::calc_abs_index(Self::parse_index(p2.as_str()), n);
                let step = it.next().map_or(1, |s| Self::parse_step(s.as_str()));
                (start, end, step)
            }
            other => {
                trace!("calc_range: unexpected inner rule {:?}", other);
                return ControlFlow::Continue(());
            }
        };

        for i in (start..end).step_by(step) {
            if let Some(e) = value_ref_get_index!(json, i) {
                let new_tracker = path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                self.calc_internal(pairs.clone(), e, new_tracker, calc_data)?;
            }
        }
        ControlFlow::Continue(())
    }

    fn evaluate_single_term<'j: 'i, S: SelectValue>(
        &self,
        term: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> TermEvaluationResult<'i, 'j, S> {
        match term.as_rule() {
            Rule::decimal => TermEvaluationResult::parse_decimal(term.as_str()),
            Rule::boolean_true => TermEvaluationResult::Bool(true),
            Rule::boolean_false => TermEvaluationResult::Bool(false),
            Rule::null => TermEvaluationResult::Null,
            Rule::array_literal | Rule::object_literal => {
                let key = term.as_span().start();
                let literal = calc_data
                    .caches
                    .borrow_mut()
                    .literal
                    .entry(key)
                    .or_insert_with(|| Rc::new(build_literal(term)))
                    .clone();
                TermEvaluationResult::Literal(literal)
            }
            Rule::function_call => {
                let mut inner = term.into_inner();
                let name = inner.next().map_or("", |p| p.as_str());
                let mut args = Vec::new();
                for arg in inner {
                    args.push(self.evaluate_single_term(arg, json.clone(), calc_data));
                }
                eval_function(name, args, &mut calc_data.caches.borrow_mut().regex)
            }
            Rule::string_value | Rule::string_value_escape_1 | Rule::string_value_escape_2 => {
                match unescape_string_value(term) {
                    Cow::Borrowed(s) => TermEvaluationResult::Str(s),
                    Cow::Owned(s) => TermEvaluationResult::String(s),
                }
            }
            Rule::from_current => match term.into_inner().next() {
                Some(term) => {
                    let mut calc_data =
                        PathCalculatorData::new_sharing(json.clone(), calc_data.caches.clone());
                    let _ = self.calc_internal(term.into_inner(), json, None, &mut calc_data);
                    Self::results_to_term(calc_data.results)
                }
                None => TermEvaluationResult::Value(json),
            },
            Rule::from_root => {
                let key = term.as_span().start();
                let Some(term) = term.into_inner().next() else {
                    return TermEvaluationResult::Value(calc_data.root.clone());
                };
                if let Some(result) = calc_data
                    .root_cache
                    .as_ref()
                    .and_then(|cache| cache.get(&key))
                {
                    return result.clone();
                }
                let mut new_calc_data = PathCalculatorData::new_sharing(
                    calc_data.root.clone(),
                    calc_data.caches.clone(),
                );
                let _ = self.calc_internal(
                    term.into_inner(),
                    calc_data.root.clone(),
                    None,
                    &mut new_calc_data,
                );
                let result = Self::results_to_term(new_calc_data.results);
                calc_data.cache_root_result(key, &result);
                result
            }
            _ => {
                trace!("evaluate_single_term: unhandled rule {:?}", term.as_rule());
                TermEvaluationResult::Invalid
            }
        }
    }

    /// Evaluate an arithmetic expression: `arith_term ((+|-) arith_term)*` (left-assoc).
    fn evaluate_arith_expr<'j: 'i, S: SelectValue>(
        &self,
        expr: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> TermEvaluationResult<'i, 'j, S> {
        let mut inner = expr.into_inner();
        let Some(first) = inner.next() else {
            return TermEvaluationResult::Invalid;
        };
        let mut acc = self.evaluate_arith_term(first, json.clone(), calc_data);
        while let Some(op) = inner.next() {
            let Some(rhs) = inner.next() else {
                return TermEvaluationResult::Invalid;
            };
            let rhs = self.evaluate_arith_term(rhs, json.clone(), calc_data);
            acc = arith_binop(op.as_rule(), &acc, &rhs);
        }
        acc
    }

    /// Evaluate an arithmetic term: `arith_factor ((*|/|%) arith_factor)*` (left-assoc).
    fn evaluate_arith_term<'j: 'i, S: SelectValue>(
        &self,
        term: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> TermEvaluationResult<'i, 'j, S> {
        let mut inner = term.into_inner();
        let Some(first) = inner.next() else {
            return TermEvaluationResult::Invalid;
        };
        let mut acc = self.evaluate_arith_factor(first, json.clone(), calc_data);
        while let Some(op) = inner.next() {
            let Some(rhs) = inner.next() else {
                return TermEvaluationResult::Invalid;
            };
            let rhs = self.evaluate_arith_factor(rhs, json.clone(), calc_data);
            acc = arith_binop(op.as_rule(), &acc, &rhs);
        }
        acc
    }

    /// Evaluate an arithmetic factor: an optional unary `+`/`-` applied to a primary
    /// (a parenthesized expression or a term).
    fn evaluate_arith_factor<'j: 'i, S: SelectValue>(
        &self,
        factor: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> TermEvaluationResult<'i, 'j, S> {
        let mut inner = factor.into_inner();
        let Some(first) = inner.next() else {
            return TermEvaluationResult::Invalid;
        };
        let operator = match first.as_rule() {
            Rule::neg | Rule::pos => Some(first.as_rule()),
            _ => None,
        };
        let operand = if operator.is_some() {
            let Some(operand) = inner.next() else {
                return TermEvaluationResult::Invalid;
            };
            operand
        } else {
            first
        };
        // Bare terms also use this grammar rule; skip cloning the value when no method follows.
        let value = if inner.is_empty() {
            self.evaluate_arith_operand(operand, json, calc_data)
        } else {
            self.evaluate_method_chain(operand, inner, json, calc_data)
        };
        match operator {
            Some(operator) => arith_unary(operator, value),
            None => value,
        }
    }

    /// Evaluate an arithmetic primary: a parenthesized sub-expression or a plain term.
    fn evaluate_arith_operand<'j: 'i, S: SelectValue>(
        &self,
        operand: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> TermEvaluationResult<'i, 'j, S> {
        match operand.as_rule() {
            Rule::arith_expr => self.evaluate_arith_expr(operand, json, calc_data),
            _ => self.evaluate_single_term(operand, json, calc_data),
        }
    }

    /// Evaluate a postfix/method chain `recv.f().g(args)`. Each method applies to the running
    /// result as its implicit first argument, so `$arr.length()` maps to
    /// `length(arr)` and `$arr.index(2)` to `index(arr, 2)` — the same dispatch as the prefix
    /// function form via `eval_function`.
    fn evaluate_method_chain<'j: 'i, S: SelectValue>(
        &self,
        recv: Pair<'i, Rule>,
        methods: Pairs<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> TermEvaluationResult<'i, 'j, S> {
        let mut acc = self.evaluate_single_term(recv, json.clone(), calc_data);
        for method in methods {
            // The terminal `~` operator is the alias for `keys()`.
            if method.as_rule() == Rule::get_keys_op {
                acc = eval_function(FN_KEYS, vec![acc], &mut calc_data.caches.borrow_mut().regex);
                continue;
            }
            let mut mi = method.into_inner();
            let name = mi.next().map_or("", |p| p.as_str());
            // The receiver is the implicit first argument; explicit args follow.
            let mut args = vec![acc];
            for arg in mi {
                args.push(self.evaluate_arith_operand(arg, json.clone(), calc_data));
            }
            acc = eval_function(name, args, &mut calc_data.caches.borrow_mut().regex);
        }
        acc
    }

    /// Test a bare `@`/`$` path used as an existence filter, such as `[?@..flag]`.
    /// Any selected node counts, including `false`, `null`, and empty containers.
    /// `@` starts at `json`, `$` at this context's root; a bare `@` or `$` always exists.
    ///
    /// A private visitor stops traversal at the first match instead of collecting all
    /// matches, without invoking the caller's visitor. No match leaves `first` invalid.
    ///
    /// For `$` paths, cache the first match or the absence of matches by parse-span
    /// start. This operand is used only for existence, so one match is sufficient.
    /// The cache stays local to `calc_data`: nested `@` subqueries can change the root.
    /// `@` paths depend on the current candidate and must be evaluated each time.
    /// Single-candidate filters leave the cache disabled.
    fn path_exists<'j: 'i, S: SelectValue>(
        &self,
        path: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> bool {
        let from_root = path.as_rule() == Rule::from_root;
        let key = path.as_span().start();
        let Some(path) = path.into_inner().next() else {
            return true;
        };
        if from_root {
            if let Some(result) = calc_data
                .root_cache
                .as_ref()
                .and_then(|cache| cache.get(&key))
            {
                return !matches!(result, TermEvaluationResult::Invalid);
            }
        }
        let root = if from_root {
            calc_data.root.clone()
        } else {
            json
        };
        let mut first = TermEvaluationResult::Invalid;
        let mut visit = |matched: CalculationResult<'j, S, UPTG::PT>| {
            first = TermEvaluationResult::Value(matched.res);
            ControlFlow::Break(())
        };
        {
            let mut data = PathCalculatorData::new_sharing(root.clone(), calc_data.caches.clone());
            data.visitor = Some(&mut visit);
            let _ = self.calc_internal(path.into_inner(), root, None, &mut data);
        }
        let exists = !matches!(first, TermEvaluationResult::Invalid);
        if from_root {
            // This parse span is used only as an existence test, so its first match suffices.
            calc_data.cache_root_result(key, &first);
        }
        exists
    }

    // Keep comparison classification out of the recursive interpreter's frame.
    #[inline(never)]
    fn cached_comparison<'j: 'i, S: SelectValue>(
        left: &Pair<'i, Rule>,
        operator: Rule,
        right: &Pair<'i, Rule>,
        json: &ValueRef<'j, S>,
        data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> Option<bool> {
        /// The interpreter evaluates a leading `-` as a negation of the unsigned literal,
        /// so `-9223372036854775808` is a float there. Mirror that, and leave any other
        /// form (spaces after the sign, a fraction, an exponent) to the interpreter.
        fn integer_literal(text: &str) -> Option<i64> {
            let text = text.trim_matches(' ');
            let (negative, digits) = match text.as_bytes().first()? {
                b'-' => (true, &text[1..]),
                b'+' => (false, &text[1..]),
                _ => (false, text),
            };
            if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let value = digits.parse::<i64>().ok()?;
            if negative {
                value.checked_neg()
            } else {
                Some(value)
            }
        }
        fn classify(
            left: &Pair<'_, Rule>,
            span: u32,
            operator: Rule,
            right: &Pair<'_, Rule>,
        ) -> CachedComparison {
            #[cfg(test)]
            FILTER_CLASSIFICATIONS.with(|n| n.set(n.get() + 1));
            let ready = || {
                let rhs = integer_literal(right.as_str())?;
                let key = left.as_str().trim_end_matches(' ').strip_prefix("@.")?;
                if key.is_empty() || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
                    return None;
                }
                Some(CachedComparison::Ready {
                    span,
                    key_len: u16::try_from(key.len()).ok()?,
                    operator,
                    rhs,
                })
            };
            ready().unwrap_or(CachedComparison::Unsupported { span })
        }
        if !matches!(
            operator,
            Rule::eq | Rule::ne | Rule::le | Rule::lt | Rule::ge | Rule::gt
        ) {
            return None;
        }
        let span = u32::try_from(left.as_span().start()).ok()?;
        let cached = {
            let mut caches = data.caches.borrow_mut();
            let slot = caches
                .comparisons
                .iter_mut()
                .find(|slot| slot.span().is_none_or(|s| s == span))?;
            if matches!(slot, CachedComparison::Empty) {
                *slot = classify(left, span, operator, right);
            }
            *slot
        };
        let CachedComparison::Ready {
            key_len,
            operator,
            rhs,
            ..
        } = cached
        else {
            return None;
        };
        let key = left.as_str().get(2..2 + usize::from(key_len))?;
        let lhs = value_ref_get_key!(json, key)
            .map_or(TermEvaluationResult::Invalid, TermEvaluationResult::Value);
        let rhs = TermEvaluationResult::Integer(rhs);
        Some(match operator {
            Rule::eq => lhs.eq(&rhs),
            Rule::ne => lhs.ne(&rhs),
            Rule::le => lhs.le(&rhs),
            Rule::lt => lhs.lt(&rhs),
            Rule::ge => lhs.ge(&rhs),
            Rule::gt => lhs.gt(&rhs),
            _ => return None,
        })
    }

    fn evaluate_single_filter<'j: 'i, S: SelectValue>(
        &self,
        curr: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> bool {
        let mut curr = curr.into_inner();
        let Some(term1) = curr.next() else {
            trace!("evaluate_single_filter: missing first term");
            return false;
        };
        trace_user_data!("evaluate_single_filter term1 {:?}", &term1);
        let op = curr.next();
        // Existence filters need only the first match, avoiding evaluation of the full result set.
        if op.is_none() {
            if let Some(path) = existence_path(term1.clone()) {
                return self.path_exists(path, json, calc_data);
            }
        }
        if let Some(op) = op {
            trace!("evaluate_single_filter op {:?}", &op);
            let Some(term2) = curr.next() else {
                trace!("evaluate_single_filter: missing second term");
                return false;
            };
            trace_user_data!("evaluate_single_filter term2 {:?}", &term2);
            if let Some(result) =
                Self::cached_comparison(&term1, op.as_rule(), &term2, &json, calc_data)
            {
                return result;
            }
            let term1_val = self.evaluate_arith_expr(term1, json.clone(), calc_data);
            trace_user_data!("evaluate_single_filter term1_val {:?}", &term1_val);
            let term2_val = self.evaluate_arith_expr(term2, json, calc_data);
            trace_user_data!("evaluate_single_filter term2_val {:?}", &term2_val);
            match op.as_rule() {
                Rule::gt => term1_val.gt(&term2_val),
                Rule::ge => term1_val.ge(&term2_val),
                Rule::lt => term1_val.lt(&term2_val),
                Rule::le => term1_val.le(&term2_val),
                Rule::eq => term1_val.eq(&term2_val),
                Rule::ne => term1_val.ne(&term2_val),
                Rule::re => term1_val.re(&term2_val, &mut calc_data.caches.borrow_mut().regex),
                Rule::in_op => term1_val.member_of(&term2_val),
                // `nin` is the strict negation of `in`: a non-array / absent RHS makes
                // `in` false, so `nin` is true.
                Rule::nin_op => !term1_val.member_of(&term2_val),
                Rule::subsetof_op => term1_val.subset_of(&term2_val),
                Rule::anyof_op => term1_val.any_of(&term2_val),
                // `noneof` = empty intersection = strict negation of `anyof`.
                Rule::noneof_op => !term1_val.any_of(&term2_val),
                Rule::size_op => term1_val.size_of(&term2_val),
                Rule::empty_op => term1_val.empty_check(&term2_val),
                _ => {
                    trace!(
                        "evaluate_single_filter: unknown comparison op {:?}",
                        op.as_rule()
                    );
                    false
                }
            }
        } else {
            // A bare term is a test: a boolean result (e.g. `match(...)`) uses its
            // value; any other present value is truthy (existence), `Invalid` is false.
            // A synthesized list (`keys()`/`~`/`append()`) exists iff it is non-empty, so
            // `?(@.obj.keys())` means "obj has at least one key".
            match self.evaluate_arith_expr(term1, json, calc_data) {
                TermEvaluationResult::Bool(b) => b,
                TermEvaluationResult::Results(vs) => !vs.is_empty(),
                other => !matches!(other, TermEvaluationResult::Invalid),
            }
        }
    }

    /// Evaluate a single filter operand: a comparison/existence test (`single_filter`),
    /// a parenthesized sub-filter (`filter`), or a negated operand (`negation`).
    fn evaluate_filter_operand<'j: 'i, S: SelectValue>(
        &self,
        operand: Pair<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> bool {
        match operand.as_rule() {
            Rule::single_filter => self.evaluate_single_filter(operand, json, calc_data),
            Rule::filter => self.evaluate_filter(operand.into_inner(), json, calc_data),
            Rule::negation => match operand.into_inner().next() {
                Some(inner) => !self.evaluate_filter_operand(inner, json, calc_data),
                None => {
                    trace!("evaluate_filter_operand: negation without operand");
                    false
                }
            },
            other => {
                trace!("evaluate_filter_operand: unexpected rule {other:?}");
                false
            }
        }
    }

    fn evaluate_filter<'j: 'i, S: SelectValue>(
        &self,
        mut curr: Pairs<'i, Rule>,
        json: ValueRef<'j, S>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> bool {
        let Some(first_filter) = curr.next() else {
            trace!("evaluate_filter: missing first operand");
            return false;
        };
        trace_user_data!("evaluate_filter first_filter {:?}", &first_filter);
        let mut first_result = self.evaluate_filter_operand(first_filter, json.clone(), calc_data);
        trace!("evaluate_filter first_result {:?}", &first_result);

        // Evaluate filter operands with operator (relation) precedence of AND before OR, e.g.,
        //  A && B && C || D || E && F ===> (A && B && C) || D || (E && F)
        //  A || B && C ===> A || (B && C)
        // When encountering AND operator, if previous value is false then skip evaluating the rest until an OR operand is encountered or no more operands.
        // When encountering OR operator, if previous value is true then break, if previous value is false then tail-recurse to continue evaluating the rest.
        //
        // When a parenthesized filter is encountered (Rule::filter), e.g., ... || ( A || B ) && C,
        //  recurse on it and use the result as the operand.

        while let Some(relation) = curr.next() {
            match relation.as_rule() {
                Rule::and => {
                    // Consume the operand even if not needed for evaluation
                    let Some(second_filter) = curr.next() else {
                        trace!("evaluate_filter &&: missing operand");
                        return false;
                    };
                    trace_user_data!("evaluate_filter && second_filter {:?}", &second_filter);
                    if !first_result {
                        continue; // Skip eval till next OR
                    }
                    first_result =
                        self.evaluate_filter_operand(second_filter, json.clone(), calc_data);
                }
                Rule::or => {
                    trace!("evaluate_filter ||");
                    if first_result {
                        break; // can return True
                    }
                    // Tail recursion with the rest of the expression to give precedence to AND
                    return self.evaluate_filter(curr, json, calc_data);
                }
                _ => {
                    trace!(
                        "evaluate_filter: unexpected relation {:?}",
                        relation.as_rule()
                    );
                    return false;
                }
            }
        }
        first_result
    }

    fn populate_path_tracker(pt: &PathTracker<'_, '_>, upt: &mut UPTG::PT) {
        if let Some(parent) = pt.parent {
            Self::populate_path_tracker(parent, upt)
        }
        match pt.element {
            PathTrackerElement::Index(i) => upt.add_index(i),
            PathTrackerElement::Key(ref k) => upt.add_str(k),
            PathTrackerElement::Root => {}
        }
    }

    fn generate_path(&self, pt: PathTracker) -> UPTG::PT {
        // Invariant: `generate_path` is only used when building tracked results; the calculator
        // must have been created with a real `tracker_generator` (not the `calc_once` dummy config).
        let mut upt = self
            .tracker_generator
            .as_ref()
            .expect("internal: generate_path requires tracker_generator")
            .generate();
        Self::populate_path_tracker(&pt, &mut upt);
        upt
    }

    fn calc_internal<'j: 'i, 'k, 'l, S: SelectValue>(
        &self,
        mut pairs: Pairs<'i, Rule>,
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        calc_data: &mut PathCalculatorData<'_, 'j, S, UPTG::PT>,
    ) -> ControlFlow<()> {
        let curr = pairs.next();
        match curr {
            Some(curr) => {
                trace!("calc_internal curr {:?}", &curr.as_rule());
                match curr.as_rule() {
                    Rule::full_scan => {
                        self.calc_internal(
                            pairs.clone(),
                            json.clone(),
                            path_tracker.clone(),
                            calc_data,
                        )?;
                        self.calc_full_scan(pairs, json, path_tracker, calc_data)?;
                    }
                    Rule::all => self.calc_all(pairs, json, path_tracker, calc_data)?,
                    Rule::literal => {
                        self.calc_literal(pairs, curr, json, path_tracker, calc_data)?
                    }
                    Rule::string_list => {
                        self.calc_strings(pairs, curr, json, path_tracker, calc_data)?;
                    }
                    Rule::numbers_list => {
                        self.calc_indexes(pairs, curr, json, path_tracker, calc_data)?;
                    }
                    Rule::numbers_range => {
                        self.calc_range(pairs, curr, json, path_tracker, calc_data)?;
                    }
                    Rule::filter => {
                        let json_type = json.get_type();
                        if json_type == SelectValueType::Array
                            || json_type == SelectValueType::Object
                        {
                            if json.len().is_some_and(|len| len > 1) {
                                calc_data.root_cache.get_or_insert_with(Default::default);
                            }
                            /* lets expend the array, this is how most json path engines work.
                             * Personally, I think this if should not exists. */
                            let unified_iter = if json_type == SelectValueType::Object {
                                UnifiedIter::Object(value_ref_items!(json))
                            } else {
                                UnifiedIter::Array(value_ref_values!(json).enumerate())
                            };

                            if let Some(pt) = path_tracker {
                                trace_user_data!(
                                    "calc_internal type {:?} path_tracker {:?}",
                                    json_type,
                                    &pt
                                );
                                for item in unified_iter {
                                    let v = item.value();
                                    trace_user_data!("calc_internal v {:?}", &v);
                                    if self.evaluate_filter(
                                        curr.clone().into_inner(),
                                        v.clone(),
                                        calc_data,
                                    ) {
                                        let new_tracker = Some(item.create_tracker(&pt));
                                        self.calc_internal(
                                            pairs.clone(),
                                            v,
                                            new_tracker,
                                            calc_data,
                                        )?;
                                    }
                                }
                            } else {
                                trace!("calc_internal type {:?} path_tracker None", json_type);
                                for item in unified_iter {
                                    let v = item.value();
                                    trace_user_data!("calc_internal v {:?}", &v);
                                    if self.evaluate_filter(
                                        curr.clone().into_inner(),
                                        v.clone(),
                                        calc_data,
                                    ) {
                                        self.calc_internal(pairs.clone(), v, None, calc_data)?;
                                    }
                                }
                            }
                        }
                        // Per RFC 9535 s2.3.5.2: "The filter selector works
                        // with arrays and objects exclusively. [...] Applied
                        // to a primitive value, it selects nothing."
                    }
                    Rule::EOI => {
                        calc_data.emit(CalculationResult {
                            res: json,
                            path_tracker: path_tracker.map(|pt| self.generate_path(pt)),
                        })?;
                    }
                    _ => {
                        trace!("calc_internal: unhandled rule {:?}", curr.as_rule());
                    }
                }
            }
            None => {
                calc_data.emit(CalculationResult {
                    res: json,
                    path_tracker: path_tracker.map(|pt| self.generate_path(pt)),
                })?;
            }
        }
        ControlFlow::Continue(())
    }

    /// Evaluate a projection expression (e.g. `$.a + 1`, `$arr.length()`) against the
    /// document root, reusing the same arithmetic/function machinery as filters. Returns the
    /// single computed value, or `None` for Nothing (an empty result).
    #[allow(dead_code)]
    pub fn eval_projection<'j: 'i, S: SelectValue>(
        &self,
        json: ValueRef<'j, S>,
        expr: Pair<'i, Rule>,
    ) -> Vec<Value> {
        let mut calc_data = PathCalculatorData::new(json.clone());
        let term = self.evaluate_arith_expr(expr, json, &mut calc_data);
        term_to_outputs(term)
    }

    /// Visit matches in query order without retaining them. Filter subqueries
    /// keep their own result buffers and never invoke this visitor.
    /// `Break` stops the outer traversal and returns the visitor's break value.
    #[allow(dead_code)] // The standalone binary only uses the collecting API.
    pub fn visit_with_paths_on_root<'j: 'i, S: SelectValue, B>(
        &self,
        json: ValueRef<'j, S>,
        root: Pairs<'i, Rule>,
        visit: &mut impl FnMut(CalculationResult<'j, S, UPTG::PT>) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let mut calc_data = PathCalculatorData::new(json.clone());
        let mut outcome = ControlFlow::Continue(());
        let mut visitor = |matched| match visit(matched) {
            ControlFlow::Continue(()) => ControlFlow::Continue(()),
            ControlFlow::Break(value) => {
                outcome = ControlFlow::Break(value);
                ControlFlow::Break(())
            }
        };
        calc_data.visitor = Some(&mut visitor);
        let tracker = self
            .tracker_generator
            .as_ref()
            .map(|_| create_empty_tracker());
        let _ = self.calc_internal(root, json, tracker, &mut calc_data);
        outcome
    }

    pub fn calc_with_paths_on_root<'j: 'i, S: SelectValue>(
        &self,
        json: ValueRef<'j, S>,
        root: Pairs<'i, Rule>,
    ) -> Vec<CalculationResult<'j, S, UPTG::PT>> {
        let mut calc_data = PathCalculatorData::new(json.clone());
        if self.tracker_generator.is_some() {
            let _ = self.calc_internal(root, json, Some(create_empty_tracker()), &mut calc_data);
        } else {
            let _ = self.calc_internal(root, json, None, &mut calc_data);
        }
        // Return the existing buffer instead of allocating another Vec and moving every result.
        calc_data.results
    }

    pub fn calc_with_paths<'j: 'i, S: SelectValue>(
        &self,
        json: ValueRef<'j, S>,
    ) -> Vec<CalculationResult<'j, S, UPTG::PT>> {
        // Invariant: only valid on calculators from `create` / `create_with_generator` (hold `query`).
        // Not for the internal `calc_once` configuration with `query: None`.
        let root = &self
            .query
            .as_ref()
            .expect("internal: calc_with_paths requires compiled query")
            .root;
        match root {
            QueryRoot::Pest(root) => self.calc_with_paths_on_root(json, root.clone()),
            QueryRoot::Static(steps) => self.calc_static(steps, json).into_iter().collect(),
            QueryRoot::Ir(path) => self.calc_with_paths_on_ir(json, path),
        }
    }

    /// `calc_with_paths_on_root` for a path in owned form.
    pub fn calc_with_paths_on_ir<'j, S: SelectValue>(
        &self,
        json: ValueRef<'j, S>,
        path: &IrPath,
    ) -> Vec<CalculationResult<'j, S, UPTG::PT>> {
        let mut results = Vec::new();
        let tracker = self
            .tracker_generator
            .as_ref()
            .map(|_| create_empty_tracker());
        let _ = self.calc_ir(path.segs(), json, tracker, &mut |matched| {
            results.push(matched);
            ControlFlow::Continue(())
        });
        results
    }

    /// `visit_with_paths_on_root` for a path in owned form.
    #[allow(dead_code)] // The standalone binary only uses the collecting API.
    pub fn visit_with_paths_on_ir<'j, S: SelectValue, B>(
        &self,
        json: ValueRef<'j, S>,
        path: &IrPath,
        visit: &mut impl FnMut(CalculationResult<'j, S, UPTG::PT>) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let mut outcome = ControlFlow::Continue(());
        let tracker = self
            .tracker_generator
            .as_ref()
            .map(|_| create_empty_tracker());
        let _ = self.calc_ir(
            path.segs(),
            json,
            tracker,
            &mut |matched| match visit(matched) {
                ControlFlow::Continue(()) => ControlFlow::Continue(()),
                ControlFlow::Break(value) => {
                    outcome = ControlFlow::Break(value);
                    ControlFlow::Break(())
                }
            },
        );
        outcome
    }

    /// `calc_full_scan` for a path in owned form.
    fn calc_ir_full_scan<'j, 'k, 'l, S: SelectValue, F>(
        &self,
        segs: &[IrSeg],
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        emit: &mut F,
    ) -> ControlFlow<()>
    where
        F: FnMut(CalculationResult<'j, S, UPTG::PT>) -> ControlFlow<()>,
    {
        // As in `calc_full_scan`: the selectors after `..` match nothing on a scalar, so
        // skip scalar descendants.
        match json.get_type() {
            SelectValueType::Object => {
                for (key, val) in value_ref_items!(json) {
                    if !matches!(
                        val.get_type(),
                        SelectValueType::Object | SelectValueType::Array
                    ) {
                        continue;
                    }
                    let path_tracker = path_tracker.as_ref().map(|pt| create_str_tracker(key, pt));
                    self.calc_ir(segs, val.clone(), path_tracker.clone(), emit)?;
                    self.calc_ir_full_scan(segs, val, path_tracker, emit)?;
                }
            }
            SelectValueType::Array => {
                for (i, v) in value_ref_values!(json).enumerate() {
                    if !matches!(
                        v.get_type(),
                        SelectValueType::Object | SelectValueType::Array
                    ) {
                        continue;
                    }
                    let path_tracker = path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                    self.calc_ir(segs, v.clone(), path_tracker.clone(), emit)?;
                    self.calc_ir_full_scan(segs, v, path_tracker, emit)?;
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    /// `calc_internal` for a path in owned form: the same nodes, in the same order, with
    /// the same path trackers, as the interpreter selects on the pest tree the segments
    /// were lowered from. Each arm mirrors the interpreter function named beside it.
    fn calc_ir<'j, 'k, 'l, S: SelectValue, F>(
        &self,
        segs: &[IrSeg],
        json: ValueRef<'j, S>,
        path_tracker: Option<PathTracker<'l, 'k>>,
        emit: &mut F,
    ) -> ControlFlow<()>
    where
        F: FnMut(CalculationResult<'j, S, UPTG::PT>) -> ControlFlow<()>,
    {
        let Some((curr, segs)) = segs.split_first() else {
            return emit(CalculationResult {
                res: json,
                path_tracker: path_tracker.map(|pt| self.generate_path(pt)),
            });
        };
        match curr {
            IrSeg::FullScan => {
                self.calc_ir(segs, json.clone(), path_tracker.clone(), emit)?;
                self.calc_ir_full_scan(segs, json, path_tracker, emit)?;
            }
            // calc_all
            IrSeg::All => match json.get_type() {
                SelectValueType::Object => {
                    for (key, val) in value_ref_items!(json) {
                        let new_tracker =
                            path_tracker.as_ref().map(|pt| create_str_tracker(key, pt));
                        self.calc_ir(segs, val, new_tracker, emit)?;
                    }
                }
                SelectValueType::Array => {
                    for (i, v) in value_ref_values!(json).enumerate() {
                        let new_tracker =
                            path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                        self.calc_ir(segs, v, new_tracker, emit)?;
                    }
                }
                _ => {}
            },
            // calc_literal
            IrSeg::Key(key) => {
                if let Some(val) = value_ref_get_key!(json, key) {
                    let new_tracker = path_tracker
                        .as_ref()
                        .map(|pt| create_str_tracker(Cow::Borrowed(&**key), pt));
                    self.calc_ir(segs, val, new_tracker, emit)?;
                }
            }
            // calc_strings
            IrSeg::Strings(keys) => {
                for key in keys {
                    if let Some(val) = value_ref_get_key!(json, key) {
                        let new_tracker = path_tracker
                            .as_ref()
                            .map(|pt| create_str_tracker(Cow::Borrowed(&**key), pt));
                        self.calc_ir(segs, val, new_tracker, emit)?;
                    }
                }
            }
            // calc_indexes
            IrSeg::Indexes { values, .. } => {
                if json.get_type() != SelectValueType::Array {
                    return ControlFlow::Continue(());
                }
                let Some(n) = json.len() else {
                    return ControlFlow::Continue(());
                };
                for value in values {
                    let i = calc_abs_index(*value, n);
                    if let Some(e) = value_ref_get_index!(json, i) {
                        let new_tracker =
                            path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                        self.calc_ir(segs, e, new_tracker, emit)?;
                    }
                }
            }
            // calc_range
            IrSeg::Range(range) => {
                if json.get_type() != SelectValueType::Array {
                    return ControlFlow::Continue(());
                }
                let Some(n) = json.len() else {
                    return ControlFlow::Continue(());
                };
                let start = range.start.map_or(0, |i| calc_abs_index(i, n));
                let end = range.end.map_or(n, |i| calc_abs_index(i, n));
                for i in (start..end).step_by(range.step) {
                    if let Some(e) = value_ref_get_index!(json, i) {
                        let new_tracker =
                            path_tracker.as_ref().map(|pt| create_index_tracker(i, pt));
                        self.calc_ir(segs, e, new_tracker, emit)?;
                    }
                }
            }
            // The `Rule::filter` arm of calc_internal, for a lowered filter.
            IrSeg::Filter(filter) => {
                let json_type = json.get_type();
                if json_type == SelectValueType::Array || json_type == SelectValueType::Object {
                    let unified_iter = if json_type == SelectValueType::Object {
                        UnifiedIter::Object(value_ref_items!(json))
                    } else {
                        UnifiedIter::Array(value_ref_values!(json).enumerate())
                    };
                    if let Some(pt) = path_tracker {
                        for item in unified_iter {
                            let v = item.value();
                            if fast_filter(filter, &v) {
                                let new_tracker = Some(item.create_tracker(&pt));
                                self.calc_ir(segs, v, new_tracker, emit)?;
                            }
                        }
                    } else {
                        for item in unified_iter {
                            let v = item.value();
                            if fast_filter(filter, &v) {
                                self.calc_ir(segs, v, None, emit)?;
                            }
                        }
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// Walk a static path with direct key / index lookups: the same nodes, in the same
    /// order, as `calc_literal` / `calc_strings` / `calc_indexes` on its pest form, with no
    /// calculation context. The user path tracker is filled root first, like
    /// `populate_path_tracker`.
    pub fn calc_static<'j: 'i, S: SelectValue>(
        &self,
        steps: &[StaticStep<'i>],
        json: ValueRef<'j, S>,
    ) -> Option<CalculationResult<'j, S, UPTG::PT>> {
        let mut tracker = self.tracker_generator.as_ref().map(|g| g.generate());
        let mut cur = json;
        for step in steps {
            match *step {
                StaticStep::Key(key) => {
                    cur = value_ref_get_key!(cur, key)?;
                    if let Some(t) = tracker.as_mut() {
                        t.add_str(key);
                    }
                }
                StaticStep::Index { value, .. } => {
                    if cur.get_type() != SelectValueType::Array {
                        return None;
                    }
                    let i = Self::calc_abs_index(value, cur.len()?);
                    cur = value_ref_get_index!(cur, i)?;
                    if let Some(t) = tracker.as_mut() {
                        t.add_index(i);
                    }
                }
            }
        }
        Some(CalculationResult {
            res: cur,
            path_tracker: tracker,
        })
    }

    pub fn calc<'j: 'i, S: SelectValue>(&self, json: &'j S) -> Vec<ValueRef<'j, S>> {
        self.calc_with_paths(ValueRef::Borrowed(json))
            .into_iter()
            .map(|e| e.res)
            .collect()
    }

    #[allow(dead_code)]
    pub fn calc_paths<'j: 'i, S: SelectValue>(&self, json: &'j S) -> Vec<Vec<String>> {
        self.calc_with_paths(ValueRef::Borrowed(json))
            .into_iter()
            // SAFETY: Calculator must be built with a path tracker (e.g. `create_with_generator`);
            // each result should therefore carry `path_tracker` like `calc_once_paths`.
            .map(|e| e.path_tracker.unwrap().to_string_path())
            .collect()
    }
}

#[cfg(test)]
mod json_path_compiler_tests {
    use crate::json_path::compile;
    use crate::json_path::JsonPathToken;

    #[test]
    fn simple_comparison_is_reused_with_or_without_spaces() {
        use super::{
            CachedComparison, PTrackerGenerator, PathCalculator, PathCalculatorData, ValueRef,
        };
        let doc = serde_json::json!({"items": [{"qty": 1}, {"qty": 9}, {"qty": 7}]});
        for path in ["$.items[?@.qty > 5].qty", "$.items[?(@.qty>5)].qty"] {
            let query = compile(path).unwrap();
            let calc = PathCalculator::<PTrackerGenerator>::create(&query);
            let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
            let _ =
                calc.calc_internal(query.pest_root(), ValueRef::Borrowed(&doc), None, &mut data);
            assert_eq!(data.results.len(), 2);
            assert!(
                matches!(
                    data.caches.borrow().comparisons[0],
                    CachedComparison::Ready { .. }
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn root_operand_cache_is_reserved_for_repeated_filters() {
        use super::{PTrackerGenerator, PathCalculator, PathCalculatorData, ValueRef};

        crate::json_node::setup_ijson_tests();
        let doc: ijson::IValue = serde_json::from_value(serde_json::json!({
            "threshold": 2,
            "rows": [{"n": 1}, {"n": 3}],
            "single": [{"n": 3}]
        }))
        .unwrap();
        for (path, cached) in [
            ("$.threshold + 1", false),
            ("$.missing.length()", false),
            ("$.single[?@.n > $.threshold]", false),
            ("$.rows[?@.n > $.threshold]", true),
            ("$.rows[?$.missing]", true),
        ] {
            let query = compile(path).unwrap();
            let calculator = PathCalculator::<PTrackerGenerator>::create(&query);
            let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
            if let Some(expr) = query.projection_expr() {
                calculator.evaluate_arith_expr(expr.clone(), ValueRef::Borrowed(&doc), &mut data);
            } else {
                let _ = calculator.calc_internal(
                    query.pest_root(),
                    ValueRef::Borrowed(&doc),
                    None,
                    &mut data,
                );
            }
            assert_eq!(data.root_cache.iter().count() != 0, cached, "{path}");
        }
    }

    #[test]
    fn unsupported_filters_are_classified_once_across_subqueries() {
        use super::{DummyTrackerGenerator, PathCalculator, FILTER_CLASSIFICATIONS};
        let row = serde_json::json!({"qty": 7, "children": [{"v": 1}, {"v": 2}, {"v": 3}]});
        let group = serde_json::json!([row, row, row]);
        let doc = serde_json::json!({"groups": vec![group; 64]});
        for (path, expected, attempts) in [
            ("$.groups[*][?$.groups]", 192, 0),
            ("$.groups[*][?$.absent]", 0, 0),
            ("$.groups[*][?$.groups && $.groups]", 192, 0),
            // Membership is not one of the six comparisons, so it is never classified.
            ("$.groups[*][?@.qty in [6,7,8]]", 192, 0),
            ("$.groups[*][?@.qty > 5 && @.qty in [6,7,8]]", 192, 1),
            ("$.groups[*][?@.children[?@.v in [1,2]]]", 192, 0),
            ("$.groups[*][?@.qty == \"7\"]", 0, 1),
            ("$.groups[*][?@.children[?@.v > $.groups]]", 0, 1),
            ("$.groups[*][?@.qty > 5 && @.qty < 9 && @.qty != 8]", 192, 3),
        ] {
            let query = compile(path).unwrap();
            FILTER_CLASSIFICATIONS.with(|count| count.set(0));
            let out = PathCalculator::<DummyTrackerGenerator>::create(&query).calc(&doc);
            assert_eq!(out.len(), expected, "{path}");
            assert_eq!(
                FILTER_CLASSIFICATIONS.with(std::cell::Cell::get),
                attempts,
                "{path}"
            );
        }
    }

    #[test]
    fn every_comparison_of_a_query_is_cached() {
        use super::{
            CachedComparison, DummyTrackerGenerator, PTrackerGenerator, PathCalculator,
            PathCalculatorData, ValueRef, FILTER_CLASSIFICATIONS,
        };
        // A rejected filter on one level no longer hides a cacheable filter on the next.
        let item = |s: &str, ks: &[i64]| {
            serde_json::json!({
                "s": s,
                "b": ks.iter().map(|k| serde_json::json!({"k": k, "v": k * 10})).collect::<Vec<_>>()
            })
        };
        let doc = serde_json::json!({
            "a": [item("x", &[0, 2, 3]), item("y", &[5]), item("x", &[1, 4])]
        });
        let path = r#"$.a[?@.s == "x"].b[?@.k > 1].v"#;
        let query = compile(path).unwrap();
        let calc = PathCalculator::<PTrackerGenerator>::create(&query);
        let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
        FILTER_CLASSIFICATIONS.with(|count| count.set(0));
        let _ = calc.calc_internal(query.pest_root(), ValueRef::Borrowed(&doc), None, &mut data);
        let got: Vec<_> = data.results.iter().map(|r| r.res.inner_cloned()).collect();
        assert_eq!(got, [20, 30, 40].map(serde_json::Value::from));
        assert_eq!(FILTER_CLASSIFICATIONS.with(std::cell::Cell::get), 2);
        let caches = data.caches.borrow();
        assert!(matches!(
            caches.comparisons[0],
            CachedComparison::Unsupported { .. }
        ));
        assert!(matches!(
            caches.comparisons[1],
            CachedComparison::Ready {
                rhs: 1,
                operator: super::Rule::gt,
                ..
            }
        ));
        assert!(matches!(caches.comparisons[2], CachedComparison::Empty));
        drop(caches);

        // More comparisons than slots: the rest use the interpreter, with the same result.
        let row = serde_json::json!({"a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6});
        let doc = serde_json::json!([row, row, {"a": 1}]);
        let query =
            compile("$[?@.a == 1 && @.b == 2 && @.c == 3 && @.d == 4 && @.e == 5 && @.f > 5]")
                .unwrap();
        FILTER_CLASSIFICATIONS.with(|count| count.set(0));
        let out = PathCalculator::<DummyTrackerGenerator>::create(&query).calc(&doc);
        assert_eq!(out.len(), 2);
        assert_eq!(
            FILTER_CLASSIFICATIONS.with(std::cell::Cell::get),
            super::COMPARISON_SLOTS
        );
    }

    #[test]
    fn cached_integer_comparisons_match_the_interpreter() {
        use super::{CachedComparison, PTrackerGenerator, PathCalculator, PathCalculatorData};
        use super::{DummyTrackerGenerator, ValueRef};
        // A parenthesized literal is not cached, so it is evaluated by the interpreter.
        let values = [
            serde_json::json!(i64::MIN),
            serde_json::json!(i64::MIN + 1),
            serde_json::json!(-3_000_000_000_i64),
            serde_json::json!(-1),
            serde_json::json!(0),
            serde_json::json!(2_147_483_648_i64),
            serde_json::json!(3_000_000_000_i64),
            serde_json::json!(i64::MAX),
            serde_json::json!(u64::MAX),
            serde_json::json!(-9.223_372_036_854_776e18),
            serde_json::json!(3e9),
            serde_json::json!("3000000000"),
            serde_json::json!(null),
        ];
        let doc =
            serde_json::Value::Array(values.iter().map(|v| serde_json::json!({"n": v})).collect());
        for literal in [
            "3000000000",
            "-3000000000",
            "+3000000000",
            "2147483648",
            "-2147483649",
            "9223372036854775807",
            "-9223372036854775807",
            "-9223372036854775808",
            "9223372036854775808",
            "0",
            "-0",
        ] {
            for op in ["==", "!=", "<", "<=", ">", ">="] {
                let cached = format!("$[?@.n {op} {literal}].n");
                let interpreted = format!("$[?@.n {op} ({literal})].n");
                let run = |path: &str| {
                    let query = compile(path).unwrap();
                    PathCalculator::<DummyTrackerGenerator>::create(&query)
                        .calc(&doc)
                        .iter()
                        .map(ValueRef::inner_cloned)
                        .collect::<Vec<_>>()
                };
                assert_eq!(run(&cached), run(&interpreted), "{cached}");
            }
            let path = format!("$[?@.n > {literal}]");
            let query = compile(&path).unwrap();
            let calc = PathCalculator::<PTrackerGenerator>::create(&query);
            let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
            let _ =
                calc.calc_internal(query.pest_root(), ValueRef::Borrowed(&doc), None, &mut data);
            // The interpreter turns these two into floats, so they are not cached.
            let expect_ready = !matches!(literal, "-9223372036854775808" | "9223372036854775808");
            assert_eq!(
                matches!(
                    data.caches.borrow().comparisons[0],
                    CachedComparison::Ready { .. }
                ),
                expect_ready,
                "{literal}"
            );
        }
    }

    #[test]
    fn tiny_containers_reuse_one_leaf_across_the_query() {
        use super::{DummyTrackerGenerator, PathCalculator, FILTER_CLASSIFICATIONS};
        let row = serde_json::json!([{"qty": 7}, {"qty": 3}]);
        let doc = serde_json::Value::Array(vec![row; 64]);
        let query = compile("$[*][?@.qty > 5 && @.qty in [6,7,8]]").unwrap();
        FILTER_CLASSIFICATIONS.with(|count| count.set(0));
        assert_eq!(
            PathCalculator::<DummyTrackerGenerator>::create(&query)
                .calc(&doc)
                .len(),
            64
        );
        assert_eq!(FILTER_CLASSIFICATIONS.with(std::cell::Cell::get), 1);
    }

    #[test]
    fn root_operand_cache_survives_a_cached_leaf() {
        use super::{PTrackerGenerator, PathCalculator, PathCalculatorData, ValueRef};

        // A multi-candidate filter enables the `$` operand cache for the rest of the query,
        // also when its first comparison is cached: the later filter sees one candidate per
        // container, so it cannot enable the cache itself.
        crate::json_node::setup_ijson_tests();
        for value in [serde_json::json!(true), serde_json::json!(1)] {
            let doc: ijson::IValue = serde_json::from_value(serde_json::json!({
                "featured": "s1",
                "orders": [
                    {"open": value, "lines": [{"sku": "s0"}]},
                    {"open": value, "lines": [{"sku": "s1"}]},
                    {"open": value, "lines": [{"sku": "s1"}]}
                ]
            }))
            .unwrap();
            let path = format!("$.orders[?@.open == {value}].lines[?@.sku == $.featured].sku");
            let query = compile(&path).unwrap();
            let calculator = PathCalculator::<PTrackerGenerator>::create(&query);
            let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
            let _ = calculator.calc_internal(
                query.pest_root(),
                ValueRef::Borrowed(&doc),
                None,
                &mut data,
            );
            assert_eq!(data.results.len(), 2);
            assert_eq!(data.root_cache.as_ref().map(|cache| cache.len()), Some(1));
        }
    }

    #[test]
    fn signed_numeric_filter_literals_use_the_interpreters_conversion() {
        use super::{DummyTrackerGenerator, PathCalculator};
        let doc = serde_json::json!({"values": [-3, -1.5, 0, 3], "compare": true});
        for literal in [
            "-3",
            "-1.5",
            "+0",
            "-0",
            "+3",
            "-9223372036854775808",
            "+9223372036854775808",
        ] {
            let path = format!("$.values[?@ >= {literal}]");
            let query = compile(&path).unwrap();
            let filter = query
                .pest_root()
                .find(|p| p.as_rule() == super::Rule::filter)
                .unwrap();
            assert!(super::lower_filter(&filter).is_some(), "{path}");
            let fallback = format!("$.values[?@ >= {literal} && $.compare]");
            let interpreted = compile(&fallback).unwrap();
            let fast = PathCalculator::<DummyTrackerGenerator>::create(&query).calc(&doc);
            let slow = PathCalculator::<DummyTrackerGenerator>::create(&interpreted).calc(&doc);
            assert!(
                fast.iter()
                    .map(|value| value.as_ref())
                    .eq(slow.iter().map(|value| value.as_ref())),
                "{path}"
            );
        }
    }

    #[test]
    fn deeply_nested_filters_stay_on_the_interpreter() {
        use super::{DummyTrackerGenerator, PathCalculator};

        // Logical negation and grouping continue to run through the interpreter.
        for (nots, groups) in [(1, 0), (16, 0), (17, 0), (1, 15), (1, 16)] {
            let path = format!(
                "$.a[?{}{}@.x{}]",
                "!".repeat(nots),
                "(".repeat(groups),
                ")".repeat(groups)
            );
            let query = compile(&path).unwrap();
            let filter = query
                .pest_root()
                .find(|pair| pair.as_rule() == super::Rule::filter)
                .unwrap();
            let fast = super::lower_filter(&filter);
            assert_eq!(
                fast.is_some(),
                nots + groups <= super::MAX_LOWERED_DEPTH,
                "{nots}"
            );
            let doc = serde_json::json!({"a": [{"x": 1}, {"y": 2}]});
            let expected = if nots % 2 == 1 { "y" } else { "x" };
            let found = PathCalculator::<DummyTrackerGenerator>::create(&query).calc(&doc);
            assert_eq!(found.len(), 1, "{nots}");
            assert!(found[0].as_ref().get(expected).is_some(), "{nots}");
        }
    }

    #[test]
    fn root_operand_cache_skips_oversized_lists_without_truncating_results() {
        use super::{
            PTrackerGenerator, PathCalculator, PathCalculatorData, TermEvaluationResult, ValueRef,
        };

        crate::json_node::setup_ijson_tests();
        for size in [1024, 1025] {
            let mut limits = vec![1000; size];
            limits[size - 1] = 1;
            let doc: ijson::IValue = serde_json::from_value(serde_json::json!({
                "rows": [{"n": 0}, {"n": 2}],
                "limits": limits,
                "threshold": 1
            }))
            .unwrap();
            let query = compile("$.rows[?@.n > $.limits[*] && $.threshold].n").unwrap();
            let calculator = PathCalculator::<PTrackerGenerator>::create(&query);
            let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
            let _ = calculator.calc_internal(
                query.pest_root(),
                ValueRef::Borrowed(&doc),
                None,
                &mut data,
            );
            let actual: Vec<_> = data.results.iter().map(|r| r.res.inner_cloned()).collect();
            assert_eq!(actual, vec![ijson::IValue::from(2)], "size={size}");
            let cache = data.root_cache.as_ref().unwrap();
            assert_eq!(cache.len(), if size == 1024 { 2 } else { 1 }, "size={size}");
            assert!(cache.values().all(|value| {
                !matches!(value, TermEvaluationResult::NodeList(nodes) if nodes.len() > 1024)
            }));
        }
    }

    #[test]
    fn root_operand_cache_limits_value_and_existence_entries() {
        use super::{PTrackerGenerator, PathCalculator, PathCalculatorData, ValueRef};

        crate::json_node::setup_ijson_tests();
        let doc: ijson::IValue = serde_json::from_value(serde_json::json!({
            "rows": [{"n": 2}, {"n": 3}],
            "threshold": 1
        }))
        .unwrap();
        for count in [64, 65] {
            for (operand, operator, tail, expected) in [
                ("@.n > $.threshold", " && ", "", vec![2, 3]),
                ("$.threshold", " && ", "", vec![2, 3]),
                ("$.absent", " || ", " || @.n == 3", vec![3]),
            ] {
                let filter = vec![operand; count].join(operator);
                let path = format!("$.rows[?{filter}{tail}].n");
                let query = compile(&path).unwrap();
                let calculator = PathCalculator::<PTrackerGenerator>::create(&query);
                let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
                let _ = calculator.calc_internal(
                    query.pest_root(),
                    ValueRef::Borrowed(&doc),
                    None,
                    &mut data,
                );
                let actual: Vec<_> = data.results.iter().map(|r| r.res.inner_cloned()).collect();
                let expected: Vec<_> = expected.into_iter().map(ijson::IValue::from).collect();
                assert_eq!(actual, expected, "{path}");
                assert_eq!(data.root_cache.as_ref().unwrap().len(), 64, "{path}");
            }
        }
    }

    #[test]
    fn breaking_a_visit_skips_later_filter_evaluation() {
        use super::{ControlFlow, PTrackerGenerator, PathCalculator, PathCalculatorData, ValueRef};

        let doc = serde_json::json!([
            {"text": "x", "pattern": "x"},
            {"text": "x", "pattern": "^x$"}
        ]);
        let query = compile("$[?(@.text =~ @.pattern)]").unwrap();
        let calculator = PathCalculator::<PTrackerGenerator>::create(&query);
        let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
        let mut visitor = |_| ControlFlow::Break(());
        data.visitor = Some(&mut visitor);
        assert!(calculator
            .calc_internal(query.pest_root(), ValueRef::Borrowed(&doc), None, &mut data)
            .is_break());
        let cache = data.caches.borrow();
        let regex_cache = cache.regex.as_ref().unwrap();
        assert_eq!(
            regex_cache.search.len() + regex_cache.full.len(),
            1,
            "the second candidate must not be evaluated"
        );
    }

    #[test]
    fn test_compiler_pop_last() {
        let query = compile("$.foo");
        assert_eq!(
            query.unwrap().pop_last().unwrap(),
            ("foo".to_string(), JsonPathToken::String)
        );
    }

    #[test]
    fn test_compiler_pop_last_number() {
        let query = compile("$.[1]");
        assert_eq!(
            query.unwrap().pop_last().unwrap(),
            ("1".to_string(), JsonPathToken::Number)
        );
    }

    #[test]
    fn test_compiler_pop_last_string_bracket_notation() {
        let query = compile("$.[\"foo\"]");
        assert_eq!(
            query.unwrap().pop_last().unwrap(),
            ("foo".to_string(), JsonPathToken::String)
        );
    }

    #[test]
    fn test_compiler_pop_last_escaped_backslash() {
        let query = compile(r#"$["\\"]"#);
        assert_eq!(
            query.unwrap().pop_last().unwrap(),
            ("\\".to_string(), JsonPathToken::String)
        );
    }

    #[test]
    fn test_compiler_pop_last_escaped_double_backslash() {
        let query = compile(r#"$["\\\\"]"#);
        assert_eq!(
            query.unwrap().pop_last().unwrap(),
            ("\\\\".to_string(), JsonPathToken::String)
        );
    }

    #[test]
    fn test_compiler_pop_last_escaped_quote() {
        let query = compile(r#"$["\""]"#);
        assert_eq!(
            query.unwrap().pop_last().unwrap(),
            ("\"".to_string(), JsonPathToken::String)
        );
    }

    #[test]
    fn test_pop_last_object_key_accepts_dot_field() {
        let mut query = compile("$.foo").unwrap();
        assert_eq!(query.pop_last_object_key(), Some("foo".to_string()));
        assert_eq!(query.pop_last_object_key(), None);
    }

    #[test]
    fn test_pop_last_object_key_accepts_bracket_string() {
        for (path, expected) in [
            (r#"$["foo"]"#, "foo"),
            ("$['foo']", "foo"),
            (r#"$[""]"#, ""),
            ("$['']", ""),
            (r#"$["0"]"#, "0"),
            ("$['0']", "0"),
        ] {
            let mut query = compile(path).unwrap();
            assert_eq!(
                query.pop_last_object_key(),
                Some(expected.to_string()),
                "path {path}"
            );
        }
    }

    #[test]
    fn test_pop_last_object_key_unescapes_bracket_string() {
        for (path, expected) in [
            (r#"$["\\"]"#, "\\"),
            (r#"$["\""]"#, "\""),
            (r#"$['\'']"#, "'"),
        ] {
            let mut query = compile(path).unwrap();
            assert_eq!(
                query.pop_last_object_key(),
                Some(expected.to_string()),
                "path {path}"
            );
        }
    }

    #[test]
    fn test_pop_last_object_key_peels_a_whole_static_path() {
        let mut query = compile("$.a.b.c").unwrap();
        assert_eq!(query.pop_last_object_key(), Some("c".to_string()));
        assert_eq!(query.pop_last_object_key(), Some("b".to_string()));
        assert_eq!(query.pop_last_object_key(), Some("a".to_string()));
        assert_eq!(query.pop_last_object_key(), None);
    }

    #[test]
    fn test_pop_last_object_key_stops_at_a_descendant_segment() {
        // `$..foo` is `full_scan` + `literal`, so only `foo` peels off.
        let mut query = compile("$..foo").unwrap();
        assert_eq!(query.pop_last_object_key(), Some("foo".to_string()));
        assert_eq!(query.pop_last_object_key(), None);
    }

    #[test]
    fn test_pop_last_object_key_rejects_multi_name_union() {
        // `pop_last` would hand back just the first name here; we must not.
        let mut query = compile("$[\"a\",\"b\"]").unwrap();
        assert_eq!(query.pop_last_object_key(), None);
    }

    #[test]
    fn test_pop_last_object_key_rejects_non_object_key_segments() {
        for path in [
            "$[1]",      // array index
            "$[0,1]",    // index list
            "$[0:2]",    // slice
            "$[0:3:2]",  // slice with step
            "$.*",       // wildcard
            "$..*",      // descendant wildcard
            "$..[0]",    // descendant index
            "$[?(@.a)]", // filter
        ] {
            let mut query = compile(path).unwrap();
            assert_eq!(query.pop_last_object_key(), None, "path {path}");
        }
    }

    #[test]
    fn test_pop_last_object_key_leaves_query_untouched_when_rejected() {
        let mut query = compile("$['a','b'].c").unwrap();
        assert_eq!(query.pop_last_object_key(), Some("c".to_string()));
        // The union is refused, and refusing it must not consume it.
        assert_eq!(query.pop_last_object_key(), None);
        assert_eq!(query.pop_last_object_key(), None);
        assert_eq!(query.size(), 1);
        assert!(!query.is_static());
    }

    #[test]
    fn test_pop_last_object_key_invalidates_cached_size_and_staticness() {
        let mut query = compile("$.a.*").unwrap();
        assert_eq!(query.size(), 2);
        assert!(!query.is_static());
        // Nothing peels off a trailing wildcard, so the cache stays valid.
        assert_eq!(query.pop_last_object_key(), None);
        assert_eq!(query.size(), 2);

        let mut query = compile("$.a.b").unwrap();
        assert_eq!(query.size(), 2);
        assert_eq!(query.pop_last_object_key(), Some("b".to_string()));
        assert_eq!(query.size(), 1, "size must reflect the truncated query");
        assert!(query.is_static());
    }

    #[test]
    fn test_compiler_is_static() {
        let query = compile("$.[\"foo\"]");
        assert!(query.unwrap().is_static());

        let query = compile("$.[\"foo\", \"bar\"]");
        assert!(!query.unwrap().is_static());
    }

    #[test]
    fn static_scanner_saturates_overflowing_indexes() {
        use super::{scan_static_path, DummyTrackerGenerator, PathCalculator, StaticStep};
        for (path, value) in [
            ("$[99999999999999999999]", i64::MAX),
            ("$[-99999999999999999999]", i64::MIN),
        ] {
            let text = &path[2..path.len() - 1];
            assert_eq!(
                scan_static_path(path),
                Some(vec![StaticStep::Index { text, value }]),
                "{path}"
            );
        }
        // Like the pest path, a saturated negative index clamps to the first element.
        let doc = serde_json::json!([1, 2]);
        for (path, expected) in [
            ("$[99999999999999999999]", vec![]),
            ("$[-99999999999999999999]", vec![serde_json::json!(1)]),
        ] {
            let query = compile(path).unwrap();
            let values: Vec<_> = PathCalculator::<DummyTrackerGenerator>::create(&query)
                .calc(&doc)
                .iter()
                .map(|v| v.inner_cloned())
                .collect();
            assert_eq!(values, expected, "{path}");
        }
    }

    #[test]
    fn static_scanner_leaves_a_leading_space_key_to_pest() {
        use super::{scan_static_path, DummyTrackerGenerator, PathCalculator};
        // pest skips whitespace after the opening quote, so `[" a"]` names the key `a`.
        for path in [r#"$[" a"]"#, "$[' a']"] {
            assert_eq!(scan_static_path(path), None, "{path}");
            let doc = serde_json::json!({"a": 1, " a": 2});
            let mut query = compile(path).unwrap();
            assert!(query.is_static(), "{path}");
            let values: Vec<_> = PathCalculator::<DummyTrackerGenerator>::create(&query)
                .calc(&doc)
                .iter()
                .map(|v| v.inner_cloned())
                .collect();
            assert_eq!(values, vec![serde_json::json!(1)], "{path}");
        }
    }

    #[test]
    fn filter_pre_scan_rejects_only_interpreter_filters() {
        use super::filter_needs_interpreter;
        for text in [
            "@.qty in [6,7,8]",
            "@.x > 1 && @.tags anyof [\"x\"]",
            "@..x",
            "@.tags[*]",
            "@.score > $.threshold",
            "length(@.name) == 2",
            "count (@.a) > 1",
            "@.name =~ \"a.*\"",
            "@.a.length() > 1",
            "@.a == 1 && search(@.b, \"x\")",
            // The quote after an even run of backslashes closes the string.
            "@.a == \"x\\\\\" && @.b > $.c",
        ] {
            assert!(filter_needs_interpreter(text), "{text}");
        }
        for text in [
            "@.a > 1",
            "@.a > 1 && (@.b < 2 || !(@.c))",
            "@['k'] == \"$5 (x)~\"",
            "@.a == 'it\\'s $'",
            "@.a == \"q\\\"$\"",
            "@[0] != null",
            "@.qty > -1",
            "@.qty == true",
            "@['a,b'] != 'a*b'",
        ] {
            assert!(!filter_needs_interpreter(text), "{text}");
        }
    }

    #[test]
    fn test_compiler_size() {
        let query = compile("$.[\"foo\"]");
        assert_eq!(query.unwrap().size(), 1);

        let query = compile("$.[\"foo\"].bar");
        assert_eq!(query.unwrap().size(), 2);

        let query = compile("$.[\"foo\"].bar[1]");
        assert_eq!(query.unwrap().size(), 3);
    }
}

#[cfg(test)]
mod path_cache_tests {
    use super::{
        compile, path_cache_stats, QueryRoot, PATH_CACHE_ENTRIES, PATH_CACHE_MAX_ENTRY_BYTES,
        PATH_CACHE_MAX_PATH_BYTES,
    };
    use serde_json::{json, Value};

    // Each test runs on its own thread, so each starts with an empty cache.

    fn doc() -> Value {
        json!({"items": [
            {"qty": 1, "name": "a", "k y": 1},
            {"qty": 7, "name": "b"},
            {"qty": 9, "name": "c"}
        ]})
    }

    fn calc<'j>(q: &super::Query<'_>, doc: &'j Value) -> Vec<super::ValueRef<'j, Value>> {
        super::PathCalculator::<super::DummyTrackerGenerator>::create(q).calc(doc)
    }

    /// Evaluate as the entry points that take the query by value (`calc_once` and the
    /// others RedisJSON calls) do: an admitted path is built and inserted here.
    fn calc_owned(mut q: super::Query<'_>, doc: &Value) -> Vec<Value> {
        q.take_admission();
        calc(&q, doc)
            .into_iter()
            .map(|v| v.inner_cloned())
            .collect()
    }

    fn get(path: &str, doc: &Value) -> Vec<Value> {
        calc_owned(compile(path).unwrap(), doc)
    }

    #[test]
    fn a_path_enters_on_its_second_evaluation() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        // First sight: the pest tree, nothing built for the cache.
        assert!(matches!(compile(path).unwrap().root, QueryRoot::Pest(_)));
        // A second compile without evaluation leaves the admission ring unchanged.
        let q = compile(path).unwrap();
        assert!(matches!(q.root, QueryRoot::Pest(_)));
        assert!(q.admit);
        drop(q);
        let second = path_cache_stats();
        assert_eq!((second.hits, second.misses, second.inserts), (0, 2, 0));
        assert_eq!(second.entries, 0);
        // Only the second by-value evaluation can build this path.
        assert_eq!(get(path, &doc), vec![json!("b"), json!("c")]);
        assert_eq!(path_cache_stats().entries, 0);
        assert_eq!(get(path, &doc), vec![json!("b"), json!("c")]);
        let third = path_cache_stats();
        assert_eq!((third.hits, third.misses, third.inserts), (0, 4, 1));
        for _ in 0..3 {
            assert!(matches!(compile(path).unwrap().root, QueryRoot::Ir(_)));
            assert_eq!(get(path, &doc), vec![json!("b"), json!("c")]);
        }
        let later = path_cache_stats();
        assert_eq!((later.hits, later.misses, later.inserts), (6, 4, 1));
        assert_eq!((later.entries, later.bytes), (1, third.bytes));
    }

    #[test]
    fn failed_object_key_pop_preserves_admission() {
        let path = "$.items[*]";
        let doc = doc();
        let first = get(path, &doc);
        let mut admitted = compile(path).unwrap();
        assert_eq!(admitted.pop_last_object_key(), None);
        assert_eq!(calc_owned(admitted, &doc), first);
        assert!(matches!(compile(path).unwrap().root, QueryRoot::Ir(_)));
    }

    #[test]
    fn a_path_compiled_once_is_never_lowered() {
        let doc = doc();
        for i in 0..1000 {
            let path = format!("$.items[?(@.qty>{i})].name");
            assert_eq!(
                get(&path, &doc).len(),
                [1, 7, 9].iter().filter(|q| **q > i).count()
            );
        }
        let stats = path_cache_stats();
        assert_eq!((stats.hits, stats.misses, stats.inserts), (0, 1000, 0));
        assert_eq!(stats.entries, 0);
    }

    #[test]
    fn cold_short_circuit_does_not_lower_the_whole_filter() {
        let path = "$.items[?(@.qty == 0 && @.unused == 4 && @.another == 1 && @.last == 2)]";
        let doc = doc();
        super::CACHED_FILTER_LOWERING_CALLS.with(|count| count.set(0));
        assert!(get(path, &doc).is_empty());
        assert_eq!(
            super::CACHED_FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
            0
        );
        assert!(get(path, &doc).is_empty());
        assert_eq!(
            super::CACHED_FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
            1
        );
        assert!(get(path, &doc).is_empty());
        assert_eq!(
            super::CACHED_FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
            1
        );
    }

    #[test]
    fn compiling_without_evaluating_builds_nothing() {
        // Neither compilation records an evaluation.
        for i in 0..1000 {
            let path = format!("$.items[?(@.qty>{i})].name");
            for _ in 0..2 {
                assert!(matches!(compile(&path).unwrap().root, QueryRoot::Pest(_)));
            }
        }
        let stats = path_cache_stats();
        assert_eq!((stats.hits, stats.misses, stats.inserts), (0, 2000, 0));
        assert_eq!((stats.entries, stats.bytes), (0, 0));
    }

    #[test]
    fn static_paths_projections_and_errors_stay_out() {
        let doc = doc();
        assert_eq!(get("$.items[1].name", &doc), vec![json!("b")]);
        assert!(compile("$.items.length()").unwrap().is_projection());
        assert!(compile("$.items[?(@.qty>").is_err());
        assert!(compile("$.items[?(@.qty>").is_err());
        // An interpreted filter (`$` operand) keeps its pest tree and is not cached.
        let q = compile("$.items[?(@.qty>$.items[0].qty)].name").unwrap();
        assert!(matches!(q.root, QueryRoot::Pest(_)));
        let stats = path_cache_stats();
        assert_eq!((stats.hits, stats.inserts, stats.entries), (0, 0, 0));
    }

    #[test]
    fn spellings_of_one_path_are_separate_entries() {
        let doc = doc();
        let spellings = [
            "$.items[?(@.qty>5)].name",
            "$.items[?(@.qty > 5)].name",
            "$.items[?( @.qty>5 )].name",
            "$.items[?@.qty>5].name",
            "$.items[?(@['qty']>5)].name",
            "$.items[?(@[\"qty\"]>5)].name",
            "$.items[?(@.qty>5)]['name']",
            "$.items[?(@.qty>5)][\"name\"]",
            "$['items'][?(@.qty>5)].name",
            "$ .items[?(@.qty>5)].name",
        ];
        for round in 0..5usize {
            for path in spellings {
                assert_eq!(get(path, &doc), vec![json!("b"), json!("c")], "{path}");
            }
            // Round 0 is every spelling's first sight, round 1 inserts it, then it hits.
            let stats = path_cache_stats();
            assert_eq!(stats.entries, if round < 1 { 0 } else { spellings.len() });
            assert_eq!(
                stats.hits as usize,
                round.saturating_sub(1) * spellings.len()
            );
        }
        // One byte apart is another path with another result.
        assert_eq!(
            get("$.items[?(@.qty>6)].name", &doc),
            vec![json!("b"), json!("c")]
        );
        assert_eq!(get("$.items[?(@.qty>7)].name", &doc), vec![json!("c")]);
        assert_eq!(
            get("$.items[?(@.qty>=7)].name", &doc),
            vec![json!("b"), json!("c")]
        );
        assert_eq!(get("$.items[?(@.qty<7)].name", &doc), vec![json!("a")]);
        // A quoted key is the key as written; `.k y` is not that key.
        assert_eq!(get("$.items[?(@['k y']==1)].name", &doc), vec![json!("a")]);
        assert_eq!(get("$.items[*]['k y']", &doc), vec![json!(1)]);
    }

    #[test]
    fn hash_match_checks_the_path_bytes() {
        let doc = doc();
        let a = "$.items[?(@.qty>5)].name";
        let b = "$.items[?(@.qty<5)].name";
        for _ in 0..2 {
            assert_eq!(get(a, &doc), vec![json!("b"), json!("c")]);
        }
        // Simulate a collision without depending on the hash implementation.
        super::PATH_CACHE_SLOTS.with(|table| {
            let mut table = table.borrow_mut();
            assert_eq!(&*table.slots[0].path, a);
            table.hashes[0] = super::path_cache_hash(b);
        });
        for _ in 0..3 {
            assert_eq!(get(b, &doc), vec![json!("a")]);
        }
        assert!(matches!(compile(b).unwrap().root, QueryRoot::Ir(_)));
        assert_eq!(path_cache_stats().entries, 2);
    }

    #[test]
    fn reusing_a_rejected_ring_slot_can_admit_a_supported_path() {
        let doc = doc();
        let rejected = "$.items[?(@.qty in [7, 9])]";
        for _ in 0..2 {
            assert_eq!(get(rejected, &doc).len(), 2);
        }
        let stats = path_cache_stats();
        assert_eq!(stats.rejected, 1);
        assert_eq!(stats.entries, 0);

        // Visit 63 new hashes once, then replace the rejected slot on the next sighting.
        for n in 0..super::PATH_CACHE_ENTRIES - 1 {
            let path = format!("$.items[?(@.qty>{n})].name");
            get(&path, &doc);
        }
        let supported = "$.items[*].name";
        for _ in 0..2 {
            assert_eq!(get(supported, &doc).len(), 3);
        }
        assert_eq!(path_cache_stats().inserts, 1);
        assert!(matches!(compile(supported).unwrap().root, QueryRoot::Ir(_)));
    }

    #[test]
    fn the_cache_is_bounded_and_evicts() {
        let doc = doc();
        let capacity = PATH_CACHE_ENTRIES;
        let path = |i: usize| format!("$.items[?(@.qty>{i})].name");
        let expected = |i: usize| -> Vec<Value> {
            [(1, "a"), (7, "b"), (9, "c")]
                .iter()
                .filter(|(qty, _)| *qty > i)
                .map(|(_, name)| json!(name))
                .collect()
        };
        // Up to the capacity, every path stays: no eviction, all hits from the third pass.
        for pass in 0..5usize {
            for i in 0..capacity {
                assert_eq!(get(&path(1000 + i), &doc), expected(1000 + i));
            }
            let stats = path_cache_stats();
            assert_eq!(stats.evictions, 0);
            assert_eq!(stats.entries, if pass < 1 { 0 } else { capacity });
            assert_eq!(stats.hits as usize, pass.saturating_sub(1) * capacity);
        }
        // A hit on the oldest entry must protect it when the next insertion evicts a path.
        get(&path(1000), &doc);
        get(&path(900), &doc);
        get(&path(900), &doc);
        assert!(matches!(
            compile(&path(1000)).unwrap().root,
            QueryRoot::Ir(_)
        ));
        assert!(matches!(
            compile(&path(1001)).unwrap().root,
            QueryRoot::Pest(_)
        ));
        for round in 0..3 {
            for i in 0..10 * capacity {
                assert_eq!(get(&path(i % 12 + round), &doc), expected(i % 12 + round));
                // Three times in a row, so the path is inserted and something is evicted.
                for _ in 0..3 {
                    assert_eq!(get(&path(i), &doc), expected(i), "{i}");
                }
                let stats = path_cache_stats();
                assert!(stats.entries <= capacity);
                assert!(stats.bytes <= stats.entries * PATH_CACHE_MAX_ENTRY_BYTES);
                assert_eq!(stats.inserts - stats.evictions, stats.entries as u64);
            }
        }
        let stats = path_cache_stats();
        assert!(stats.evictions > 20 * capacity as u64);
        assert!(stats.hits > 0);
        // An evicted path compiles again and gives the same result.
        assert_eq!(get(&path(8), &doc), vec![json!("c")]);
    }

    #[test]
    fn long_and_large_paths_are_not_cached() {
        let doc = doc();
        let long = format!(
            "$.items[?(@.qty>5)].name{}",
            " ".repeat(PATH_CACHE_MAX_PATH_BYTES)
        );
        for _ in 0..3 {
            assert_eq!(get(&long, &doc), vec![json!("b"), json!("c")]);
        }
        assert_eq!(path_cache_stats().entries, 0);
        // Short to write, large in owned form: 80 wildcards.
        let wide = format!("$.items{}", "[*]".repeat(80));
        assert!(wide.len() <= PATH_CACHE_MAX_PATH_BYTES);
        // The second evaluation is admitted and refused; later ones are not lowered again.
        for _ in 0..5 {
            assert!(get(&wide, &doc).is_empty());
        }
        let stats = path_cache_stats();
        assert_eq!((stats.entries, stats.hits, stats.oversize), (0, 0, 1));
    }

    #[test]
    fn a_path_without_owned_form_is_lowered_once() {
        let doc = doc();
        // The interpreter handles membership filters.
        let path = "$.items[?(@.qty in [7, 9])].name";
        for _ in 0..6 {
            assert!(matches!(compile(path).unwrap().root, QueryRoot::Pest(_)));
            assert_eq!(get(path, &doc), vec![json!("b"), json!("c")]);
        }
        let stats = path_cache_stats();
        assert_eq!((stats.misses, stats.rejected, stats.entries), (12, 1, 0));
    }

    #[test]
    fn popping_a_cached_negative_zero_preserves_the_index_text() {
        let path = "$.items[*][-0]";
        let doc = json!({"items": [[1], [2]]});
        for _ in 0..2 {
            assert_eq!(get(path, &doc), vec![json!(1), json!(2)]);
        }
        let mut cached = compile(path).unwrap();
        assert!(matches!(cached.root, QueryRoot::Ir(_)));
        assert_eq!(
            cached.pop_last(),
            Some(("-0".into(), super::JsonPathToken::Number))
        );
    }

    #[test]
    fn popping_a_cached_query_leaves_the_cache_entry_whole() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        let _ = get(path, &doc);
        // An admitted query that is popped before it is evaluated inserts nothing.
        let mut q = compile(path).unwrap();
        assert_eq!(q.pop_last_object_key(), Some("name".to_string()));
        assert_eq!(calc_owned(q, &doc).len(), 2);
        assert_eq!(path_cache_stats().entries, 0);
        let _ = get(path, &doc);
        let mut q = compile(path).unwrap();
        assert!(matches!(q.root, QueryRoot::Ir(_)));
        assert_eq!(q.size(), 3);
        assert_eq!(q.pop_last_object_key(), Some("name".to_string()));
        assert_eq!(q.size(), 2);
        assert_eq!(calc(&q, &doc).len(), 2);
        let mut q = compile(path).unwrap();
        assert!(matches!(q.root, QueryRoot::Ir(_)));
        assert_eq!(q.size(), 3);
        assert!(!q.is_static());
        assert_eq!(get(path, &doc), vec![json!("b"), json!("c")]);
    }

    #[test]
    fn a_trailing_recursive_descent_skips_scalars_like_the_interpreter() {
        // Popping `name` from `$..name` leaves `..` last, which selects containers only.
        let doc = doc();
        let path = "$..name";
        let popped = |q: &mut super::Query<'_>| {
            assert_eq!(q.pop_last_object_key(), Some("name".to_string()));
            calc(q, &doc)
                .into_iter()
                .map(|v| v.inner_cloned())
                .collect::<Vec<_>>()
        };
        let mut pest = compile(path).unwrap();
        assert!(matches!(pest.root, QueryRoot::Pest(_)));
        let expected = popped(&mut pest);
        assert_eq!(expected.len(), 5); // the root, `items` and its three objects
        for _ in 0..2 {
            let _ = get(path, &doc);
        }
        let mut ir = compile(path).unwrap();
        assert!(matches!(ir.root, QueryRoot::Ir(_)));
        assert_eq!(popped(&mut ir), expected);
    }

    #[test]
    fn inspecting_then_evaluating_unique_paths_leaves_the_cache_empty() {
        let doc = doc();
        for n in 0..128 {
            let path = format!("$.items[?(@.qty>{n})].name");
            assert!(!compile(&path).unwrap().is_projection());
            assert_eq!(
                get(&path, &doc).len(),
                [1, 7, 9].into_iter().filter(|v| *v > n).count()
            );
        }
        let stats = path_cache_stats();
        assert_eq!(
            (
                stats.misses,
                stats.hits,
                stats.inserts,
                stats.evictions,
                stats.entries
            ),
            (256, 0, 0, 0, 0)
        );
    }

    #[test]
    fn clones_do_not_repeat_rejected_lowering() {
        let doc = doc();
        let path = "$.items[?(@.qty in [7, 9])].name";
        let expected = get(path, &doc);
        let q = compile(path).unwrap();
        for _ in 0..4 {
            assert_eq!(calc_owned(q.clone(), &doc), expected);
        }
        let stats = path_cache_stats();
        assert_eq!((stats.entries, stats.inserts, stats.rejected), (0, 0, 1));
    }

    #[test]
    fn clones_of_an_admitted_query_insert_the_path_once() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        let _ = compile(path).unwrap();
        let q = compile(path).unwrap();
        assert!(q.admit);
        // `PathCalculator::create` borrows the query and does not admit.
        assert_eq!(calc(&q, &doc).len(), 2);
        assert_eq!(path_cache_stats().entries, 0);
        for _ in 0..4 {
            assert_eq!(calc_owned(q.clone(), &doc).len(), 2);
        }
        let stats = path_cache_stats();
        assert_eq!((stats.inserts, stats.entries, stats.rejected), (1, 1, 0));
        assert!(matches!(compile(path).unwrap().root, QueryRoot::Ir(_)));
    }

    #[test]
    fn each_thread_has_its_own_cache() {
        let doc = doc();
        let path = "$.items[*].name";
        for _ in 0..4 {
            assert_eq!(get(path, &doc).len(), 3);
        }
        assert_eq!(path_cache_stats().hits, 2);
        // A query compiled here can be evaluated and dropped on another thread: the owned
        // form is shared through an `Arc` and is immutable.
        let ir = match compile(path).unwrap().root {
            QueryRoot::Ir(ir) => ir,
            _ => panic!("expected the owned form"),
        };
        std::thread::spawn(move || {
            let doc = doc;
            assert_eq!(path_cache_stats().entries, 0);
            let q = super::Query {
                root: QueryRoot::Ir(ir),
                is_static: None,
                size: None,
                projection: None,
                admit: false,
            };
            assert_eq!(calc(&q, &doc).len(), 3);
            for _ in 0..3 {
                assert_eq!(get(path, &doc).len(), 3);
            }
            let stats = path_cache_stats();
            assert_eq!((stats.hits, stats.misses, stats.entries), (1, 2, 1));
        })
        .join()
        .unwrap();
        assert_eq!(path_cache_stats().entries, 1);
    }
}
