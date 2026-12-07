/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! The owned form of a compiled path ([`PathIr`]), held by the compiled-path cache: its
//! segments, the lowered filters ([`FastFilter`]) and their evaluator, the lowering from
//! the pest tree, and the segment source that walks it ([`IrWalk`]).

use super::*;

/// One segment of a path in owned form: the pest `root` children, one for one.
#[derive(Debug)]
pub(super) enum IrSeg {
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

/// A slice: `None` bounds are the start / the end of the array.
#[derive(Debug, Clone, Copy)]
pub(super) struct IrRange {
    pub(super) start: Option<i64>,
    pub(super) end: Option<i64>,
    pub(super) step: usize,
}

/// A whole path in owned form. Every valid path whose segments are keys, indexes, unions,
/// slices, `*`, `..` and filters the fast path can lower has one; a path with any other
/// filter, and every projection, keeps its pest tree. It holds no reference to the path
/// string, so it can be kept in the compiled-path cache. The cache is per thread, and a
/// [`Query`] is not `Send` (its pest tree holds an `Rc`), so it is shared through an `Rc`.
#[derive(Debug)]
pub struct PathIr {
    pub(super) segs: Vec<IrSeg>,
}

/// An owned path and how many of its leading segments are still part of the query
/// (`pop_last` / `pop_last_object_key` shorten the query without copying the path).
#[derive(Debug, Clone)]
pub struct IrPath {
    pub(super) ir: Rc<PathIr>,
    pub(super) len: usize,
}

impl IrPath {
    pub(super) fn segs(&self) -> &[IrSeg] {
        &self.ir.segs[..self.len]
    }
}

/// Heap bytes of the steps of a singular `@` query.
fn fast_steps_heap_bytes(steps: &Vec<FastStep>) -> usize {
    steps.capacity() * std::mem::size_of::<FastStep>()
        + steps
            .iter()
            .map(|step| match step {
                FastStep::Key(key) => key.len(),
                FastStep::Index(_) => 0,
            })
            .sum::<usize>()
}

impl FastOperand {
    fn heap_bytes(&self) -> usize {
        match self {
            FastOperand::Current(steps) => fast_steps_heap_bytes(steps),
            FastOperand::Const(FastConst::Str(s)) => s.len(),
            FastOperand::Const(_) => 0,
        }
    }
}

impl FastNode {
    fn heap_bytes(&self) -> usize {
        match self {
            FastNode::Test(FastTest::Exists(steps)) => fast_steps_heap_bytes(steps),
            FastNode::Test(FastTest::Compare { lhs, rhs, .. }) => {
                lhs.heap_bytes() + rhs.heap_bytes()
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
    /// Heap bytes this path holds (requested sizes), the `Rc` block included.
    pub(super) fn heap_bytes(&self) -> usize {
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

/// Recognize common interpreter-only syntax before constructing any operands: root
/// references, function calls, word operators, wildcards, lists and recursive descent.
/// Skip quoted strings. A conservative match in an unquoted field name also uses
/// the interpreter; unrecognized syntax is still checked by the structural lowering.
pub(super) fn filter_needs_interpreter(text: &str) -> bool {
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
thread_local! { pub(super) static CACHED_FILTER_LOWERING_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Deepest `!` / parenthesis nesting admitted into a cached filter (see `lower_filter_at`).
pub(super) const MAX_LOWERED_DEPTH: usize = 16;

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
        let value = Num::parse_decimal(text).map(|n| sign.map_or(n, |sign| n.unary(sign)));
        match value {
            Some(Num::Int(i)) => Self::Integer(i),
            Some(Num::Float(f)) => Self::Float(f),
            None => Self::Invalid,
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

/// A lowered `single_filter`.
#[derive(Debug)]
enum FastTest {
    /// A bare `@` query: true when it selects a node (`path_exists`).
    Exists(Vec<FastStep>),
    /// `lhs op rhs`.
    Compare {
        lhs: FastOperand,
        op: CmpOp,
        rhs: FastOperand,
    },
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
/// built once per path, as part of the path's owned form ([`PathIr`]). Anything else
/// (`$`, functions, arithmetic, methods, regex, set operators, array/object literals,
/// non-singular `@` queries) is not lowered, and the path keeps its pest tree.
/// `groups` is the filter in disjunctive form: OR over groups, AND within a group,
/// which is exactly the AND-before-OR precedence of `evaluate_filter`.
#[derive(Debug)]
pub(super) struct FastFilter {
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
        return match lower_filter_operand(left)? {
            FastOperand::Current(steps) => Some(FastTest::Exists(steps)),
            FastOperand::Const(_) => None,
        };
    };
    let op = CmpOp::from_rule(op.as_rule())?;
    let lhs = lower_filter_operand(left)?;
    let rhs = lower_filter_operand(inner.next()?)?;
    Some(FastTest::Compare { lhs, op, rhs })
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
pub(super) fn lower_filter(filter: &Pair<'_, Rule>) -> Option<FastFilter> {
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

/// Lower a slice to its bounds and step, as `PathCalculator::walk` applies them.
pub(super) fn lower_range(range: Pair<'_, Rule>) -> Option<IrRange> {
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
pub(super) fn lower_path(root: &Pairs<'_, Rule>) -> Option<PathIr> {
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
/// Mirrors the `Key`, `Keys` and `Indexes` steps of `PathCalculator::walk` for a single
/// name / index.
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
    match test {
        // Existence: any selected node counts (`path_exists`).
        FastTest::Exists(steps) => fast_resolve(steps, json).is_some(),
        FastTest::Compare { lhs, op, rhs } => {
            op.apply(&fast_operand(lhs, json), &fast_operand(rhs, json))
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

/// The names of an owned `Strings` segment.
pub(super) struct IrKeys<'s>(std::slice::Iter<'s, Box<str>>);

impl<'s> Iterator for IrKeys<'s> {
    type Item = Cow<'s, str>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|key| Cow::Borrowed(&**key))
    }
}

/// A cached path: segments are owned ([`IrSeg`]), filters are lowered ([`FastFilter`])
/// and need no calculation context, results go to `emit`.
pub(super) struct IrWalk<'e, F> {
    pub(super) emit: &'e mut F,
}

impl<'s, 'j, S: SelectValue, PT: UserPathTracker, F> Walk<'s, 'j, S, PT> for IrWalk<'_, F>
where
    S: 'j,
    F: FnMut(CalculationResult<'j, S, PT>) -> ControlFlow<()>,
{
    type Segs = &'s [IrSeg];
    type Keys = IrKeys<'s>;
    type Indexes = std::iter::Copied<std::slice::Iter<'s, i64>>;
    type Filter = &'s FastFilter;

    fn next_step(segs: &mut Self::Segs) -> Step<'s, Self::Keys, Self::Indexes, Self::Filter> {
        let Some((curr, rest)) = segs.split_first() else {
            return Step::End;
        };
        *segs = rest;
        match curr {
            IrSeg::FullScan => Step::FullScan,
            IrSeg::All => Step::All,
            IrSeg::Key(key) => Step::Key(key),
            IrSeg::Strings(keys) => Step::Keys(IrKeys(keys.iter())),
            IrSeg::Indexes { values, .. } => Step::Indexes(values.iter().copied()),
            IrSeg::Range(range) => Step::Range(*range),
            IrSeg::Filter(filter) => Step::Filter(filter),
        }
    }

    fn test(&mut self, filter: &Self::Filter, candidate: &ValueRef<'j, S>) -> bool {
        fast_filter(filter, candidate)
    }

    fn emit(&mut self, result: CalculationResult<'j, S, PT>) -> ControlFlow<()> {
        (self.emit)(result)
    }
}
