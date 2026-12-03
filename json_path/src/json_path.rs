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
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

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

/* Struct that represent a compiled json path query. */
/// Cloning preserves the compiled path while write preparation consumes a copy
/// to peel its object-key suffix. Callers retain the original for validation
/// when preparation finds no writable targets; the path is not parsed again.
/// One segment of a static path (see [`scan_static_path`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticStep<'i> {
    /// `.key`, `['key']` or `["key"]` (without escapes): one object key.
    Key(&'i str),
    /// `[n]` / `.[n]`: one array index. `text` is the index as written (for `pop_last`),
    /// `value` the index parsed exactly as the pest path parses it.
    Index { text: &'i str, value: i64 },
}

/// The segments of a compiled path.
#[derive(Debug, Clone)]
pub enum QueryRoot<'i> {
    /// The pest parse tree (every path the static scanner does not accept).
    Pest(Pairs<'i, Rule>),
    /// A static path (`$`, `$.a.b`, `$[7]`, `$.a['b'][0]`): scanned without pest.
    /// It selects at most one node.
    Static(Vec<StaticStep<'i>>),
}

#[derive(Debug, Clone)]
pub struct Query<'i> {
    // query: QueryElement<'i>
    pub root: QueryRoot<'i>,
    is_static: Option<bool>,
    size: Option<usize>,
    /// For a projection query (e.g. `$.a + 1`, `$arr.length()`) this holds the top-level
    /// `arith_expr` to evaluate; `None` for a plain path. A projection is read-only (it has
    /// no document path) and is evaluated via `PathCalculator::eval_projection` — `root` is
    /// left empty and unused.
    #[allow(dead_code)]
    projection: Option<Pair<'i, Rule>>,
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
    /// Pop the last element from the compiled json path.
    /// For example, if the json path is $.foo.bar then `pop_last`
    /// will return bar and leave the json path query with $.foo
    #[allow(dead_code)]
    pub fn pop_last(&mut self) -> Option<(String, JsonPathToken)> {
        let root = match &mut self.root {
            QueryRoot::Pest(root) => root,
            QueryRoot::Static(steps) => {
                return steps.pop().map(|last| match last {
                    StaticStep::Key(key) => (key.to_string(), JsonPathToken::String),
                    StaticStep::Index { text, .. } => (text.to_string(), JsonPathToken::Number),
                })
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
    static FILTER_LOWERING_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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

/// Recursively build an owned JSON `Value` from an array/object literal parse subtree
/// (e.g. `[1,{"a":2}]`). Used for structured filter operands; compared against the
/// document value via the cross-type `is_equal`.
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
                it.map(|e| serde_json::to_value(&e).unwrap_or(Value::Null))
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

pub(crate) fn compile(path: &str) -> Result<Query<'_>, QueryCompilationError> {
    if let Some(steps) = scan_static_path(path) {
        return Ok(Query {
            root: QueryRoot::Static(steps),
            is_static: None,
            size: None,
            projection: None,
        });
    }
    compile_with_pest(path)
}

pub(crate) fn compile_with_pest(path: &str) -> Result<Query<'_>, QueryCompilationError> {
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
                QueryClass::Path(root) => Ok(Query {
                    root: QueryRoot::Pest(root),
                    is_static: None,
                    size: None,
                    projection: None,
                }),
                QueryClass::Projection => Ok(Query {
                    root: QueryRoot::Pest(empty),
                    is_static: None,
                    size: None,
                    projection: Some(expr),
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

/// Deepest `!` / parenthesis nesting the filter fast path lowers (see `lower_filter_at`).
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
enum FastStep<'i> {
    Key(Cow<'i, str>),
    Index(i64),
}

/// A filter operand the fast path evaluates without the interpreter.
#[derive(Debug)]
enum FastOperand<'i, 'j, S: SelectValue> {
    /// `@` followed by zero or more single-key / single-index steps.
    Current(Vec<FastStep<'i>>),
    /// A scalar literal, parsed once per container (number, string, bool, null).
    Const(TermEvaluationResult<'i, 'j, S>),
}

/// A `single_filter` lowered once per container.
#[derive(Debug)]
enum FastTest<'i, 'j, S: SelectValue> {
    /// A bare `@` query: true when it selects a node.
    Exists(Vec<FastStep<'i>>),
    /// `lhs op rhs`.
    Compare(FastOperand<'i, 'j, S>, FastCmp, FastOperand<'i, 'j, S>),
}

/// One operand of `&&` / `||` in a lowered filter.
#[derive(Debug)]
enum FastNode<'i, 'j, S: SelectValue> {
    Test(FastTest<'i, 'j, S>),
    /// A parenthesized filter, `(...)`.
    Group(FastFilter<'i, 'j, S>),
    /// `!` applied to a test or a parenthesized filter.
    Not(Box<FastNode<'i, 'j, S>>),
}

/// A filter whose tests compare singular `@` queries and scalar literals, joined by
/// `&&`, `||`, `!` and parentheses. It is built once per filtered container ("lowered")
/// from the parse tree, so evaluating a candidate walks no parse pairs, builds no
/// sub-query context and re-parses no literal. Anything else (`$`, functions,
/// arithmetic, methods, regex, set operators, array/object literals, non-singular `@`
/// queries) is not lowered and the whole filter runs through the interpreter unchanged.
/// `groups` is the filter in disjunctive form: OR over groups, AND within a group,
/// which is exactly the AND-before-OR precedence of `evaluate_filter`.
#[derive(Debug)]
struct FastFilter<'i, 'j, S: SelectValue> {
    groups: Vec<Vec<FastNode<'i, 'j, S>>>,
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

/// A rejected filter depends only on the parse tree, even when a nested subquery
/// changes the document root. Most queries reject at most one filter.
#[derive(Default)]
enum RejectedFilters {
    #[default]
    None,
    One(usize),
    #[allow(
        clippy::box_collection,
        reason = "Keep the first rejected span inline and the usual query cache small"
    )]
    Multiple(Box<HashSet<usize>>),
}

impl RejectedFilters {
    fn contains(&self, span: usize) -> bool {
        match self {
            Self::None => false,
            Self::One(first) => *first == span,
            Self::Multiple(spans) => spans.contains(&span),
        }
    }

    fn insert(&mut self, span: usize) {
        match self {
            Self::None => *self = Self::One(span),
            Self::One(first) => *self = Self::Multiple(Box::new(HashSet::from([*first, span]))),
            Self::Multiple(spans) => {
                spans.insert(span);
            }
        }
    }
}

/// One allocation shared by every evaluation context of the same compiled query.
#[derive(Default)]
struct QueryCaches {
    regex: RegexCache,
    literals: HashMap<usize, Rc<Value>>,
    rejected_filters: RejectedFilters,
}

struct PathCalculatorData<'v, 'i, S: SelectValue, UPT: UserPathTracker> {
    results: Vec<CalculationResult<'i, S, UPT>>,
    visitor: Option<&'v mut dyn FnMut(CalculationResult<'i, S, UPT>) -> ControlFlow<()>>,
    root: ValueRef<'i, S>,
    /// Constant regexes, materialized literals and filter eligibility are invariant
    /// across all `@` and `$` subqueries. Literal and filter spans are query-global.
    caches: Rc<RefCell<QueryCaches>>,
    /// Root operands are invariant only within this context; `@` subqueries change the root.
    /// multi-match cache hits clone the vector; share it if copying becomes a bottleneck.
    /// Once this context visits a multi-candidate filter, later uses of the same
    /// root operand can reuse the result, even in a one-member container.
    /// Boxing keeps uncached subquery contexts small.
    #[allow(clippy::box_collection, reason = "Shrink uncached subquery contexts")]
    root_cache: Option<Box<HashMap<usize, TermEvaluationResult<'static, 'i, S>>>>,
    /// A multi-candidate filter has run in this context. Allocate `root_cache`
    /// only when an eligible root operand is first stored.
    cache_root_operands: bool,
}

impl<'v, 'i, S: SelectValue, UPT: UserPathTracker> PathCalculatorData<'v, 'i, S, UPT> {
    fn cache_root_result(&mut self, key: usize, result: &TermEvaluationResult<'static, 'i, S>) {
        const MAX_ENTRIES: usize = 64;
        const MAX_NODES: usize = 1024;
        if !self.cache_root_operands
            || matches!(result, TermEvaluationResult::NodeList(nodes) if nodes.len() > MAX_NODES)
        {
            return;
        }
        let cache = self.root_cache.get_or_insert_with(Default::default);
        if cache.len() < MAX_ENTRIES {
            cache.insert(key, result.clone());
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
            caches: Rc::default(),
            root_cache: None,
            cache_root_operands: false,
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
            cache_root_operands: false,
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
        if i >= 0 {
            (i as usize).min(n)
        } else {
            (i + n as i64).max(0) as usize
        }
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
        s.parse::<usize>().unwrap_or(usize::MAX)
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
                    .literals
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
        let term1_val = self.evaluate_arith_expr(term1, json.clone(), calc_data);
        trace_user_data!("evaluate_single_filter term1_val {:?}", &term1_val);
        if let Some(op) = op {
            trace!("evaluate_single_filter op {:?}", &op);
            let Some(term2) = curr.next() else {
                trace!("evaluate_single_filter: missing second term");
                return false;
            };
            trace_user_data!("evaluate_single_filter term2 {:?}", &term2);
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
            match term1_val {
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

    /// Lower one filter operand (an `arith_expr`) when it is a bare `@` query made of
    /// single keys / single indexes, or a scalar literal. The literal is converted exactly
    /// as `evaluate_single_term` converts it. `None` keeps the filter on the interpreter.
    fn lower_filter_operand<'j, S: SelectValue>(
        expr: Pair<'i, Rule>,
    ) -> Option<FastOperand<'i, 'j, S>> {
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
            // A signed numeric literal follows the same conversion as the interpreter.
            if matches!(prim.as_rule(), Rule::neg | Rule::pos)
                && operand.as_rule() == Rule::decimal
                && prims.next().is_none()
            {
                let value = TermEvaluationResult::parse_decimal(operand.as_str());
                return Some(FastOperand::Const(arith_unary(prim.as_rule(), value)));
            }
            return None;
        }
        match prim.as_rule() {
            Rule::from_current => {
                let mut steps = Vec::new();
                if let Some(root) = prim.into_inner().next() {
                    for seg in root.into_inner() {
                        let step = match seg.as_rule() {
                            Rule::literal => FastStep::Key(Cow::Borrowed(seg.as_str())),
                            Rule::string_list => {
                                let mut names = seg.into_inner();
                                let name = names.next()?;
                                if names.next().is_some() {
                                    return None;
                                }
                                FastStep::Key(unescape_string_value(name))
                            }
                            Rule::numbers_list => {
                                let mut indexes = seg.into_inner();
                                let index = indexes.next()?;
                                if indexes.next().is_some() {
                                    return None;
                                }
                                FastStep::Index(Self::parse_index(index.as_str()))
                            }
                            // `..`, `*`, ranges and nested filters are not singular.
                            _ => return None,
                        };
                        steps.push(step);
                    }
                }
                Some(FastOperand::Current(steps))
            }
            Rule::decimal => Some(FastOperand::Const(TermEvaluationResult::parse_decimal(
                prim.as_str(),
            ))),
            Rule::boolean_true => Some(FastOperand::Const(TermEvaluationResult::Bool(true))),
            Rule::boolean_false => Some(FastOperand::Const(TermEvaluationResult::Bool(false))),
            Rule::null => Some(FastOperand::Const(TermEvaluationResult::Null)),
            Rule::string_value | Rule::string_value_escape_1 | Rule::string_value_escape_2 => {
                Some(FastOperand::Const(match unescape_string_value(prim) {
                    Cow::Borrowed(s) => TermEvaluationResult::Str(s),
                    Cow::Owned(s) => TermEvaluationResult::String(s),
                }))
            }
            // `$` operands, functions, array/object literals: interpreter.
            _ => None,
        }
    }

    /// Lower a `single_filter`: a comparison with one of `> >= < <= == !=` between two
    /// lowerable operands, or an existence test on a lowerable `@` query.
    fn lower_single_filter<'j, S: SelectValue>(
        single: Pair<'i, Rule>,
    ) -> Option<FastTest<'i, 'j, S>> {
        let mut inner = single.into_inner();
        let left = inner.next()?;
        let Some(op) = inner.next() else {
            // A bare literal used as a test keeps the interpreter's truthiness rules.
            return match Self::lower_filter_operand::<S>(left)? {
                FastOperand::Current(steps) => Some(FastTest::Exists(steps)),
                FastOperand::Const(_) => None,
            };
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
        let lhs = Self::lower_filter_operand(left)?;
        let rhs = Self::lower_filter_operand(inner.next()?)?;
        Some(FastTest::Compare(lhs, cmp, rhs))
    }

    /// Lower one operand of `&&` / `||` (see `evaluate_filter_operand`). `depth` counts the
    /// enclosing `!` and parentheses.
    fn lower_filter_node<'j, S: SelectValue>(
        part: Pair<'i, Rule>,
        depth: usize,
    ) -> Option<FastNode<'i, 'j, S>> {
        if depth > MAX_LOWERED_DEPTH {
            return None;
        }
        match part.as_rule() {
            Rule::single_filter => Some(FastNode::Test(Self::lower_single_filter(part)?)),
            Rule::filter => Some(FastNode::Group(Self::lower_filter_at(&part, depth + 1)?)),
            Rule::negation => Some(FastNode::Not(Box::new(Self::lower_filter_node(
                part.into_inner().next()?,
                depth + 1,
            )?))),
            _ => None,
        }
    }

    /// Lower a whole `filter`, once per filtered container. `None` if any part needs the
    /// interpreter.
    fn lower_filter<'j, S: SelectValue>(filter: &Pair<'i, Rule>) -> Option<FastFilter<'i, 'j, S>> {
        #[cfg(test)]
        FILTER_LOWERING_CALLS.with(|calls| calls.set(calls.get() + 1));
        if filter_needs_interpreter(filter.as_str()) {
            return None;
        }
        Self::lower_filter_at(filter, 0)
    }

    /// `lower_filter` below `depth` enclosing `!` / parentheses. A filter nested deeper than
    /// `MAX_LOWERED_DEPTH` stays on the interpreter, so lowering, evaluating and dropping a
    /// `FastFilter` never recurse further than that.
    fn lower_filter_at<'j, S: SelectValue>(
        filter: &Pair<'i, Rule>,
        depth: usize,
    ) -> Option<FastFilter<'i, 'j, S>> {
        let mut groups: Vec<Vec<FastNode<'i, 'j, S>>> = Vec::new();
        let mut group = Vec::new();
        for part in filter.clone().into_inner() {
            match part.as_rule() {
                Rule::and => {}
                Rule::or => groups.push(std::mem::take(&mut group)),
                _ => group.push(Self::lower_filter_node(part, depth)?),
            }
        }
        groups.push(group);
        if groups.iter().any(Vec::is_empty) {
            return None;
        }
        Some(FastFilter { groups })
    }

    /// Resolve a singular `@` query against a candidate with direct key / index lookups.
    /// Mirrors `calc_literal`, `calc_strings` and `calc_indexes` for a single name/index.
    fn fast_resolve<'j, S: SelectValue>(
        steps: &[FastStep<'i>],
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
                    value_ref_get_index!(cur, Self::calc_abs_index(*i, n))?
                }
            };
        }
        Some(cur)
    }

    fn fast_operand<'a, 'j, S: SelectValue>(
        operand: &'a FastOperand<'i, 'j, S>,
        json: &ValueRef<'j, S>,
    ) -> Cow<'a, TermEvaluationResult<'i, 'j, S>> {
        match operand {
            FastOperand::Const(c) => Cow::Borrowed(c),
            FastOperand::Current(steps) => Cow::Owned(match Self::fast_resolve(steps, json) {
                Some(v) => TermEvaluationResult::Value(v),
                None => TermEvaluationResult::Invalid,
            }),
        }
    }

    fn fast_test<'j, S: SelectValue>(test: &FastTest<'i, 'j, S>, json: &ValueRef<'j, S>) -> bool {
        match test {
            // Existence: any selected node counts (`path_exists`).
            FastTest::Exists(steps) => Self::fast_resolve(steps, json).is_some(),
            FastTest::Compare(lhs, cmp, rhs) => {
                let lhs = Self::fast_operand(lhs, json);
                let rhs = Self::fast_operand(rhs, json);
                let (lhs, rhs): (&TermEvaluationResult<'i, 'j, S>, _) = (&lhs, &rhs);
                match cmp {
                    FastCmp::Gt => lhs.gt(rhs),
                    FastCmp::Ge => lhs.ge(rhs),
                    FastCmp::Lt => lhs.lt(rhs),
                    FastCmp::Le => lhs.le(rhs),
                    FastCmp::Eq => lhs.eq(rhs),
                    FastCmp::Ne => lhs.ne(rhs),
                }
            }
        }
    }

    fn fast_node<'j, S: SelectValue>(node: &FastNode<'i, 'j, S>, json: &ValueRef<'j, S>) -> bool {
        match node {
            FastNode::Test(test) => Self::fast_test(test, json),
            FastNode::Group(filter) => Self::fast_filter(filter, json),
            FastNode::Not(node) => !Self::fast_node(node, json),
        }
    }

    /// Evaluate a lowered filter on one candidate: OR over groups, AND within a group.
    fn fast_filter<'j, S: SelectValue>(
        filter: &FastFilter<'i, 'j, S>,
        json: &ValueRef<'j, S>,
    ) -> bool {
        filter
            .groups
            .iter()
            .any(|group| group.iter().all(|node| Self::fast_node(node, json)))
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
                            let len = json.len().unwrap_or(0);
                            if len > 1 {
                                calc_data.cache_root_operands = true;
                            }
                            // The setup can cost as much as interpreting two candidates.
                            // Cache a failed attempt by parse span across all containers.
                            let fast = if len > 2 {
                                let key = curr.as_span().start();
                                if calc_data.caches.borrow().rejected_filters.contains(key) {
                                    None
                                } else {
                                    let plan = Self::lower_filter(&curr);
                                    if plan.is_none() {
                                        calc_data.caches.borrow_mut().rejected_filters.insert(key);
                                    }
                                    plan
                                }
                            } else {
                                None
                            };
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
                                    let keep = match &fast {
                                        Some(fast) => Self::fast_filter(fast, &v),
                                        None => self.evaluate_filter(
                                            curr.clone().into_inner(),
                                            v.clone(),
                                            calc_data,
                                        ),
                                    };
                                    if keep {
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
                                    let keep = match &fast {
                                        Some(fast) => Self::fast_filter(fast, &v),
                                        None => self.evaluate_filter(
                                            curr.clone().into_inner(),
                                            v.clone(),
                                            calc_data,
                                        ),
                                    };
                                    if keep {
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
        }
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
        use super::{DummyTrackerGenerator, PathCalculator, FILTER_LOWERING_CALLS};
        let row = serde_json::json!({"qty": 7, "children": [{"v": 1}, {"v": 2}, {"v": 3}]});
        let group = serde_json::json!([row, row, row]);
        let doc = serde_json::json!({"groups": vec![group; 64]});
        for (path, expected, attempts) in [
            ("$.groups[*][?@.qty in [6,7,8]]", 192, 1),
            ("$.groups[*][?@.qty > 5 && @.qty in [6,7,8]]", 192, 1),
            ("$.groups[*][?@.children[?@.v in [1,2]]]", 192, 2),
        ] {
            let query = compile(path).unwrap();
            FILTER_LOWERING_CALLS.with(|count| count.set(0));
            let out = PathCalculator::<DummyTrackerGenerator>::create(&query).calc(&doc);
            assert_eq!(out.len(), expected, "{path}");
            assert_eq!(
                FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
                attempts,
                "{path}"
            );
        }
    }

    #[test]
    fn tiny_containers_use_the_interpreter_without_lowering() {
        use super::{DummyTrackerGenerator, PathCalculator, FILTER_LOWERING_CALLS};
        let row = serde_json::json!([{"qty": 7}, {"qty": 3}]);
        let doc = serde_json::Value::Array(vec![row; 64]);
        let query = compile("$[*][?@.qty > 5 && @.qty in [6,7,8]]").unwrap();
        FILTER_LOWERING_CALLS.with(|count| count.set(0));
        assert_eq!(
            PathCalculator::<DummyTrackerGenerator>::create(&query)
                .calc(&doc)
                .len(),
            64
        );
        assert_eq!(FILTER_LOWERING_CALLS.with(std::cell::Cell::get), 0);
    }

    #[test]
    fn root_operand_cache_survives_a_lowered_filter() {
        use super::{PTrackerGenerator, PathCalculator, PathCalculatorData, ValueRef};

        // A multi-candidate filter enables the `$` operand cache for the rest of the query,
        // also when that filter is lowered: the later filter here sees one candidate per
        // container, so it cannot enable the cache itself.
        crate::json_node::setup_ijson_tests();
        let doc: ijson::IValue = serde_json::from_value(serde_json::json!({
            "featured": "s1",
            "orders": [
                {"open": true, "lines": [{"sku": "s0"}]},
                {"open": true, "lines": [{"sku": "s1"}]},
                {"open": true, "lines": [{"sku": "s1"}]}
            ]
        }))
        .unwrap();
        let query = compile("$.orders[?@.open == true].lines[?@.sku == $.featured].sku").unwrap();
        let calculator = PathCalculator::<PTrackerGenerator>::create(&query);
        let mut data = PathCalculatorData::new(ValueRef::Borrowed(&doc));
        let _ =
            calculator.calc_internal(query.pest_root(), ValueRef::Borrowed(&doc), None, &mut data);
        assert_eq!(data.results.len(), 2);
        assert_eq!(data.root_cache.as_ref().map(|cache| cache.len()), Some(1));
    }

    #[test]
    fn signed_numeric_filter_literals_use_the_interpreters_conversion() {
        use super::{DummyTrackerGenerator, PathCalculator, Rule};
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
                .find(|p| p.as_rule() == Rule::filter)
                .unwrap();
            assert!(
                PathCalculator::<DummyTrackerGenerator>::lower_filter::<serde_json::Value>(&filter)
                    .is_some(),
                "{path}"
            );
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
        use super::{DummyTrackerGenerator, PathCalculator, Rule};

        // Lowering recurses once per `!` / parenthesis; past a small depth the filter is left
        // to the interpreter, so the fast path adds no recursion of its own.
        for (nots, groups, lowered) in [
            (1, 0, true),
            (16, 0, true),
            (17, 0, false),
            (1, 15, true),
            (1, 16, false),
        ] {
            let path = format!(
                "$.a[?{}{}@.x{}]",
                "!".repeat(nots),
                "(".repeat(groups),
                ")".repeat(groups)
            );
            let query = compile(&path).unwrap();
            let filter = query
                .pest_root()
                .find(|pair| pair.as_rule() == Rule::filter)
                .unwrap();
            let fast =
                PathCalculator::<DummyTrackerGenerator>::lower_filter::<serde_json::Value>(&filter);
            assert_eq!(fast.is_some(), lowered, "{nots}");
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
        let caches = data.caches.borrow();
        let regex_cache = caches.regex.as_ref().unwrap();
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
    fn test_compiler_size() {
        let query = compile("$.[\"foo\"]");
        assert_eq!(query.unwrap().size(), 1);

        let query = compile("$.[\"foo\"].bar");
        assert_eq!(query.unwrap().size(), 2);

        let query = compile("$.[\"foo\"].bar[1]");
        assert_eq!(query.unwrap().size(), 3);
    }
}
