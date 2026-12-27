/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

use crate::auto_create::{
    apply_copy, attach_creations, auto_create_enabled, copy_reply, has_write_target,
    needs_creation, nest_in_objects, nothing_to_write, prepare_copy, prepare_new_document,
    prepare_set, root_key_chain, seed_missing_paths, seed_missing_paths_compiled,
    validate_legacy_creation_path, validate_set_parent, PreparedSet, Seed,
};
use crate::defrag::defrag_info;
use crate::formatter::ReplyFormatOptions;
use crate::key_value::KeyValue;
use crate::manager::{
    compile_readonly, err_invalid_path, err_invalid_path_or, err_projection_readonly, Manager,
    NumOp, ReadHolder, UpdateInfo, WriteHolder, ERR_RECURSION_LIMIT_EXCEEDED,
};
use crate::path_expiration::open_key_read_view;
use crate::redisjson::{Format, Path, ReplyFormat, SetOptions, JSON_ROOT_PATH};
use ijson::FloatType;
use json_path::select_value::{SelectValue, SelectValueType, ValueRef};
use redis_module::{Context, NotifyEvent, RedisValue};
use redis_module::{NextArg, RedisError, RedisResult, RedisString, REDIS_OK};
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::mem;
use std::ops::ControlFlow;
use std::str::FromStr;

use json_path::json_path::WriteStep;
use json_path::{
    calc_once, calc_once_with_paths, compile, json_path::Query, json_path::UserPathTracker,
};

use serde_json::{Number, Value};

use itertools::FoldWhile::{Continue, Done};
use itertools::{EitherOrBoth, Itertools};
use serde::{Serialize, Serializer};

const CMD_ARG_NOESCAPE: &str = "NOESCAPE";
const CMD_ARG_INDENT: &str = "INDENT";
const CMD_ARG_NEWLINE: &str = "NEWLINE";
const CMD_ARG_SPACE: &str = "SPACE";
const CMD_ARG_FORMAT: &str = "FORMAT";

// Compile time evaluation of the max len() of all elements of the array
const fn max_strlen(arr: &[&str]) -> usize {
    let mut max_strlen = 0;
    let arr_len = arr.len();
    if arr_len < 1 {
        return max_strlen;
    }
    let mut pos = 0;
    while pos < arr_len {
        let curr_strlen = arr[pos].len();
        if max_strlen < curr_strlen {
            max_strlen = curr_strlen;
        }
        pos += 1;
    }
    max_strlen
}

// We use this constant to further optimize json_get command, by calculating the max subcommand length
// Any subcommand added to JSON.GET should be included on the following array
const JSONGET_SUBCOMMANDS_MAXSTRLEN: usize = max_strlen(&[
    CMD_ARG_NOESCAPE,
    CMD_ARG_INDENT,
    CMD_ARG_NEWLINE,
    CMD_ARG_SPACE,
    CMD_ARG_FORMAT,
]);

pub enum Values<'a, V: SelectValue> {
    Single(ValueRef<'a, V>),
    Multi(Vec<ValueRef<'a, V>>),
    /// A computed projection's result values (e.g. `$.a + 1` -> one; `$.obj.keys()` /
    /// `$.a.append(x)` -> several). Output-only: impl-independent `serde_json::Value`s, never
    /// document nodes, so they never re-enter traversal.
    Computed(Vec<serde_json::Value>),
}

impl<'a, V: SelectValue> Serialize for Values<'a, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Values::Single(v) => v.serialize(serializer),
            Values::Multi(v) => v.serialize(serializer),
            // The computed values are already the nodelist-style output array (`[v…]`).
            Values::Computed(v) => v.serialize(serializer),
        }
    }
}

fn parse_optional_path<'a>(arg: Option<RedisString>) -> RedisResult<Path<'a>> {
    match arg {
        Some(arg) => Ok(Path::new(arg.try_as_str()?)),
        None => Ok(Path::default()),
    }
}

fn is_resp3(ctx: &Context) -> bool {
    ctx.get_flags()
        .contains(redis_module::ContextFlags::FLAGS_RESP3)
}

///
/// JSON.GET <key>
///         [INDENT indentation-string]
///         [NEWLINE line-break-string]
///         [SPACE space-string]
///         [FORMAT {STRING|EXPAND1|EXPAND}]      /* default is STRING */
///         [path ...]
///
#[macro_export]
macro_rules! json_get_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.get",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(N) where N is the size of the JSON",
                since: "1.0.0",
                summary: "Get JSON value at path",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "indent",
                        token: "INDENT",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "indent",
                                arg_type: String,
                            }
                        ]
                    },
                    {
                        name: "newline",
                        token: "NEWLINE",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "newline",
                                arg_type: String,
                            }
                        ]
                    },
                    {
                        name: "space",
                        token: "SPACE",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "space",
                                arg_type: String,
                            }
                        ]
                    },
                    {
                        name: "format",
                        token: "FORMAT",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "format-token",
                                arg_type: OneOf,
                                subargs: [
                                    {
                                        name: "STRING",
                                        arg_type: PureToken,
                                        token: "STRING",
                                    },
                                    {
                                        name: "EXPAND1",
                                        arg_type: PureToken,
                                        token: "EXPAND1",
                                    },
                                    {
                                        name: "EXPAND",
                                        arg_type: PureToken,
                                        token: "EXPAND",
                                    }
                                ]

                            }
                        ]
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional, Multiple],
                    }
                ]
            }
        )]
        $item
    };
}
/// JSON.COUNT <key> <path>
#[macro_export]
// rustfmt over-indents the command attribute on successive runs without this skip.
#[rustfmt::skip]
macro_rules! json_count_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.count",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: 3,
                complexity: "O(N) where N is the size of the JSON",
                since: "99.99.99",
                summary: "Count the stored JSON values matched by a path",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_count_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    args.done()?;
    let query = compile_readonly(path.get_path())?;
    let key = open_key_read_view(&manager, ctx, &key)?;
    let count = match key.get_value()? {
        Some(value) => json_path::count(query, value),
        None => 0,
    };
    Ok(RedisValue::Integer(count as i64))
}

/// JSON.PATH <key> [INDENT indent] [NEWLINE newline] [SPACE space]
///           [FORMAT {STRING|EXPAND1|EXPAND}] [path ...]
#[macro_export]
macro_rules! json_path_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.path",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(N) where N is the size of the JSON",
                since: "99.99.99",
                summary: "Return the concrete paths of matched JSON values",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "indent",
                        token: "INDENT",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "indent",
                                arg_type: String,
                            }
                        ]
                    },
                    {
                        name: "newline",
                        token: "NEWLINE",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "newline",
                                arg_type: String,
                            }
                        ]
                    },
                    {
                        name: "space",
                        token: "SPACE",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "space",
                                arg_type: String,
                            }
                        ]
                    },
                    {
                        name: "format",
                        token: "FORMAT",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "format-token",
                                arg_type: OneOf,
                                subargs: [
                                    {
                                        name: "STRING",
                                        arg_type: PureToken,
                                        token: "STRING",
                                    },
                                    {
                                        name: "EXPAND1",
                                        arg_type: PureToken,
                                        token: "EXPAND1",
                                    },
                                    {
                                        name: "EXPAND",
                                        arg_type: PureToken,
                                        token: "EXPAND",
                                    }
                                ]

                            }
                        ]
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional, Multiple],
                    }
                ]
            }
        )]
        $item
    };
}

#[macro_export]
#[rustfmt::skip]
macro_rules! json_expire_command {
    ($name:literal, $summary:literal, $time_name:literal, $time_type:ident, $item:item) => {
        #[::redis_module_macros::command({
            name: $name,
            flags: [Write, DenyOOM],
            acl_categories: [Write, Single("json")],
            arity: -6,
            since: "99.99.99",
            summary: $summary,
            key_spec: [{
                flags: [ReadWrite, Update],
                begin_search: Index({ index: 1 }),
                find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
            }],
            args: [
                { name: "key", arg_type: Key, key_spec_index: 0 },
                { name: $time_name, arg_type: $time_type },
                {
                    name: "condition", arg_type: OneOf, flags: [Optional],
                    subargs: [
                        { name: "nx", arg_type: PureToken, token: "NX" },
                        { name: "xx", arg_type: PureToken, token: "XX" },
                        { name: "gt", arg_type: PureToken, token: "GT" },
                        { name: "lt", arg_type: PureToken, token: "LT" },
                    ]
                },
                {
                    name: "paths", arg_type: Block, token: "PATHS",
                    subargs: [
                        { name: "numpaths", arg_type: Integer },
                        { name: "path", arg_type: String, flags: [Multiple] },
                    ]
                },
            ]
        })]
        $item
    };
}

fn parse_expiration_paths<'a>(
    args: &mut impl ExactSizeIterator<Item = &'a RedisString>,
    doc: Option<&impl SelectValue>,
    paths: &mut Vec<Option<Vec<String>>>,
) -> RedisResult<()> {
    if !paths.is_empty() {
        return Err(RedisError::Str(
            "ERR PATHS keyword specified multiple times",
        ));
    }
    let count = args.next().ok_or(RedisError::WrongArity)?.parse_integer()?;
    if !(1..=i64::from(i32::MAX)).contains(&count) {
        return Err(RedisError::Str("ERR invalid number of paths"));
    }
    if count as usize > args.len() {
        return Err(RedisError::WrongArity);
    }
    for arg in args.take(count as usize) {
        let path = Path::new(arg.try_as_str()?);
        let query = compile(path.get_path())?;
        // Array indexes and slices shift after deletion/expiration and therefore are not idempotent:
        // repeating the same deletion can remove other elements. We reject such paths to avoid confusion.
        // Idempotent wildcards and content filters may be supported later (note: not all filters stay idempotent).
        // Like an invalid HPEXPIREAT argument, an unsupported selector rejects the whole command
        // before any expiry is recorded; only a valid path with no match gets -2.
        let members = root_key_chain(query)?.ok_or(RedisError::Str(
            "ERR path expiration requires a non-empty chain of object member names",
        ))?;
        paths.push(
            doc.is_some_and(|doc| crate::manager::member_exists(doc, &members))
                .then_some(members),
        );
    }
    Ok(())
}

pub fn json_expire_command_impl<M: Manager, const MILLIS_PER_UNIT: i64, const RELATIVE: bool>(
    manager: M,
    ctx: &Context,
    mut args: Vec<RedisString>,
) -> RedisResult {
    use crate::path_expiration::{self, Condition};

    if args.len() < 6 {
        return Err(RedisError::WrongArity);
    }
    let key = &args[1];
    let time = args[2].parse_integer()?;
    let base_ms = path_expiration::time_base_ms(RELATIVE)? as i64;
    let max_time = (path_expiration::MAX_TIMESTAMP as i64 - base_ms) / MILLIS_PER_UNIT;
    if !(0..=max_time).contains(&time) {
        return Err(RedisError::Str("ERR invalid expire time"));
    }
    let timestamp_ms = (base_ms + time * MILLIS_PER_UNIT) as u64;

    let holder = open_key_read_view(&manager, ctx, key)?;
    let doc = holder.get_value()?;
    let mut paths = Vec::new();
    let mut condition = None;
    let mut options = args[3..].iter();
    let mut count_index = 0;
    while let Some(arg) = options.next() {
        let token = arg.try_as_str()?;
        if token.eq_ignore_ascii_case("PATHS") {
            count_index = args.len() - options.len();
            parse_expiration_paths(&mut options, doc, &mut paths)?;
        } else if let Some(flag) = Condition::parse(token) {
            if condition.is_some_and(|prev| prev != flag) {
                return Err(RedisError::Str("ERR multiple condition flags specified"));
            }
            condition = Some(flag);
        } else {
            return Err(RedisError::Str("ERR syntax error"));
        }
    }
    if paths.is_empty() {
        return Err(RedisError::Str("ERR missing PATHS argument"));
    }
    drop(holder);
    let replies = path_expiration::apply(&manager, ctx, key, paths, timestamp_ms, condition)?;
    let accepted = replies.iter().filter(|&&reply| reply == 1).count();
    let notified = if accepted != 0 {
        path_expiration::notify(ctx, key, NotifyEvent::MODULE, c"json.expire", &[])
    } else {
        Ok(())
    };
    let canonical = !RELATIVE && MILLIS_PER_UNIT == 1;
    if canonical && accepted == replies.len() {
        manager.apply_changes(ctx);
    } else if accepted != 0 {
        if !canonical {
            args[2] = ctx.create_string(timestamp_ms.to_string());
        }
        let count = ctx.create_string(accepted.to_string());
        let (selectors, suffix) = args[count_index + 1..].split_at(replies.len());
        let mut replay: Vec<_> = args[1..count_index].iter().collect();
        replay.push(&count);
        replay.extend(
            selectors
                .iter()
                .zip(&replies)
                .filter_map(|(path, &reply)| (reply == 1).then_some(path)),
        );
        replay.extend(suffix);
        if redis_module::raw::replicate(ctx.get_raw(), "JSON.PEXPIREAT", replay.as_slice())
            != redis_module::Status::Ok
        {
            return Err(RedisError::Str(
                "ERR could not propagate JSON path deadlines",
            ));
        }
    }
    notified?;
    Ok(replies.into())
}

#[macro_export]
macro_rules! json_deadline_command {
    ($name:literal, $summary:literal, $flag:ident, $acl:ident, [$($key_flag:ident),+], $item:item) => {
        #[::redis_module_macros::command({
            name: $name,
            summary: $summary,
            flags: [$flag],
            acl_categories: [$acl, Single("json")],
            arity: -5,
            since: "99.99.99",
            key_spec: [{
                flags: [$($key_flag),+],
                begin_search: Index({ index: 1 }),
                find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
            }],
            args: [
                { name: "key", arg_type: Key, key_spec_index: 0 },
                { name: "paths", arg_type: Block, token: "PATHS", subargs: [
                    { name: "numpaths", arg_type: Integer },
                    { name: "path", arg_type: String, flags: [Multiple] },
                ] },
            ]
        })]
        $item
    };
}

fn deadline_replies<M: Manager>(
    manager: &M,
    ctx: &Context,
    args: &[RedisString],
    persist: bool,
) -> RedisResult<Vec<i64>> {
    if args.len() < 5 {
        return Err(RedisError::WrongArity);
    }
    let key = &args[1];
    let holder = manager.open_key_read(ctx, key)?;
    let doc = holder.get_value()?;
    if !args[2].try_as_str()?.eq_ignore_ascii_case("PATHS") {
        return Err(RedisError::Str("ERR expected PATHS"));
    }
    let mut options = args[3..].iter();
    let mut paths = Vec::new();
    parse_expiration_paths(&mut options, doc, &mut paths)?;
    if options.len() != 0 {
        return Err(RedisError::WrongArity);
    }
    drop(holder);
    crate::path_expiration::deadlines(ctx, key, paths, persist)
}

pub fn json_expiretime_command_impl<
    M: Manager,
    const MILLIS_PER_UNIT: u64,
    const RELATIVE: bool,
>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let replies = deadline_replies(&manager, ctx, &args, false)?;
    let base_ms = crate::path_expiration::time_base_ms(RELATIVE)?;
    let values = replies.into_iter().map(|ms| {
        if ms < 0 {
            ms
        } else {
            (ms as u64)
                .saturating_sub(base_ms)
                .div_ceil(MILLIS_PER_UNIT) as i64
        }
    });
    Ok(RedisValue::Array(values.map(RedisValue::Integer).collect()))
}

pub fn json_persist_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let replies = deadline_replies(&manager, ctx, &args, true)?;
    if replies.contains(&1) {
        let notified = crate::path_expiration::notify(
            ctx,
            &args[1],
            NotifyEvent::MODULE,
            c"json.persist",
            &[],
        );
        if replies.iter().all(|&r| r == 1) {
            manager.apply_changes(ctx);
        } else {
            crate::path_expiration::propagate_partial_persist(ctx, &args[1..], &replies)?;
        }
        notified?;
    }
    Ok(replies.into())
}

pub fn json_get_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    json_read_command_impl::<M, false>(manager, ctx, args)
}

pub fn json_path_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    json_read_command_impl::<M, true>(manager, ctx, args)
}

// Specialize GET without path tracking or a per-match mode check.
fn json_read_command_impl<M: Manager, const PATHS: bool>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;

    // Set Capacity to 1 assuming the common case has one path
    let mut paths = Vec::with_capacity(1);

    let mut format_options = ReplyFormatOptions::new(is_resp3(ctx), ReplyFormat::STRING);

    while let Some(arg) = args.next() {
        let arg = arg.try_as_str()?;
        match arg {
            // fast way to consider arg a path by using the max length of all possible subcommands
            // See #390 for the comparison of this function with/without this optimization
            arg if arg.len() > JSONGET_SUBCOMMANDS_MAXSTRLEN => paths.push(Path::new(arg)),
            arg if arg.eq_ignore_ascii_case(CMD_ARG_FORMAT) => {
                if !format_options.resp3 && paths.is_empty() {
                    return Err(RedisError::Str(
                        "ERR FORMAT argument is not supported on RESP2",
                    ));
                }
                // Temporary fix until STRINGS is also supported
                let next = args.next_str()?;
                if next.eq_ignore_ascii_case("STRINGS") {
                    return Err(RedisError::Str("ERR wrong reply format"));
                }
                format_options.format = ReplyFormat::from_str(next)?;
            }
            arg if arg.eq_ignore_ascii_case(CMD_ARG_INDENT) => {
                format_options.indent = Some(args.next_str()?)
            }
            arg if arg.eq_ignore_ascii_case(CMD_ARG_NEWLINE) => {
                format_options.newline = Some(args.next_str()?)
            }
            arg if arg.eq_ignore_ascii_case(CMD_ARG_SPACE) => {
                format_options.space = Some(args.next_str()?)
            }
            // Silently ignore. Compatibility with ReJSON v1.0 which has this option. See #168 TODO add support
            arg if arg.eq_ignore_ascii_case(CMD_ARG_NOESCAPE) => continue,
            _ => paths.push(Path::new(arg)),
        };
    }

    if paths.is_empty() {
        paths.push(if PATHS {
            JSON_ROOT_PATH
        } else {
            Path::default()
        });
    }
    // Keep PATH results as match arrays, without GET's legacy scalar/first-match semantics.
    if PATHS && paths.iter().any(Path::is_legacy) {
        return Err(RedisError::Str(
            "ERR JSON.PATH does not support legacy paths",
        ));
    }

    let key = open_key_read_view(&manager, ctx, &key)?;
    let value = match key.get_value()? {
        Some(doc) => KeyValue::new(doc).to_json::<PATHS>(paths, &format_options)?,
        None => RedisValue::Null,
    };

    Ok(value)
}

/// JSON.COPY source_key source_path destination_key destination_path [NX | XX]
#[macro_export]
macro_rules! json_copy_command {
    ($item:item) => {
        #[::redis_module_macros::command({
            name: "json.copy",
            flags: [Write, DenyOOM],
            acl_categories: [Write, Single("json")],
            arity: -5,
            complexity: "O(M+K*N) where M is the total replaced value size, N is the copied value size and K is the number of destinations, plus path traversal",
            since: "99.99.99",
            summary: "Copy one JSON value to matching destination locations",
            key_spec: [
                { flags: [ReadOnly, Access], begin_search: Index({ index: 1 }),
                  find_keys: Range({ last_key: 0, steps: 1, limit: 0 }) },
                { flags: [ReadWrite, Update], begin_search: Index({ index: 3 }),
                  find_keys: Range({ last_key: 0, steps: 1, limit: 0 }) }
            ],
            args: [
                { name: "source_key", arg_type: Key, key_spec_index: 0 },
                { name: "source_path", arg_type: String },
                { name: "destination_key", arg_type: Key, key_spec_index: 1 },
                { name: "destination_path", arg_type: String },
                { name: "condition", arg_type: OneOf, flags: [Optional], subargs: [
                    { name: "nx", arg_type: PureToken, token: "NX" },
                    { name: "xx", arg_type: PureToken, token: "XX" }
                ] }
            ]
        })]
        $item
    };
}

// Redis emits a native map for RESP3 and alternating keys/values for RESP2.
fn reply_copy_map(ctx: &Context, replies: Vec<(String, RedisValue)>) -> RedisResult {
    redis_module::raw::reply_with_map(ctx.ctx, replies.len() as _);
    for (path, value) in replies {
        ctx.reply(Ok(RedisValue::BulkString(path)));
        ctx.reply(Ok(value));
    }
    Ok(RedisValue::NoReply)
}

pub fn json_copy_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let source_key = args.next_arg()?;
    let source_path_arg = args.next_arg()?;
    let destination_key = args.next_arg()?;
    let destination_path_arg = args.next_arg()?;
    let option = match args.next() {
        None => SetOptions::None,
        Some(arg) if arg.try_as_str()?.eq_ignore_ascii_case("NX") => SetOptions::NotExists,
        Some(arg) if arg.try_as_str()?.eq_ignore_ascii_case("XX") => SetOptions::AlreadyExists,
        _ => return Err(crate::manager::err_syntax()),
    };
    if args.next().is_some() {
        return Err(crate::manager::err_syntax());
    }
    let source_path = Path::new(source_path_arg.try_as_str()?);
    let destination_path = Path::new(destination_path_arg.try_as_str()?);
    let source_query = compile(source_path.get_path())?;
    if source_query.is_projection() {
        return Err(err_projection_readonly());
    }
    let mut destination_query = compile(destination_path.get_path())?;
    if destination_query.is_projection() {
        return Err(err_projection_readonly());
    }
    let same_key = source_key == destination_key;
    crate::path_expiration::sweep(&manager, ctx, &source_key)?;
    if !same_key {
        crate::path_expiration::sweep(&manager, ctx, &destination_key)?;
    }
    // Detach the selected value and close the source handle before opening a
    // writable handle: the destination may replace the source or an ancestor.
    let (value, source_location) = {
        let source = open_key_read_view(&manager, ctx, &source_key)?;
        let doc = source
            .get_value()?
            .ok_or_else(crate::manager::err_copy_source_key)?;
        let mut selected = None;
        let selection = json_path::visit_once_with_paths(source_query, doc, |matched| {
            if selected.is_some() {
                return ControlFlow::Break(());
            }
            selected = Some(matched);
            ControlFlow::Continue(())
        });
        if selection.is_break() {
            return Err(crate::manager::err_copy_multiple_source_matches());
        }
        let selected = selected.ok_or_else(crate::manager::err_copy_source_path)?;
        (
            manager.clone_value(&selected.res),
            // visit_once_with_paths enables path tracking for every match, including the root.
            selected.path_tracker.unwrap().to_string_path(),
        )
    };
    let mut destination = manager.open_key_write(ctx, destination_key)?;
    let (replies, any_written) = match destination.get_value()? {
        None if option == SetOptions::AlreadyExists => return reply_copy_map(ctx, Vec::new()),
        None => {
            let doc = prepare_new_document(&manager, &destination_path, value)?;
            let selected = calc_once_with_paths(destination_query, doc.borrow())
                .into_iter()
                .next()
                .ok_or_else(err_invalid_path)?;
            let reply_path = KeyValue::<M::V>::format_path(selected.path_tracker.as_ref().unwrap());
            let serialized = serde_json::to_string(selected.res.as_ref())?;
            let written = destination.set_value(Vec::new(), doc)?;
            (vec![copy_reply(reply_path, serialized, written)], written)
        }
        Some(_) if destination_path == JSON_ROOT_PATH && option == SetOptions::NotExists => {
            // SET handles root NX before its path preparation as well.
            return reply_copy_map(ctx, Vec::new());
        }
        Some(doc) => {
            if destination_query.is_static()
                && !destination_query.is_projection()
                && option != SetOptions::AlreadyExists
            {
                validate_set_parent(destination_query.clone(), doc)?;
            }
            let plan = prepare_copy(
                &manager,
                doc,
                destination_query,
                &value,
                option,
                same_key.then_some(source_location.as_slice()),
                auto_create_enabled(),
            )?;
            apply_copy::<M::O, M::V>(&mut destination, plan, &value)?
        }
    };
    if any_written {
        let notified = destination.notify_keyspace_event(ctx, "json.copy");
        manager.apply_changes(ctx);
        notified?;
    }
    reply_copy_map(ctx, replies)
}

///
/// JSON.SET <key> <path> <json> [NX | XX | FORMAT <format>]
///
#[macro_export]
macro_rules! json_set_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.set",
                flags: [Write, DenyOOM],
                acl_categories: [Write, Single("json")],
                arity: -4,
                complexity: "O(M+N) where M is the size of the original value (if it exists) and N is the size of the new value",
                since: "1.0.0",
                summary: "Set the JSON value at path in key",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "json",
                        arg_type: String,
                    },
                    {
                        name: "condition",
                        arg_type: OneOf,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "nx",
                                arg_type: PureToken,
                                token: "NX",
                            },
                            {
                                name: "xx",
                                arg_type: PureToken,
                                token: "XX",
                            }]
                        },
                        {
                            name: "fpha",
                            token: "FPHA",
                            arg_type: Block,
                            flags: [Optional],
                            subargs: [
                                {
                                    name: "fpha-type",
                                    arg_type: OneOf,
                                    subargs: [
                                        {
                                            name: "BF16",
                                            arg_type: PureToken,
                                            token: "BF16",
                                        },
                                        {
                                            name: "FP16",
                                            arg_type: PureToken,
                                            token: "FP16",
                                        },
                                        {
                                            name: "FP32",
                                            arg_type: PureToken,
                                            token: "FP32",
                                        },
                                        {
                                            name: "FP64",
                                            arg_type: PureToken,
                                            token: "FP64",
                                        },
                                    ]
                                }
                            ]
                        },
                        {
                            name: "format",
                            token: "FORMAT",
                            arg_type: Block,
                            flags: [Optional],
                            subargs: [
                                {
                                    name: "format-token",
                                    arg_type: OneOf,
                                    subargs: [
                                        {
                                            name: "STRING",
                                            arg_type: PureToken,
                                            token: "STRING",
                                        },
                                        {
                                            name: "JSON",
                                            arg_type: PureToken,
                                            token: "JSON",
                                        },
                                        {
                                            name: "BSON",
                                            arg_type: PureToken,
                                            token: "BSON",
                                        }
                                    ]

                                }
                            ]
                        }
                ],
            }
        )]
        $item
    };
}
pub fn json_set_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let value = args.next_str()?;

    let mut format = Format::JSON;
    let mut set_option = SetOptions::None;
    let mut fpha_type = None;
    while let Some(s) = args.next() {
        match s.try_as_str()? {
            arg if arg.eq_ignore_ascii_case("NX") && set_option == SetOptions::None => {
                set_option = SetOptions::NotExists
            }
            arg if arg.eq_ignore_ascii_case("XX") && set_option == SetOptions::None => {
                set_option = SetOptions::AlreadyExists
            }
            arg if arg.eq_ignore_ascii_case("FORMAT") => {
                format = Format::from_str(args.next_str()?)?;
            }
            arg if arg.eq_ignore_ascii_case("FPHA") => {
                fpha_type = {
                    match args.next_str()?.to_uppercase().as_str() {
                        "BF16" => Some(FloatType::BF16),
                        "FP16" => Some(FloatType::F16),
                        "FP32" => Some(FloatType::F32),
                        "FP64" => Some(FloatType::F64),
                        _ => return Err(RedisError::Str("ERR invalid FPHA type")),
                    }
                }
            }
            _ => return Err(RedisError::Str("ERR syntax error")),
        };
    }

    let mut redis_key = manager.open_key_write(ctx, key)?;
    let current = redis_key.get_value()?;

    let val = manager.from_str(value, format, true, fpha_type)?;

    match (current, set_option) {
        (Some(doc), op) => {
            if path == JSON_ROOT_PATH {
                if op != SetOptions::NotExists {
                    redis_key.set_value(vec![], val)?;
                    redis_key.notify_keyspace_event(ctx, "json.set")?;
                    manager.apply_changes(ctx);
                    REDIS_OK
                } else {
                    Ok(RedisValue::Null)
                }
            } else {
                let query = compile(path.get_path())?;
                let PreparedSet {
                    updates: update_info,
                    additions,
                    has_existing_targets,
                } = prepare_set(&manager, doc, query.clone(), &val, op)?;
                if update_info.is_empty() && additions.as_ref().is_ok_and(Vec::is_empty) {
                    // NX omits existing targets from the updates, so an empty
                    // creation list can mean that every target already exists.
                    let nx_has_existing_targets = op == SetOptions::NotExists
                        && auto_create_enabled()
                        && has_existing_targets;
                    if op == SetOptions::AlreadyExists || nx_has_existing_targets {
                        Ok(RedisValue::Null)
                    } else {
                        nothing_to_write(query, doc)
                    }
                } else {
                    let created = attach_creations::<M>(&mut redis_key, additions)
                        .apply_partial_changes_on_error(
                            &manager,
                            &mut redis_key,
                            ctx,
                            "json.set",
                        )?;
                    let result: ApplyUpdatesResult = if update_info.is_empty() {
                        ApplyUpdatesResult::AllUpdated
                    } else {
                        apply_updates::<M>(&mut redis_key, val, update_info)
                    };
                    // If anything changed, notify the keyspace event.
                    // But only return OK if all paths are updated, otherwise return null
                    if created || result.any_updated() {
                        redis_key.notify_keyspace_event(ctx, "json.set")?;
                        manager.apply_changes(ctx);
                    }
                    if result.all_updated() {
                        REDIS_OK
                    } else {
                        Ok(RedisValue::Null)
                    }
                }
            }
        }
        (None, SetOptions::AlreadyExists) => Ok(RedisValue::Null),
        _ => {
            // There is no document to walk yet, so the whole thing is built
            // in one write from the path's object-key chain. `None` means
            // the path has a segment we cannot invent.
            // prepare_new_document translates that missing chain into an error.
            let doc = prepare_new_document(&manager, &path, val)?;
            redis_key.set_value(Vec::new(), doc)?;
            redis_key.notify_keyspace_event(ctx, "json.set")?;
            manager.apply_changes(ctx);
            REDIS_OK
        }
    }
}

///
/// JSON.MERGE <key> <path> <json> [FORMAT <format>]
///
#[macro_export]
macro_rules! json_merge_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.merge",
                flags: [Write, DenyOOM],
                acl_categories: [Write, Single("json")],
                arity: -4,
                complexity: "O(M+N) when path is evaluated to a single value where M is the size of the original value (if it exists) and N is the size of the new value, O(M+N) when path is evaluated to multiple values where M is the size of the key and N is the size of the new value * the number of original values in the key",
                since: "2.6.0",
                summary: "Merge a given JSON value into matching paths. Consequently, JSON values at matching paths are updated, deleted, or expanded with new children",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "json",
                        arg_type: String,
                    },
                    {
                        name: "format",
                        token: "FORMAT",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "format-token",
                                arg_type: OneOf,
                                subargs: [
                                    {
                                        name: "STRING",
                                        arg_type: PureToken,
                                        token: "STRING",
                                    },
                                    {
                                        name: "JSON",
                                        arg_type: PureToken,
                                        token: "JSON",
                                    },
                                    {
                                        name: "BSON",
                                        arg_type: PureToken,
                                        token: "BSON",
                                    }
                                ]
                            }
                        ]
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_merge_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let value = args.next_str()?;

    let mut format = Format::JSON;

    while let Some(s) = args.next() {
        match s.try_as_str()? {
            arg if arg.eq_ignore_ascii_case("FORMAT") => {
                format = Format::from_str(args.next_str()?)?;
            }
            _ => return Err(RedisError::Str("ERR syntax error")),
        };
    }

    let mut redis_key = manager.open_key_write(ctx, key)?;
    let current = redis_key.get_value()?;

    let val = manager.from_str(value, format, true, None)?;

    match current {
        Some(doc) => {
            if path == JSON_ROOT_PATH {
                redis_key.merge_value(Vec::new(), val)?;
                redis_key.notify_keyspace_event(ctx, "json.merge")?;
                manager.apply_changes(ctx);
                REDIS_OK
            } else {
                let query = compile(path.get_path())?;
                // Creation runs alongside the updates, not instead of them: a
                // multi-target path can match some places and miss others.
                let PreparedSet {
                    updates: mut update_info,
                    additions,
                    ..
                } = prepare_set(
                    &manager,
                    doc,
                    query.clone(),
                    &val,
                    SetOptions::MergeExisting,
                )?;
                if update_info.is_empty() && additions.as_ref().is_ok_and(Vec::is_empty) {
                    nothing_to_write(query, doc)
                } else {
                    // A created leaf takes the value as-is: merging into
                    // nothing is the same as setting.
                    let mut res = attach_creations::<M>(&mut redis_key, additions)
                        .apply_partial_changes_on_error(
                            &manager,
                            &mut redis_key,
                            ctx,
                            "json.merge",
                        )?;
                    let merge_result: RedisResult<()> = (|| {
                        if update_info.len() == 1 {
                            res = match update_info.pop().unwrap() {
                                UpdateInfo::SUI(sui) => redis_key.merge_value(sui.path, val)?,
                                UpdateInfo::AUI(aui) => {
                                    redis_key.dict_add(aui.path, &aui.key, val)?
                                }
                            } || res;
                        } else {
                            for ui in update_info {
                                res = match ui {
                                    UpdateInfo::SUI(sui) => {
                                        redis_key.merge_value(sui.path, val.clone())?
                                    }
                                    UpdateInfo::AUI(aui) => {
                                        redis_key.dict_add(aui.path, &aui.key, val.clone())?
                                    }
                                } || res; // If any of the updates succeed, return true
                            }
                        }
                        Ok(())
                    })();
                    // A later merge can fail after attachments or earlier merges
                    // changed the key. Finalize those writes before returning it.
                    if res {
                        let notified = redis_key.notify_keyspace_event(ctx, "json.merge");
                        manager.apply_changes(ctx);
                        notified?;
                    }
                    merge_result?;
                    if res {
                        REDIS_OK
                    } else {
                        Ok(RedisValue::Null)
                    }
                }
            }
        }
        None => {
            // Nothing to merge with: it's a new doc, built in one write from
            // the path's object-key chain. `None` means the path has a segment
            // we cannot invent.
            // prepare_new_document translates that missing chain into an error.
            let doc = prepare_new_document(&manager, &path, val)?;
            redis_key.set_value(Vec::new(), doc)?;
            redis_key.notify_keyspace_event(ctx, "json.merge")?;
            manager.apply_changes(ctx);
            REDIS_OK
        }
    }
}

///
/// JSON.MSET <key> <path> <json> [[<key> <path> <json>]...]
///
#[macro_export]
macro_rules! json_mset_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.mset",
                flags: [Write, DenyOOM],
                acl_categories: [Write, Single("json")],
                arity: -4,
                complexity: "O(K*(M+N)) where k is the number of keys in the command, when path is evaluated to a single value where M is the size of the original value (if it exists) and N is the size of the new value, or O(K*(M+N)) when path is evaluated to multiple values where M is the size of the key and N is the size of the new value * the number of original values in the key",
                since: "2.6.0",
                summary: "Set or update one or more JSON values according to the specified key-path-value triplets",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: -1, steps: 3, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "triplet",
                        arg_type: Block,
                        flags: [Multiple],
                        subargs: [
                            {
                                name: "key",
                                arg_type: Key,
                                key_spec_index: 0,
                            },
                            {
                                name: "path",
                                arg_type: String,
                            },
                            {
                                name: "json",
                                arg_type: String,
                            }
                        ]
                    }
                ]
            }
        )]
        $item
    };
}

/// One validated `key path value` triplet of `JSON.MSET`, ready to apply.
struct MsetTriplet {
    key: RedisString,
    path: String,
    /// Object keys to build a whole document from, for a key with nothing to
    /// write into: empty for `$`, the path's key chain for a key that does not
    /// exist yet.
    /// Later triplets on the same key leave this empty and use the document
    /// produced by earlier triplets instead.
    new_doc_keys: Vec<String>,
    value: String,
    update_info: Option<Vec<UpdateInfo>>,
}

/// Reject a path `JSON.MSET` could never apply, before anything is written.
///
/// Only validation is retained: the second pass resolves its own targets,
/// against the document as the previous triplets left it. Only the errors
/// matter here, and they are the ones `JSON.SET` gives for the same path.
/// Depth failures on existing keys are deferred to MSET's nil handling in pass two.
/// Pass two compiles the path again; only its evaluation counts toward caching it.
fn validate_mset_path<V: SelectValue>(doc: &V, mut query: Query) -> RedisResult<()> {
    query.skip_admission();
    if query.is_projection() {
        return Err(err_projection_readonly());
    }
    if !has_write_target(query.clone(), doc)? {
        validate_legacy_creation_path(query, doc)?;
    }
    Ok(())
}

pub fn json_mset_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    if args.len() < 3 {
        return Err(RedisError::WrongArity);
    }
    let create_intermediates = auto_create_enabled();

    // Parse the arguments, validate the keys and the paths
    let mut parsed: Vec<MsetTriplet> = Vec::new();
    let mut seen_keys = HashSet::new();
    while let Ok(key) = args.next_arg() {
        let mut redis_key = manager.open_key_write(ctx, key.clone())?;
        let key_value = redis_key.get_value()?;
        let resolve_later = create_intermediates && !seen_keys.insert(key.clone());

        // Validate the path
        let path_str = args.next_str()?.to_string();
        let path = Path::new(&path_str);
        let mut update_info = None;
        let new_doc_keys = if path == JSON_ROOT_PATH {
            Vec::new()
        } else if resolve_later {
            // Earlier triplets may create this key or change what the path
            // matches. Validate syntax and projections now; resolve targets
            // in pass two, where an unapplied triplet contributes a nil reply.
            compile_readonly(path.get_path())?;
            Vec::new()
        } else if let Some(existing) = key_value {
            if create_intermediates {
                validate_mset_path(existing, compile(path.get_path())?)?;
            } else {
                update_info = Some(
                    KeyValue::new(existing)
                        .find_paths(compile(path.get_path())?, SetOptions::None)?,
                );
            }
            Vec::new()
        } else {
            // Nothing to write into, so the path has to describe a document on
            // its own. Without auto-creation only `$` ever does.
            let chain = if create_intermediates {
                root_key_chain(compile(path.get_path())?)?
            } else {
                None
            };
            chain.ok_or(RedisError::Str(
                "ERR new objects must be created at the root",
            ))?
        };

        let value_str = args.next_str()?.to_string();
        // Validate the value(We deliberately do not store the created value, and recreate it again later)
        let value = manager.from_str(&value_str, Format::JSON, true, None)?;
        // Building the document now also checks its depth, so the second pass
        // -- which runs once earlier triplets have been written -- cannot fail
        // on it.
        let _ = nest_in_objects(&manager, &new_doc_keys, value)?;
        parsed.push(MsetTriplet {
            key,
            path: path_str,
            new_doc_keys,
            value: value_str,
            update_info,
        });
    }

    let mut all_updated = true;
    for triplet in parsed {
        let MsetTriplet {
            key,
            path,
            new_doc_keys,
            value,
            update_info,
        } = triplet;
        let mut redis_key = manager.open_key_write(ctx, key)?;

        let value = manager.from_str(&value, Format::JSON, true, None)?;
        let path = Path::new(&path);
        let current = redis_key.get_value()?;

        let (any_updated, key_all_updated) = match (update_info, current) {
            (Some(updates), _) => {
                let result = apply_updates::<M>(&mut redis_key, value, updates);
                (result.any_updated(), result.all_updated())
            }
            (None, Some(doc)) if path != JSON_ROOT_PATH => {
                // Prepared here, not in the first pass: each triplet must see
                // the document as the previous triplets left it, not as the
                // command found it.
                let query = compile(path.get_path())?;
                let PreparedSet {
                    updates: update_info,
                    additions,
                    ..
                } = match prepare_set(&manager, doc, query, &value, SetOptions::None) {
                    Ok(prepared) => prepared,
                    Err(RedisError::Str(ERR_RECURSION_LIMIT_EXCEEDED)) => {
                        // Keep MSET's nil reply and continue the other triplets.
                        // Earlier writes still reach apply_changes below.
                        all_updated = false;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                // A failed preparation skips this entire triplet, including
                // existing targets. Successful other triplets still apply.
                if additions.is_err() {
                    all_updated = false;
                    continue;
                }
                let creation = attach_creations::<M>(&mut redis_key, additions);
                // MSET deliberately folds materialization errors into a nil
                // reply, matching failed updates; earlier triplets may be applied.
                let all_created = creation.result.is_ok();
                // What was actually created, as opposed to prepared: preparation
                // that failed wrote nothing and must not report the key as changed.
                // Attachment errors differ from planning failures: earlier successful
                // attachments still require notification and replication.
                let created = creation.any_created;
                let result = if update_info.is_empty() {
                    ApplyUpdatesResult::from(created)
                } else {
                    apply_updates::<M>(&mut redis_key, value, update_info)
                };
                (
                    created || result.any_updated(),
                    all_created && result.all_updated(),
                )
            }
            _ => {
                // A root path, or a key that does not exist yet and is built
                // out of its path's object keys: either way, one whole
                // document in one write.
                let doc = nest_in_objects(&manager, &new_doc_keys, value)?;
                let updated = redis_key.set_value(Vec::new(), doc)?;
                (updated, updated)
            }
        };

        if any_updated {
            redis_key.notify_keyspace_event(ctx, "json.mset")?;
        }
        all_updated &= key_all_updated;
    }

    manager.apply_changes(ctx);
    if all_updated {
        REDIS_OK
    } else {
        Ok(RedisValue::Null)
    }
}

#[allow(clippy::enum_variant_names)]
enum ApplyUpdatesResult {
    NoneUpdated,
    SomeUpdated,
    AllUpdated,
}

impl ApplyUpdatesResult {
    // Derived from both sides' own (any, all) flags rather than a transition
    // table keyed on the previous variant: a variant alone can't tell "nothing
    // processed yet" apart from "only failures so far", so combining by
    // previous-state-plus-next-bool lets a later success look like full
    // success even after an earlier failure.
    fn combine(self, other: Self) -> Self {
        match (
            self.any_updated() || other.any_updated(),
            self.all_updated() && other.all_updated(),
        ) {
            (false, _) => Self::NoneUpdated,
            (true, true) => Self::AllUpdated,
            (true, false) => Self::SomeUpdated,
        }
    }

    fn any_updated(&self) -> bool {
        !matches!(self, Self::NoneUpdated)
    }

    fn all_updated(&self) -> bool {
        matches!(self, Self::AllUpdated)
    }
}

impl From<bool> for ApplyUpdatesResult {
    fn from(value: bool) -> Self {
        if value {
            Self::AllUpdated
        } else {
            Self::NoneUpdated
        }
    }
}

fn apply_updates<M: Manager>(
    redis_key: &mut M::WriteHolder,
    value: M::O,
    mut update_info: Vec<UpdateInfo>,
) -> ApplyUpdatesResult {
    // If there is only one update info, we can avoid cloning the value
    if update_info.len() == 1 {
        match update_info.pop().unwrap() {
            UpdateInfo::SUI(sui) => redis_key.set_value(sui.path, value),
            UpdateInfo::AUI(aui) => redis_key.dict_add(aui.path, &aui.key, value),
        }
        .unwrap_or(false)
        .into()
    } else {
        update_info
            .into_iter()
            .map(|ui| {
                match ui {
                    UpdateInfo::SUI(sui) => redis_key.set_value(sui.path, value.clone()),
                    UpdateInfo::AUI(aui) => redis_key.dict_add(aui.path, &aui.key, value.clone()),
                }
                .unwrap_or(false)
                .into()
            })
            .reduce(ApplyUpdatesResult::combine)
            .unwrap_or(ApplyUpdatesResult::NoneUpdated)
    }
}

/// Whether JSON.CLEAR changes `v`: a non-empty container or a non-zero number.
pub(crate) fn clear_takes<T: SelectValue>(v: &T) -> bool {
    match v.get_type() {
        SelectValueType::Array | SelectValueType::Object => v.len().is_some_and(|n| n > 0),
        SelectValueType::Long => v.get_long().map(|n| n != 0).unwrap_or(false),
        SelectValueType::Double => v.get_double().map(|n| n != 0.0).unwrap_or(false),
        _ => false,
    }
}

/// Whether a step of `steps` is a union, which can select one position twice.
pub(crate) fn has_union(steps: &[WriteStep<'_>]) -> bool {
    steps.iter().any(|step| match step {
        WriteStep::Keys(keys) => keys.len() > 1,
        WriteStep::Indexes(indexes) => indexes.len() > 1,
        _ => false,
    })
}

fn find_paths<T: SelectValue, F: Fn(&ValueRef<'_, T>) -> bool>(
    path: &str,
    doc: &T,
    f: F,
) -> RedisResult<Vec<Vec<String>>> {
    let query = compile_readonly(path)?;
    Ok(find_paths_compiled(query, doc, f))
}

/// [`find_paths`] for a compiled plain path.
fn find_paths_compiled<T: SelectValue, F: Fn(&ValueRef<'_, T>) -> bool>(
    query: Query,
    doc: &T,
    f: F,
) -> Vec<Vec<String>> {
    calc_once_with_paths(query, doc)
        .into_iter()
        // SAFETY: `calc_once_with_paths` is guaranteed to return a path tracker
        .filter_map(|e| f(&e.res).then_some(e.path_tracker.unwrap().to_string_path()))
        .collect()
}

/// Returns tuples of Value and its concrete path which match the given `path`
fn get_all_values_and_paths<'a, T: SelectValue>(
    path: &str,
    doc: &'a T,
) -> RedisResult<Vec<(ValueRef<'a, T>, Vec<String>)>> {
    let query = compile_readonly(path)?;
    Ok(values_and_paths(query, doc))
}

/// [`get_all_values_and_paths`] for a compiled plain path.
fn values_and_paths<'a, T: SelectValue>(
    query: Query,
    doc: &'a T,
) -> Vec<(ValueRef<'a, T>, Vec<String>)> {
    calc_once_with_paths(query, doc)
        .into_iter()
        // SAFETY: `calc_once_with_paths` is guaranteed to return a path tracker
        .map(|e| (e.res, e.path_tracker.unwrap().to_string_path()))
        .collect()
}

/// Returns a Vec of paths with `None` for Values that do not match the filter
fn filter_paths<T: SelectValue, F>(
    values_and_paths: Vec<(ValueRef<'_, T>, Vec<String>)>,
    f: F,
) -> Vec<Option<Vec<String>>>
where
    F: Fn(ValueRef<'_, T>) -> bool,
{
    values_and_paths
        .into_iter()
        .map(|(v, p)| f(v).then_some(p))
        .collect()
}

/// The concrete path of every match of a compiled plain path, with `None` for a match
/// that `f` rejects.
fn find_all_paths_compiled<T: SelectValue, F>(
    query: Query,
    doc: &T,
    f: F,
) -> Vec<Option<Vec<String>>>
where
    F: Fn(ValueRef<'_, T>) -> bool,
{
    filter_paths(values_and_paths(query, doc), f)
}

fn find_all_values<'a, T: SelectValue, F>(
    path: &str,
    doc: &'a T,
    f: F,
) -> RedisResult<Vec<Option<ValueRef<'a, T>>>>
where
    F: Fn(ValueRef<'_, T>) -> bool,
{
    // The callers reply with the values only, so evaluate without path tracking:
    // no concrete path is built (and dropped) per match.
    let query = compile_readonly(path)?;
    Ok(calc_once(query, doc)
        .into_iter()
        .map(|v| f(v.clone()).then_some(v))
        .collect())
}

fn to_json_value<T>(values: Vec<Option<T>>, none_value: Value) -> Vec<Value>
where
    Value: From<T>,
{
    values
        .into_iter()
        .map(|n| n.map_or_else(|| none_value.clone(), |t| t.into()))
        .collect()
}

/// Comparator for safe in-place mutation ordering of JSON paths.
///
/// Produces: deeper (longer) paths first, higher array indices first within the
/// same parent.  This ordering ensures mutations on children happen before
/// parents, and higher-index siblings before lower-index ones, so that no
/// earlier mutation invalidates a later path.
///
/// **Why this matters** – array-mutating commands (ARRPOP, ARRTRIM, ARRINSERT)
/// change element count/indices.  A recursive path such as `$..* ` can match
/// both a parent array *and* its children.  If we mutated the parent first
/// (e.g. popping an element), the child paths that were resolved *before* the
/// mutation would now point at the wrong indices — or at out-of-bounds
/// positions.  Processing deeper / higher-index paths first guarantees every
/// path is still valid at the moment it is used.
///
/// Example with `ARRPOP k $..* -1` on `{"a":[[1,2,3],[4,5,6]]}`:
///   Matched paths (unordered): `$.a` → `[[1,2,3],[4,5,6]]`,
///                               `$.a[0]` → `[1,2,3]`,
///                               `$.a[1]` → `[4,5,6]`
///   Sorted (deepest + highest-index first): `$.a[1]`, `$.a[0]`, `$.a`
///   Mutations:  pop `$.a[1]` → `[4,5]`,
///               pop `$.a[0]` → `[1,2]`,
///               pop `$.a`    → `[[1,2]]`   (parent is last, indices still valid)
fn compare_paths_for_mutation(v1: &[String], v2: &[String]) -> Ordering {
    v1.iter()
        .zip_longest(v2.iter())
        .fold_while(Ordering::Equal, |_acc, v| {
            match v {
                EitherOrBoth::Left(_) => Done(Ordering::Less), // Shorter paths after longer paths
                EitherOrBoth::Right(_) => Done(Ordering::Greater), // Shorter paths after longer paths
                EitherOrBoth::Both(p1, p2) => {
                    let i1 = p1.parse::<usize>();
                    let i2 = p2.parse::<usize>();
                    match (i1, i2) {
                        (Err(_), Err(_)) => match p1.cmp(p2) {
                            // String compare
                            Ordering::Less => Done(Ordering::Less),
                            Ordering::Equal => Continue(Ordering::Equal),
                            Ordering::Greater => Done(Ordering::Greater),
                        },
                        (Ok(_), Err(_)) => Done(Ordering::Greater), //String before Numeric
                        (Err(_), Ok(_)) => Done(Ordering::Less),    //String before Numeric
                        (Ok(i1), Ok(i2)) => {
                            // Numeric compare - higher indices before lower ones
                            match i2.cmp(&i1) {
                                Ordering::Greater => Done(Ordering::Greater),
                                Ordering::Less => Done(Ordering::Less),
                                Ordering::Equal => Continue(Ordering::Equal),
                            }
                        }
                    }
                }
            }
        })
        .into_inner()
}

/// Sort `(original_index, path)` pairs for safe in-place mutation.
///
/// Ordering: deeper paths first, higher array indices first within the same
/// parent (see [`compare_paths_for_mutation`]).
///
/// Each pair carries the position the path had in the original match list so
/// that, after mutations are applied in safe order, results can be written back
/// to `res[original_index]`.  This preserves the reply order the client expects
/// (i-th reply element corresponds to the i-th matched path) while still
/// executing mutations in an order that keeps every path valid.
pub(crate) fn sort_paths_for_mutation(indexed_paths: &mut [(usize, Vec<String>)]) {
    if indexed_paths.len() < 2 {
        return;
    }
    indexed_paths.sort_by(|(_, v1), (_, v2)| compare_paths_for_mutation(v1, v2));
}

/// Sort the paths so higher indices precede lower indices on the same array,
/// And longer paths precede shorter paths
/// And if a path is a sub-path of the other, then only paths with shallower hierarchy (closer to the top-level) remain
pub fn prepare_paths_for_updating(paths: &mut Vec<Vec<String>>) {
    prune_update_paths(paths, Vec::as_slice);
}

/// Keep the typed payload attached while applying the existing string-path rules.
/// In particular, numeric object keys retain SET's historical mutation order.
pub(crate) fn prepare_typed_paths_for_updating(paths: &mut Vec<json_path::json_path::PTracker>) {
    use json_path::json_path::PTrackerElement;

    if paths.len() < 2 {
        return;
    }
    let mut keyed: Vec<_> = mem::take(paths)
        .into_iter()
        .map(|tracker| {
            let path: Vec<String> = tracker
                .elements
                .iter()
                .map(|element| match element {
                    PTrackerElement::Key(key) => key.clone(),
                    PTrackerElement::Index(index) => index.to_string(),
                })
                .collect();
            (path, tracker)
        })
        .collect();
    prune_update_paths(&mut keyed, |(path, _)| path.as_slice());
    *paths = keyed.into_iter().map(|(_, tracker)| tracker).collect();
}

fn prune_update_paths<T>(paths: &mut Vec<T>, path_of: impl Fn(&T) -> &[String]) {
    if paths.len() < 2 {
        // No need to reorder when there are less than 2 paths
        return;
    }
    // Break numeric ties so equal paths are adjacent before deduplication.
    paths.sort_by(|v1, v2| {
        compare_paths_for_mutation(path_of(v1), path_of(v2))
            .then_with(|| path_of(v1).cmp(path_of(v2)))
    });
    paths.dedup_by(|v1, v2| path_of(v1) == path_of(v2));
    // Remove paths which are nested by others (on each sub-tree only top most ancestor should be deleted)
    // (TODO: Add a mode in which the jsonpath selector will already skip nested paths)
    let all_paths: HashSet<&[String]> = paths.iter().map(&path_of).collect();
    let depths: BTreeSet<usize> = paths.iter().map(|value| path_of(value).len()).collect();
    let is_nested: Vec<bool> = paths
        .iter()
        .map(|value| {
            let path = path_of(value);
            // Check if path is a proper nested path of p
            // A path is nested if its segments start with all of p's segments (compared per
            // segment, so a member name containing a comma is not mistaken for nesting)
            depths
                .range(..path.len())
                .any(|&prefix_len| all_paths.contains(&path[..prefix_len]))
        })
        .collect();
    let kept: Vec<T> = mem::take(paths)
        .into_iter()
        .zip(is_nested)
        .filter_map(|(path, is_nested)| (!is_nested).then_some(path))
        .collect();
    *paths = kept;
}

///
/// JSON.DEL <key> [path]
///
#[macro_export]
macro_rules! json_del_command {
    ($name:literal, $item:item) => {
        #[::redis_module_macros::command(
            {
                name: $name,
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: -2,
                complexity: "O(N) when path is evaluated to a single value where N is the size of the deleted value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Delete a value",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    { name: "key",  arg_type: Key,    key_spec_index: 0 },
                    { name: "path", arg_type: String, flags: [Optional] }
                ]
            }
        )]
        $item
    };
}

pub fn json_del_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = match args.next() {
        None => Path::default(),
        Some(s) => Path::new(s.try_as_str()?),
    };

    let mut redis_key = manager.open_key_write(ctx, key.safe_clone(ctx))?;
    let deleted = if let Some(doc) = redis_key.get_value()? {
        if path != JSON_ROOT_PATH {
            let query = compile_readonly(path.get_path())?;
            let mut paths = find_paths_compiled(query.clone(), doc, |_| true);
            if paths.is_empty() {
                if root_key_chain(query)?
                    .is_some_and(|path| crate::path_expiration::forget_deadline(ctx, &key, &path))
                {
                    manager.apply_changes(ctx);
                }
                return Ok(RedisValue::Integer(0));
            }
            prepare_paths_for_updating(&mut paths);
            crate::path_expiration::delete_paths::<M>(ctx, &key, &mut redis_key, paths)?
        } else {
            1
        }
    } else {
        0
    };

    if deleted > 0 {
        let is_empty = redis_key
            .get_value()?
            .and_then(|v| v.is_empty())
            .unwrap_or(false);
        let removed_key = is_empty || path == JSON_ROOT_PATH;
        if removed_key {
            redis_key.delete()?;
        }
        redis_key.notify_keyspace_event(ctx, "json.del")?;
        let notified = if removed_key {
            crate::path_expiration::notify(ctx, &key, NotifyEvent::GENERIC, c"del", &[])
        } else {
            Ok(())
        };
        manager.apply_changes(ctx);
        notified?;
    }

    Ok(deleted.into())
}

///
/// JSON.MGET <key> [key ...] path
///
#[macro_export]
macro_rules! json_mget_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.mget",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -3,
                complexity: "O(M*N) when path is evaluated to a single value where M is the number of keys and N is the size of the value, O(N1+N2+...+Nm) when path is evaluated to multiple values where m is the number of keys and Ni is the size of the i-th key",
                since: "1.0.0",
                summary: "Return the values at path from multiple key arguments",
                key_spec: [
                    {
                        notes: "The key containing the JSON document",
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: -2, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                        flags: [Multiple],
                    },
                    {
                        name: "path",
                        arg_type: String,
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_mget_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    if args.len() < 3 {
        return Err(RedisError::WrongArity);
    }

    args.last().ok_or(RedisError::WrongArity).and_then(|path| {
        let path = Path::new(path.try_as_str()?);
        let keys = &args[1..args.len() - 1];

        let format_options = ReplyFormatOptions::new(is_resp3(ctx), ReplyFormat::STRING);

        // Verify that at least one key exists
        if keys.is_empty() {
            return Err(RedisError::WrongArity);
        }

        let results: RedisResult<Vec<_>> = keys
            .iter()
            .map(|key| {
                open_key_read_view(&manager, ctx, key).map_or(Ok(RedisValue::Null), |json_key| {
                    json_key.get_value().map_or(Ok(RedisValue::Null), |value| {
                        value.map_or(Ok(RedisValue::Null), |doc| {
                            let key_value = KeyValue::new(doc);
                            let res = if !path.is_legacy() {
                                key_value.to_string_multi(path.get_path(), &format_options)
                            } else {
                                key_value.to_string_single(path.get_path(), &format_options)
                            };
                            Ok(res.map_or(RedisValue::Null, |v| v.into()))
                        })
                    })
                })
            })
            .collect();

        Ok(results?.into())
    })
}
///
/// JSON.TYPE <key> [path]
///
#[macro_export]
macro_rules! json_type_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.type",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Report the type of JSON value at path",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_type_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;
    let path = parse_optional_path(args.next())?;

    let key = open_key_read_view(&manager, ctx, &key)?;

    let value = if path.is_legacy() {
        json_type_legacy::<M>(&key, path.get_path())?
    } else {
        json_type_impl::<M>(&key, path.get_path())?
    };

    // Check context flags to see if RESP3 is enabled and return the appropriate result
    if is_resp3(ctx) {
        Ok(vec![value].into())
    } else {
        Ok(value)
    }
}

pub fn json_type_impl<M: Manager>(redis_key: &impl ReadHolder<M::V>, path: &str) -> RedisResult {
    let root = redis_key.get_value()?;
    let value = match root {
        Some(root) => KeyValue::new(root)
            .get_values(path)?
            .iter()
            .map(|v| RedisValue::from(KeyValue::value_name(v.as_ref())))
            .collect_vec()
            .into(),
        None => RedisValue::Null,
    };
    Ok(value)
}

fn json_type_legacy<M: Manager>(redis_key: &impl ReadHolder<M::V>, path: &str) -> RedisResult {
    // A legacy path that normalizes to a projection (e.g. `a + 1` -> `$.a + 1`) addresses no
    // node; reject it explicitly instead of letting the lenient `map_or(Null)` swallow the
    // projection error into a silent nil.
    if compile(path).is_ok_and(|q| q.is_projection()) {
        return Err(err_projection_readonly());
    }
    let value = redis_key.get_value()?.map_or(RedisValue::Null, |doc| {
        KeyValue::new(doc)
            .get_type(path)
            .map_or(RedisValue::Null, |s| s.into())
    });
    Ok(value)
}

fn json_num_op<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
    cmd: &str,
    op: NumOp,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let number = args.next_str()?;

    let mut redis_key = manager.open_key_write(ctx, key)?;
    // Only NUMINCRBY has an identity to seed a created leaf with, so
    // MULTBY and POWBY keep their reply for a path that does not exist.
    let create = matches!(op, NumOp::Incr);
    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let mut query = compile_readonly(path.get_path())?;
    let one_walk = match query.write_steps() {
        Some(steps) if !create || seeds_nothing(&mut redis_key, &steps)? => Some(steps),
        _ => None,
    };
    // Every match at one depth: mutate it where the walk finds it, unless this holder
    // leaves it to the two-phase path below (`None`).
    let walked = match one_walk {
        Some(steps) => redis_key.num_op_steps(&steps, number, op)?,
        None => None,
    };
    let results = if let Some(results) = walked {
        if !is_resp3(ctx) && path.is_legacy() {
            return json_num_op_legacy_reply(manager, &mut redis_key, ctx, results, cmd);
        }
        if results.iter().any(Option::is_some) {
            redis_key.notify_keyspace_event(ctx, cmd)?;
            manager.apply_changes(ctx);
        }
        results
    } else {
        let paths = if create {
            seed_missing_paths_compiled(
                &manager,
                &mut redis_key,
                ctx,
                cmd,
                query,
                Seed::Zero { increment: number },
            )?
        } else {
            let root = redis_key
                .get_value()?
                .ok_or_else(RedisError::nonexistent_key)?;
            filter_paths(values_and_paths(query, root), |v| {
                matches!(
                    v.get_type(),
                    SelectValueType::Long | SelectValueType::Double
                )
            })
        };
        if !is_resp3(ctx) && path.is_legacy() {
            return json_num_op_legacy(
                manager,
                &mut redis_key,
                ctx,
                paths.into_iter().flatten().collect(),
                number,
                op,
                cmd,
            );
        }
        json_num_op_impl(manager, &mut redis_key, ctx, paths, number, op, cmd)?
    };

    // check context flags to see if RESP3 is enabled
    if is_resp3(ctx) {
        let res = results
            .into_iter()
            .map(|v| {
                v.map_or(RedisValue::Null, |v| {
                    if let Some(i) = v.as_i64() {
                        RedisValue::Integer(i)
                    } else {
                        RedisValue::Float(v.as_f64().unwrap_or_default())
                    }
                })
            })
            .collect_vec()
            .into();
        Ok(res)
    } else {
        // Convert to RESP2 format return as one JSON array
        let values = to_json_value::<Number>(results, Value::Null);
        Ok(KeyValue::<M::V>::serialize_object(&values, &ReplyFormatOptions::default())?.into())
    }
}

/// The legacy-path reply of a number operation applied in one walk.
fn json_num_op_legacy_reply<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    results: Vec<Option<Number>>,
    cmd: &str,
) -> RedisResult {
    match results.into_iter().flatten().last() {
        Some(res) => {
            redis_key.notify_keyspace_event(ctx, cmd)?;
            manager.apply_changes(ctx);
            Ok(res.to_string().into())
        }
        None => Err(err_invalid_path_or("does not contains a number")),
    }
}

fn json_num_op_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    paths: Vec<Option<Vec<String>>>,
    number: &str,
    op: NumOp,
    cmd: &str,
) -> RedisResult<Vec<Option<Number>>> {
    let mut need_notify = false;
    let res = paths
        .into_iter()
        .map(|p| {
            p.map(|p| {
                need_notify = true;
                match op {
                    NumOp::Incr => redis_key.incr_by(p, number),
                    NumOp::Mult => redis_key.mult_by(p, number),
                    NumOp::Pow => redis_key.pow_by(p, number),
                }
            })
            .transpose()
        })
        .try_collect()?;
    if need_notify {
        redis_key.notify_keyspace_event(ctx, cmd)?;
        manager.apply_changes(ctx);
    }
    Ok(res)
}

fn json_num_op_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    paths: Vec<Vec<String>>,
    number: &str,
    op: NumOp,
    cmd: &str,
) -> RedisResult {
    if !paths.is_empty() {
        let res = paths
            .into_iter()
            .try_fold(None::<Number>, |_, p| -> RedisResult<Option<Number>> {
                Ok(Some(match op {
                    NumOp::Incr => redis_key.incr_by(p, number)?,
                    NumOp::Mult => redis_key.mult_by(p, number)?,
                    NumOp::Pow => redis_key.pow_by(p, number)?,
                }))
            })?
            // SAFETY: res is modified to Some if there is at least one path
            .unwrap();
        redis_key.notify_keyspace_event(ctx, cmd)?;
        manager.apply_changes(ctx);
        Ok(res.to_string().into())
    } else {
        Err(err_invalid_path_or("does not contains a number"))
    }
}

///
/// JSON.NUMINCRBY <key> <path> <number>
///
#[macro_export]
macro_rules! json_numincrby_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.numincrby",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: 4,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Increment the number value stored at path by number",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "number",
                        arg_type: Double,
                    },
                ]
            }
        )]
        $item
    };
}

pub fn json_num_incrby_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    json_num_op(manager, ctx, args, "json.numincrby", NumOp::Incr)
}

///
/// JSON.NUMMULTBY <key> <path> <number>
///
#[macro_export]
macro_rules! json_nummultby_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.nummultby",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: 4,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Multiply the number value stored at path by number",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "number",
                        arg_type: Double,
                    },
                ]
            }
        )]
        $item
    };
}

pub fn json_num_multby_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    json_num_op(manager, ctx, args, "json.nummultby", NumOp::Mult)
}

///
/// JSON.NUMPOWBY <key> <path> <number>
///
#[macro_export]
macro_rules! json_numpowby_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.numpowby",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: 4,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Raise the number value stored at path to the power of number",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "number",
                        arg_type: Double,
                    },
                ]
            }
        )]
        $item
    };
}

pub fn json_num_powby_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    json_num_op(manager, ctx, args, "json.numpowby", NumOp::Pow)
}

//
/// JSON.TOGGLE <key> <path>
///
#[macro_export]
macro_rules! json_toggle_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.toggle",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: 3,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "2.0.0",
                summary: "Toggle the boolean value stored at path",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                ]
            }
        )]
        $item
    };
}

pub fn json_bool_toggle_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let mut redis_key = manager.open_key_write(ctx, key)?;

    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let mut query = compile_readonly(path.get_path())?;
    if let Some(steps) = query.write_steps() {
        // Every match at one depth: toggle where the walk finds it, unless this holder
        // leaves it to the two-phase path below (`None`). Both the legacy and the
        // JSONPath form visit matches in this order (neither sorts its paths).
        if let Some(results) = redis_key.bool_toggle_steps(&steps)? {
            return if path.is_legacy() {
                finish_multi_write(
                    manager,
                    &mut redis_key,
                    ctx,
                    "json.toggle",
                    results,
                    Some("not a bool"),
                    |b: bool| RedisValue::from(b.to_string()),
                )
            } else {
                finish_multi_write(
                    manager,
                    &mut redis_key,
                    ctx,
                    "json.toggle",
                    results,
                    None,
                    |b: bool| RedisValue::Integer(b.into()),
                )
            };
        }
    }

    if path.is_legacy() {
        json_bool_toggle_legacy(manager, &mut redis_key, ctx, query)
    } else {
        json_bool_toggle_impl(manager, &mut redis_key, ctx, query)
    }
}

fn json_bool_toggle_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    query: Query,
) -> RedisResult {
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let paths = find_all_paths_compiled(query, root, |v| v.get_type() == SelectValueType::Bool);
    let mut res = vec![];
    let mut need_notify = false;
    for p in paths {
        res.push(match p {
            Some(p) => {
                need_notify = true;
                RedisValue::Integer((redis_key.bool_toggle(p)?).into())
            }
            None => RedisValue::Null,
        });
    }
    if need_notify {
        redis_key.notify_keyspace_event(ctx, "json.toggle")?;
        manager.apply_changes(ctx);
    }
    Ok(res.into())
}

fn json_bool_toggle_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    query: Query,
) -> RedisResult {
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let paths = find_paths_compiled(query, root, |v| v.get_type() == SelectValueType::Bool);
    if !paths.is_empty() {
        let mut res = false;
        for p in paths {
            res = redis_key.bool_toggle(p)?;
        }
        redis_key.notify_keyspace_event(ctx, "json.toggle")?;
        manager.apply_changes(ctx);
        Ok(res.to_string().into())
    } else {
        Err(err_invalid_path_or("not a bool"))
    }
}

///
/// JSON.STRAPPEND <key> [path] <json-string>
///
#[macro_export]
macro_rules! json_strappend_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.strappend",
                flags: [Write, DenyOOM],
                acl_categories: [Write, Single("json")],
                arity: -3,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Append the json-string values to the string at path",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    },
                    {
                        name: "json-string",
                        arg_type: String,
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_str_append_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path_or_json = args.next_str()?;

    let path;
    let json;

    // path is optional
    if let Ok(val) = args.next_arg() {
        path = Path::new(path_or_json);
        json = val.try_as_str()?;
    } else {
        path = Path::default();
        json = path_or_json;
    }

    let mut redis_key = manager.open_key_write(ctx, key)?;
    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let mut query = compile_readonly(path.get_path())?;
    if let Some(steps) = query.write_steps() {
        // Every match at one depth and nothing to create: append where the walk finds
        // it, unless this holder leaves it to the two-phase path below (`None`).
        if seeds_nothing(&mut redis_key, &steps)? {
            if let Some(results) = redis_key.str_append_steps(&steps, json)? {
                return finish_multi_write(
                    manager,
                    &mut redis_key,
                    ctx,
                    "json.strappend",
                    results,
                    path.is_legacy().then_some("not a string"),
                    RedisValue::from,
                );
            }
        }
    }
    // The empty string leaves the append below to produce `json` on its own.
    let paths = seed_missing_paths_compiled(
        &manager,
        &mut redis_key,
        ctx,
        "json.strappend",
        query,
        Seed::EmptyString { suffix: json },
    )?;

    if path.is_legacy() {
        json_str_append_legacy(
            manager,
            &mut redis_key,
            ctx,
            paths.into_iter().flatten().collect(),
            json,
        )
    } else {
        json_str_append_impl(manager, &mut redis_key, ctx, paths, json)
    }
}

/// Whether a seeded command may apply `steps` in one walk: always with auto-creation
/// disabled, and with it enabled when no match needs anything created (see
/// [`needs_creation`]), since seeding then leaves the document and the targets as the
/// disabled mode has them.
fn seeds_nothing<O: Clone, V: SelectValue>(
    redis_key: &mut impl WriteHolder<O, V>,
    steps: &[WriteStep<'_>],
) -> RedisResult<bool> {
    if !auto_create_enabled() {
        return Ok(true);
    }
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    Ok(!needs_creation(&*root, steps))
}

/// Reply to a write applied in one walk (see [`WriteHolder::str_append_steps`]) and
/// notify once if any match was changed. `legacy_error` is `Some` for a legacy path: it
/// then replies with the last match's result, or that error when nothing matched.
fn finish_multi_write<M: Manager, T>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    command: &str,
    results: Vec<Option<T>>,
    legacy_error: Option<&str>,
    reply: impl Fn(T) -> RedisValue,
) -> RedisResult {
    let changed = results.iter().any(Option::is_some);
    let res = if let Some(legacy_error) = legacy_error {
        match results.into_iter().flatten().last() {
            Some(last) => reply(last),
            None => return Err(err_invalid_path_or(legacy_error)),
        }
    } else {
        results
            .into_iter()
            .map(|r| r.map_or(RedisValue::Null, &reply))
            .collect_vec()
            .into()
    };
    if changed {
        redis_key.notify_keyspace_event(ctx, command)?;
        manager.apply_changes(ctx);
    }
    Ok(res)
}

fn json_str_append_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    paths: Vec<Option<Vec<String>>>,
    json: &str,
) -> RedisResult {
    let mut res = vec![];
    let mut need_notify = false;
    for p in paths {
        res.push(match p {
            Some(p) => {
                need_notify = true;
                (redis_key.str_append(p, json.to_string())?).into()
            }
            _ => RedisValue::Null,
        });
    }
    if need_notify {
        redis_key.notify_keyspace_event(ctx, "json.strappend")?;
        manager.apply_changes(ctx);
    }
    Ok(res.into())
}

fn json_str_append_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    paths: Vec<Vec<String>>,
    json: &str,
) -> RedisResult {
    if !paths.is_empty() {
        let mut res = None;
        for p in paths {
            res = Some(redis_key.str_append(p, json.to_string())?);
        }
        redis_key.notify_keyspace_event(ctx, "json.strappend")?;
        manager.apply_changes(ctx);
        // SAFETY: res is modified to Some if there is at least one path
        Ok(res.unwrap().into())
    } else {
        Err(err_invalid_path_or("not a string"))
    }
}

///
/// JSON.STRLEN <key> [path]
///
#[macro_export]
macro_rules! json_strlen_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.strlen",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Report the length of the JSON String at path in key",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_str_len_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;
    let path = parse_optional_path(args.next())?;

    let key = open_key_read_view(&manager, ctx, &key)?;

    if path.is_legacy() {
        json_str_len_legacy::<M>(&key, path.get_path())
    } else {
        json_str_len_impl::<M>(&key, ctx, path.get_path())
    }
}

fn json_str_len_impl<M: Manager>(
    redis_key: &impl ReadHolder<M::V>,
    ctx: &Context,
    path: &str,
) -> RedisResult {
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let values = find_all_values(path, root, |v| v.get_type() == SelectValueType::String)?;
    let mut res = vec![];
    for v in values {
        res.push(v.map_or(RedisValue::Null, |v| {
            v.get_str()
                .map(|s| (s.len() as i64).into())
                .unwrap_or_else(|| {
                    ctx.log_warning("String type returned None from get_str()");
                    RedisValue::Null
                })
        }));
    }
    Ok(res.into())
}

fn json_str_len_legacy<M: Manager>(redis_key: &impl ReadHolder<M::V>, path: &str) -> RedisResult {
    match redis_key.get_value()? {
        Some(doc) => Ok(RedisValue::Integer(KeyValue::new(doc).str_len(path)? as i64)),
        None => Ok(RedisValue::Null),
    }
}

///
/// JSON.ARRAPPEND <key> <path> <json> [json ...]
///
#[macro_export]
macro_rules! json_arrappend_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.arrappend",
                flags: [Write, DenyOOM],
                acl_categories: [Write, Single("json")],
                arity: -3,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Append the JSON values into the array at path after the last element in it",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "json",
                        arg_type: String,
                        flags: [Multiple],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_arr_append_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1).peekable();

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);

    // We require at least one JSON item to append
    args.peek().ok_or(RedisError::WrongArity)?;

    let args =
        args.try_fold::<_, _, RedisResult<_>>(Vec::with_capacity(args.len()), |mut acc, arg| {
            let json = arg.try_as_str()?;
            acc.push(manager.from_str(json, Format::JSON, true, None)?);
            Ok(acc)
        })?;

    let mut redis_key = manager.open_key_write(ctx, key)?;
    let operand_depth = args
        .iter()
        .map(|arg| arg.borrow().calculate_value_depth())
        .max()
        .unwrap_or(0);
    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let mut query = compile_readonly(path.get_path())?;
    if let Some(steps) = query.write_steps() {
        // Every match at one depth and nothing to create: append where the walk finds
        // it, unless this holder leaves it to the two-phase path below (`None`).
        if seeds_nothing(&mut redis_key, &steps)? {
            if let Some(results) = redis_key.arr_append_steps(&steps, &args, operand_depth)? {
                return finish_multi_write(
                    manager,
                    &mut redis_key,
                    ctx,
                    "json.arrappend",
                    results,
                    path.is_legacy().then_some("not an array"),
                    |n| RedisValue::from(n as i64),
                );
            }
        }
    }
    // An empty array is what makes the append below work unchanged.
    let paths = seed_missing_paths_compiled(
        &manager,
        &mut redis_key,
        ctx,
        "json.arrappend",
        query,
        Seed::Array { operand_depth },
    )?;

    if path.is_legacy() {
        json_arr_append_legacy(
            manager,
            &mut redis_key,
            ctx,
            paths.into_iter().flatten().collect(),
            args,
            operand_depth,
        )
    } else {
        json_arr_append_impl(manager, &mut redis_key, ctx, paths, args, operand_depth)
    }
}

fn json_arr_append_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    mut paths: Vec<Vec<String>>,
    args: Vec<M::O>,
    operand_depth: usize,
) -> RedisResult {
    if paths.is_empty() {
        Err(err_invalid_path_or("not an array"))
    } else if paths.len() == 1 {
        let res = redis_key.arr_append(paths.pop().unwrap(), args, operand_depth)?;
        redis_key.notify_keyspace_event(ctx, "json.arrappend")?;
        manager.apply_changes(ctx);
        Ok(res.into())
    } else {
        let mut res = 0;
        for p in paths {
            res = redis_key.arr_append(p, args.clone(), operand_depth)?;
        }
        redis_key.notify_keyspace_event(ctx, "json.arrappend")?;
        manager.apply_changes(ctx);
        Ok(res.into())
    }
}

fn json_arr_append_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    paths: Vec<Option<Vec<String>>>,
    args: Vec<M::O>,
    operand_depth: usize,
) -> RedisResult {
    let mut res = vec![];
    let mut need_notify = false;
    for p in paths {
        res.push(match p {
            Some(p) => {
                need_notify = true;
                (redis_key.arr_append(p, args.clone(), operand_depth)? as i64).into()
            }
            _ => RedisValue::Null,
        });
    }
    if need_notify {
        redis_key.notify_keyspace_event(ctx, "json.arrappend")?;
        manager.apply_changes(ctx);
    }
    Ok(res.into())
}

pub enum FoundIndex {
    Index(i64),
    NotFound,
    NotArray,
}

impl From<FoundIndex> for RedisValue {
    fn from(e: FoundIndex) -> Self {
        match e {
            FoundIndex::NotFound => Self::Integer(-1),
            FoundIndex::NotArray => Self::Null,
            FoundIndex::Index(i) => Self::Integer(i),
        }
    }
}

pub enum ObjectLen {
    Len(usize),
    NoneExisting,
    NotObject,
}

///
/// JSON.ARRINDEX <key> <path> <json-value> [start [stop]]
///
#[macro_export]
macro_rules! json_arrindex_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.arrindex",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -4,
                complexity: "O(N) when path is evaluated to a single value where N is the size of the array, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Search for the first occurrence of a JSON value in an array",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "json-value",
                        arg_type: String,
                    },
                    {
                        name: "range",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "start",
                                arg_type: Integer,
                            },
                            {
                                name: "stop",
                                arg_type: Integer,
                                flags: [Optional],
                            }
                        ]
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_arr_index_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let value = args.next_str()?;
    let start: i64 = args.next().map_or(Ok(0), |v| v.parse_integer())?;
    let end: i64 = args.next().map_or(Ok(0), |v| v.parse_integer())?;

    args.done()?; // TODO: Add to other functions as well to terminate args list

    let key = open_key_read_view(&manager, ctx, &key)?;

    let json_value: Value = serde_json::from_str(value)?;

    key.get_value()?.map_or_else(
        || Err(err_invalid_path()),
        |doc| {
            if path.is_legacy() {
                KeyValue::new(doc).arr_index_legacy(path.get_path(), json_value, start, end)
            } else {
                KeyValue::new(doc).arr_index(path.get_path(), json_value, start, end)
            }
        },
    )
}

///
/// JSON.ARRINSERT <key> <path> <index> <json> [json ...]
///
#[macro_export]
macro_rules! json_arrinsert_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.arrinsert",
                flags: [Write, DenyOOM],
                acl_categories: [Write, Single("json")],
                arity: -5,
                complexity: "O(N) when path is evaluated to a single value where N is the size of the array, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Insert the json values into the array at path before the index (shifts to the right)",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "index",
                        arg_type: Integer,
                    },
                    {
                        name: "json",
                        arg_type: String,
                        flags: [Multiple],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_arr_insert_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1).peekable();

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let index = args.next_i64()?;

    // We require at least one JSON item to insert
    args.peek().ok_or(RedisError::WrongArity)?;
    let args =
        args.try_fold::<_, _, RedisResult<_>>(Vec::with_capacity(args.len()), |mut acc, arg| {
            let json = arg.try_as_str()?;
            acc.push(manager.from_str(json, Format::JSON, true, None)?);
            Ok(acc)
        })?;
    let mut redis_key = manager.open_key_write(ctx, key)?;
    let operand_depth = args
        .iter()
        .map(|arg| arg.borrow().calculate_value_depth())
        .max()
        .unwrap_or(0);
    // Index zero is valid for every array, including newly created ones, so only
    // it seeds missing paths.
    let seeded = index == 0 && auto_create_enabled();
    let mut compiled = None;
    if !path.is_legacy() {
        redis_key
            .get_value()?
            .ok_or_else(RedisError::nonexistent_key)?;
        let mut query = compile_readonly(path.get_path())?;
        if let Some(steps) = query.write_steps() {
            // Every match at one depth and nothing to create, unless this holder leaves
            // it to the two-phase path below (`None`): each is a different array, so
            // the order the two-phase command inserts in (higher indexes first) changes
            // nothing.
            if index != 0 || seeds_nothing(&mut redis_key, &steps)? {
                if let Some(results) =
                    redis_key.arr_insert_steps(&steps, &args, index, operand_depth)?
                {
                    return finish_multi_write(
                        manager,
                        &mut redis_key,
                        ctx,
                        "json.arrinsert",
                        results,
                        None,
                        |n: usize| RedisValue::Integer(n as i64),
                    );
                }
            }
        }
        compiled = Some(query);
    }
    let paths = if seeded {
        // The creation pass validates depths before attaching any missing paths.
        let seed = Seed::Array { operand_depth };
        match compiled {
            Some(query) => seed_missing_paths_compiled(
                &manager,
                &mut redis_key,
                ctx,
                "json.arrinsert",
                query,
                seed,
            )?,
            None => seed_missing_paths(
                &manager,
                &mut redis_key,
                ctx,
                "json.arrinsert",
                path.get_path(),
                seed,
            )?,
        }
    } else {
        let root = redis_key
            .get_value()?
            .ok_or_else(RedisError::nonexistent_key)?;
        match compiled {
            Some(query) => values_and_paths(query, root),
            None => get_all_values_and_paths(path.get_path(), root)?,
        }
        .into_iter()
        .map(|(value, target)| {
            if value.get_type() != SelectValueType::Array {
                return Ok(None);
            }
            let _ = crate::array_index::insertion_index(index, value.len().unwrap())?;
            crate::auto_create::validate_array_depth(target.len(), operand_depth)?;
            Ok(Some(target))
        })
        .collect::<RedisResult<Vec<_>>>()?
    };
    if path.is_legacy() {
        json_arr_insert_legacy(
            manager,
            &mut redis_key,
            ctx,
            paths.into_iter().flatten().collect(),
            index,
            args,
            operand_depth,
        )
    } else {
        json_arr_insert_impl(
            manager,
            &mut redis_key,
            ctx,
            paths,
            index,
            args,
            operand_depth,
        )
    }
}

fn json_arr_insert_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    paths: Vec<Option<Vec<String>>>,
    index: i64,
    args: Vec<M::O>,
    operand_depth: usize,
) -> RedisResult {
    let mut res = vec![RedisValue::Null; paths.len()];
    let mut need_notify = false;

    let mut indexed: Vec<(usize, Vec<String>)> = paths
        .into_iter()
        .enumerate()
        .filter_map(|(i, p)| p.map(|path| (i, path)))
        .collect();
    sort_paths_for_mutation(&mut indexed);

    for (orig_idx, p) in indexed {
        need_notify = true;
        res[orig_idx] =
            (redis_key.arr_insert_with_depth(p, &args, index, operand_depth)? as i64).into();
    }

    if need_notify {
        redis_key.notify_keyspace_event(ctx, "json.arrinsert")?;
        manager.apply_changes(ctx);
    }
    Ok(res.into())
}

fn json_arr_insert_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    mut paths: Vec<Vec<String>>,
    index: i64,
    args: Vec<M::O>,
    operand_depth: usize,
) -> RedisResult {
    if paths.is_empty() {
        return Err(err_invalid_path_or("not an array"));
    }
    paths.sort_by(|v1, v2| compare_paths_for_mutation(v1, v2));
    let res = paths.into_iter().try_fold(0, |_, p| {
        redis_key.arr_insert_with_depth(p, &args, index, operand_depth)
    })?;
    redis_key.notify_keyspace_event(ctx, "json.arrinsert")?;
    manager.apply_changes(ctx);
    Ok(res.into())
}

///
/// JSON.ARRLEN <key> [path]
///
#[macro_export]
macro_rules! json_arrlen_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.arrlen",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(1) where path is evaluated to a single value, O(N) where path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Report the length of the JSON array at path in key",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_arr_len_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;
    let path = parse_optional_path(args.next())?;
    let is_legacy = path.is_legacy();
    let key = open_key_read_view(&manager, ctx, &key)?;
    let root = match key.get_value()? {
        Some(k) => k,
        None if is_legacy => {
            return Ok(RedisValue::Null);
        }
        None => {
            return Err(RedisError::nonexistent_key());
        }
    };
    let values = find_all_values(path.get_path(), root, |v| {
        v.get_type() == SelectValueType::Array
    })?;
    if is_legacy && values.is_empty() {
        return Err(err_invalid_path());
    }
    let mut res = vec![];
    for v in values {
        let cur_val: RedisValue = match v {
            Some(v) => match v.len() {
                Some(len) => (len as i64).into(),
                None => {
                    if is_legacy {
                        return Err(err_invalid_path_or("not an array"));
                    }
                    ctx.log_warning("Array type returned None from len()");
                    RedisValue::Null
                }
            },
            _ => {
                if is_legacy {
                    return Err(err_invalid_path_or("not an array"));
                }
                RedisValue::Null
            }
        };
        if is_legacy {
            return Ok(cur_val);
        }
        res.push(cur_val);
    }
    Ok(res.into())
}

///
/// JSON.ARRPOP <key>
///         [FORMAT {STRINGS|EXPAND1|EXPAND}]   /* default is STRINGS */
///         [path [index]]
///
#[macro_export]
macro_rules! json_arrpop_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.arrpop",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: -2,
                complexity: "O(N) when path is evaluated to a single value where N is the size of the array and the specified index is not the last element, O(1) when path is evaluated to a single value and the specified index is the last element, or O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Remove and return the element at the specified index in the array at path",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "format",
                        token: "FORMAT",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "format-token",
                                arg_type: OneOf,
                                subargs: [
                                    {
                                        name: "STRINGS",
                                        arg_type: PureToken,
                                        token: "STRINGS",
                                    },
                                    {
                                        name: "EXPAND1",
                                        arg_type: PureToken,
                                        token: "EXPAND1",
                                    },
                                    {
                                        name: "EXPAND",
                                        arg_type: PureToken,
                                        token: "EXPAND",
                                    }
                                ]
                            }
                        ]
                    },
                    {
                        name: "path_index",
                        arg_type: Block,
                        flags: [Optional],
                        subargs: [
                            {
                                name: "path",
                                arg_type: String,
                            },
                            {
                                name: "index",
                                arg_type: Integer,
                                flags: [Optional],
                            }
                        ]
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_arr_pop_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;

    let is_resp3 = is_resp3(ctx);
    let mut format_options = ReplyFormatOptions::new(is_resp3, ReplyFormat::STRINGS);

    let path = if let Some(arg) = args.next() {
        if arg.try_as_str()?.eq_ignore_ascii_case(CMD_ARG_FORMAT) {
            if let Some(next) = args.next() {
                format_options.format = ReplyFormat::from_str(next.try_as_str()?)?;
                if format_options.format == ReplyFormat::STRING {
                    // ARRPOP FORMAT STRING is not supported
                    return Err(RedisError::Str("ERR wrong reply format"));
                }
                if !format_options.resp3 {
                    return Err(RedisError::Str(
                        "ERR FORMAT argument is not supported on RESP2",
                    ));
                }
                args.next()
            } else {
                // If only the FORMAT subcommand is provided, then it's the path
                Some(arg)
            }
        } else {
            // if it's not FORMAT, then it's the path
            Some(arg)
        }
    } else {
        None
    };

    // Try to retrieve the optional arguments [path [index]]
    let (path, index) = match path {
        None => (Path::default(), i64::MAX),
        Some(s) => {
            let path = Path::new(s.try_as_str()?);
            let index = args.next().map_or(Ok(-1), |arg| arg.parse_integer())?;
            (path, index)
        }
    };
    //args.done()?;

    let mut redis_key = manager.open_key_write(ctx, key)?;
    if path.is_legacy() {
        if format_options.format != ReplyFormat::STRINGS {
            return Err(RedisError::Str(
                "Legacy paths are supported only with FORMAT STRINGS",
            ));
        }

        json_arr_pop_legacy(manager, &mut redis_key, ctx, path.get_path(), index)
    } else {
        json_arr_pop_impl(
            manager,
            &mut redis_key,
            ctx,
            path.get_path(),
            index,
            &format_options,
        )
    }
}

fn json_arr_pop_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    path: &str,
    index: i64,
    format_options: &ReplyFormatOptions,
) -> RedisResult {
    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;

    let mut query = compile_readonly(path)?;
    // Every match at one depth, unless this holder leaves it to the two-phase path
    // below (`None`): each is a different array, so the order the two-phase command
    // pops in (higher indexes first) changes nothing.
    let popped = match query.write_steps() {
        Some(steps) => redis_key.arr_pop_steps(&steps, index)?,
        None => None,
    };
    if let Some(popped) = popped {
        let mut need_notify = false;
        let res = popped
            .into_iter()
            .map(|p| match p.flatten() {
                None => Ok(RedisValue::Null),
                Some(v) => {
                    let v: &M::V = v.borrow();
                    need_notify = true;
                    if format_options.is_resp3_reply() {
                        Ok(KeyValue::value_to_resp3(v, format_options))
                    } else {
                        Ok(serde_json::to_string(v)?.into())
                    }
                }
            })
            .collect::<RedisResult<Vec<_>>>()?;
        if need_notify {
            redis_key.notify_keyspace_event(ctx, "json.arrpop")?;
            manager.apply_changes(ctx);
        }
        return Ok(res.into());
    }

    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let paths = find_all_paths_compiled(query, root, |v| v.get_type() == SelectValueType::Array);
    let mut res = vec![RedisValue::Null; paths.len()];
    let mut need_notify = false;

    let mut indexed: Vec<(usize, Vec<String>)> = paths
        .into_iter()
        .enumerate()
        .filter_map(|(i, p)| p.map(|path| (i, path)))
        .collect();
    sort_paths_for_mutation(&mut indexed);

    for (orig_idx, p) in indexed {
        res[orig_idx] = redis_key.arr_pop(p, index, |v| {
            v.map_or(Ok(RedisValue::Null), |v| {
                need_notify = true;
                if format_options.is_resp3_reply() {
                    Ok(KeyValue::value_to_resp3(v, format_options))
                } else {
                    Ok(serde_json::to_string(&v)?.into())
                }
            })
        })?;
    }
    if need_notify {
        redis_key.notify_keyspace_event(ctx, "json.arrpop")?;
        manager.apply_changes(ctx);
    }
    Ok(res.into())
}

fn json_arr_pop_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    path: &str,
    index: i64,
) -> RedisResult {
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;

    let mut paths = find_paths(path, root, |v| v.get_type() == SelectValueType::Array)?;
    if !paths.is_empty() {
        paths.sort_by(|v1, v2| compare_paths_for_mutation(v1, v2));
        let mut res = Ok(().into());
        for p in paths {
            res = Ok(redis_key.arr_pop(p, index, |v| match v {
                Some(r) => Ok(serde_json::to_string(&r)?.into()),
                None => Ok(().into()),
            })?);
        }
        redis_key.notify_keyspace_event(ctx, "json.arrpop")?;
        manager.apply_changes(ctx);
        res
    } else {
        Err(err_invalid_path_or("not an array"))
    }
}

///
/// JSON.ARRTRIM <key> <path> <start> <stop>
///
#[macro_export]
macro_rules! json_arrtrim_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.arrtrim",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: 5,
                complexity: "O(N) when path is evaluated to a single value where N is the size of the array, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Trim an array so that it contains only the specified inclusive range of elements",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                    },
                    {
                        name: "start",
                        arg_type: Integer,
                    },
                    {
                        name: "stop",
                        arg_type: Integer,
                    }
                ]
            }
        )]
        $item
    };
}
pub fn json_arr_trim_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = Path::new(args.next_str()?);
    let start = args.next_i64()?;
    let stop = args.next_i64()?;

    let mut redis_key = manager.open_key_write(ctx, key)?;

    if path.is_legacy() {
        json_arr_trim_legacy(manager, &mut redis_key, ctx, path.get_path(), start, stop)
    } else {
        json_arr_trim_impl(manager, &mut redis_key, ctx, path.get_path(), start, stop)
    }
}
fn json_arr_trim_impl<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    path: &str,
    start: i64,
    stop: i64,
) -> RedisResult {
    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;

    let mut query = compile_readonly(path)?;
    if let Some(steps) = query.write_steps() {
        // Every match at one depth, unless this holder leaves it to the two-phase path
        // below (`None`): each is a different array, so the order the two-phase command
        // trims in (higher indexes first) changes nothing.
        if let Some(results) = redis_key.arr_trim_steps(&steps, start, stop)? {
            return finish_multi_write(
                manager,
                redis_key,
                ctx,
                "json.arrtrim",
                results,
                None,
                |n: usize| RedisValue::Integer(n as i64),
            );
        }
    }

    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let paths = find_all_paths_compiled(query, root, |v| v.get_type() == SelectValueType::Array);
    let mut res = vec![RedisValue::Null; paths.len()];
    let mut need_notify = false;

    let mut indexed: Vec<(usize, Vec<String>)> = paths
        .into_iter()
        .enumerate()
        .filter_map(|(i, p)| p.map(|path| (i, path)))
        .collect();
    sort_paths_for_mutation(&mut indexed);

    for (orig_idx, p) in indexed {
        need_notify = true;
        res[orig_idx] = (redis_key.arr_trim(p, start, stop)?).into();
    }
    if need_notify {
        redis_key.notify_keyspace_event(ctx, "json.arrtrim")?;
        manager.apply_changes(ctx);
    }
    Ok(res.into())
}

fn json_arr_trim_legacy<M: Manager>(
    manager: M,
    redis_key: &mut M::WriteHolder,
    ctx: &Context,
    path: &str,
    start: i64,
    stop: i64,
) -> RedisResult {
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;

    let mut paths = find_paths(path, root, |v| v.get_type() == SelectValueType::Array)?;
    if paths.is_empty() {
        Err(err_invalid_path_or("not an array"))
    } else {
        paths.sort_by(|v1, v2| compare_paths_for_mutation(v1, v2));
        let mut res = None;
        for p in paths {
            res = Some(redis_key.arr_trim(p, start, stop)?);
        }
        redis_key.notify_keyspace_event(ctx, "json.arrtrim")?;
        manager.apply_changes(ctx);
        // SAFETY: res is modified to Some if there is at least one path
        Ok(res.unwrap().into())
    }
}

///
/// JSON.OBJKEYS <key> [path]
///
#[macro_export]
macro_rules! json_objkeys_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.objkeys",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Return the keys in the object that's referenced by path",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}
pub fn json_obj_keys_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;
    let path = parse_optional_path(args.next())?;

    let key = open_key_read_view(&manager, ctx, &key)?;
    if path.is_legacy() {
        json_obj_keys_legacy::<M>(&key, path.get_path())
    } else {
        json_obj_keys_impl::<M>(&key, path.get_path())
    }
}

fn json_obj_keys_impl<M: Manager>(redis_key: &impl ReadHolder<M::V>, path: &str) -> RedisResult {
    let root = redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;
    let res: RedisValue = {
        let values = find_all_values(path, root, |v| v.get_type() == SelectValueType::Object)?;
        let mut res = vec![];
        for v in values {
            res.push(v.map_or(RedisValue::Null, |v| {
                v.keys()
                    .map(|k| k.collect_vec().into())
                    .unwrap_or(RedisValue::Null)
            }));
        }
        res.into()
    };
    Ok(res)
}

fn json_obj_keys_legacy<M: Manager>(redis_key: &impl ReadHolder<M::V>, path: &str) -> RedisResult {
    // Reject a legacy-normalized projection rather than swallowing the error to nil (see
    // `json_type_legacy`).
    if compile(path).is_ok_and(|q| q.is_projection()) {
        return Err(err_projection_readonly());
    }
    let root = match redis_key.get_value()? {
        Some(v) => v,
        _ => return Ok(RedisValue::Null),
    };
    let value = match KeyValue::new(root).get_first(path) {
        Ok(v) => match v.get_type() {
            SelectValueType::Object => v
                .keys()
                .map(|k| k.collect_vec().into())
                .ok_or_else(|| err_invalid_path_or("not an object"))?,
            _ => {
                return Err(err_invalid_path_or("not an object"));
            }
        },
        _ => RedisValue::Null,
    };
    Ok(value)
}

///
/// JSON.OBJLEN <key> [path]
///
#[macro_export]
macro_rules! json_objlen_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.objlen",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(1) when path is evaluated to a single value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Report the number of keys in the JSON object at path in key",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_obj_len_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    let key = args.next_arg()?;

    let path = parse_optional_path(args.next())?;

    let key = manager.open_key_read(ctx, &key)?;
    if path.is_legacy() {
        json_obj_len_legacy::<M>(&key, path.get_path())
    } else {
        json_obj_len_impl::<M>(&key, ctx, path.get_path())
    }
}

fn json_obj_len_impl<M: Manager>(
    redis_key: &M::ReadHolder,
    ctx: &Context,
    path: &str,
) -> RedisResult {
    let root = redis_key.get_value()?;
    let res = match root {
        Some(root) => find_all_values(path, root, |v| v.get_type() == SelectValueType::Object)?
            .iter()
            .map(|v| {
                v.as_ref().map_or(RedisValue::Null, |v| {
                    v.len()
                        .map(|l| RedisValue::Integer(l as i64))
                        .unwrap_or_else(|| {
                            ctx.log_warning("Object type returned None from len()");
                            RedisValue::Null
                        })
                })
            })
            .collect_vec()
            .into(),
        None => {
            return Err(err_invalid_path_or("not an object"));
        }
    };
    Ok(res)
}

fn json_obj_len_legacy<M: Manager>(redis_key: &M::ReadHolder, path: &str) -> RedisResult {
    match redis_key.get_value()? {
        Some(doc) => match KeyValue::new(doc).obj_len(path)? {
            ObjectLen::Len(l) => Ok(RedisValue::Integer(l as i64)),
            _ => Ok(RedisValue::Null),
        },
        None => Ok(RedisValue::Null),
    }
}

///
/// JSON.CLEAR <key> [path]
///
#[macro_export]
macro_rules! json_clear_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.clear",
                flags: [Write],
                acl_categories: [Write, Single("json")],
                arity: -2,
                complexity: "O(N) when path is evaluated to a single value where N is the size of the values, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "2.0.0",
                summary: "Clear container values (arrays/objects) and set numeric values to 0",
                key_spec: [
                    {
                        flags: [ReadWrite],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_clear_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    if args.len() < 1 || args.len() > 2 {
        return Err(RedisError::WrongArity);
    }

    let key = args.next_arg()?;

    let path = parse_optional_path(args.next())?;
    let path = path.get_path();

    let mut redis_key = manager.open_key_write(ctx, key)?;

    redis_key
        .get_value()?
        .ok_or_else(RedisError::nonexistent_key)?;

    let mut query = compile_readonly(path)?;
    // Every match at one depth, none selected twice: no match is nested in another, so
    // clear where the walk finds it, in the order the two-phase command clears in,
    // unless this holder leaves it to the two-phase path below (`None`). A union can
    // select a position twice, and the two-phase command filters both before clearing
    // either; a recursive descent can match a node and its descendants, which the
    // two-phase path prunes to the outermost.
    let walked = match query.write_steps() {
        Some(steps) if !has_union(&steps) => redis_key.clear_steps(&steps)?,
        _ => None,
    };
    let cleared = match walked {
        Some(cleared) => cleared,
        None => {
            let root = redis_key
                .get_value()?
                .ok_or_else(RedisError::nonexistent_key)?;
            let mut paths = find_paths_compiled(query, root, |v| clear_takes(v.as_ref()));
            // Skip nested matches because clearing their parent already removes them.
            prepare_paths_for_updating(&mut paths);
            paths
                .into_iter()
                .try_fold(0, |acc, p| redis_key.clear(p).map(|v| acc + v))?
        }
    };
    if cleared > 0 {
        redis_key.notify_keyspace_event(ctx, "json.clear")?;
        manager.apply_changes(ctx);
    }
    Ok(cleared.into())
}

///
/// JSON.DEBUG <subcommand & arguments>
///
/// subcommands:
/// MEMORY <key> [path]
/// HELP
///
#[macro_export]
macro_rules! json_debug_command {
    ($item:item) => {
        #[::redis_module_macros::command(
                            {
                                name: "json.debug",
                                flags: [ReadOnly],
                                acl_categories: [Read, Single("json")],
                                arity: -2,
                                complexity: "N/A",
                                since: "1.0.0",
                                summary: "This is a container command for debugging related tasks",
                                tips: "dont_cache",
                                key_spec: [
                                    {
                                        flags: [ReadOnly],
                                        begin_search: Keyword({ keyword: "MEMORY", startfrom: 1 }),
                                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                                    }
                                ],
                                args: [
                                    {
                                        name: "subcommand",
                                        arg_type: OneOf,
                                        subargs: [
                                            {
                                                name: "memory",
                                                arg_type: PureToken,
                                                token: "MEMORY",
                                            },
                                            {
                                                name: "help",
                                                arg_type: PureToken,
                                                token: "HELP",
                                            }
                                        ]
                                    },
                                    {
                                        name: "key",
                                        arg_type: Key,
                                        key_spec_index: 0,
                                        flags: [Optional],
                                    },
                                    {
                                        name: "path",
                                        arg_type: String,
                                        flags: [Optional],
                                    }
                                ],
                            }
                        )]
        $item
    };
}

pub fn json_debug_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);
    match args.next_str()?.to_uppercase().as_str() {
        "MEMORY" => {
            let key = args.next_arg()?;
            crate::path_expiration::sweep(&manager, ctx, &key)?;
            let path = parse_optional_path(args.next())?;

            let key = manager.open_key_read(ctx, &key)?;
            if path.is_legacy() {
                Ok(match key.get_value()? {
                    Some(doc) => {
                        M::get_memory(KeyValue::new(doc).get_first(path.get_path())?.as_ref())?
                    }
                    None => 0,
                }
                .into())
            } else {
                Ok(match key.get_value()? {
                    Some(doc) => KeyValue::new(doc)
                        .get_values(path.get_path())?
                        .into_iter()
                        .map(|v| M::get_memory(v.as_ref()))
                        .try_collect()?,
                    None => vec![],
                }
                .into())
            }
        }
        "DEFRAG_INFO" => defrag_info(ctx),
        "HELP" => {
            let results = vec![
                "MEMORY <key> [path] - reports memory usage",
                "HELP                - this message",
            ];
            Ok(results.into())
        }
        _ => Err(RedisError::Str(
            "ERR unknown subcommand - try `JSON.DEBUG HELP`",
        )),
    }
}

///
/// JSON.RESP <key> [path]
///
#[macro_export]
macro_rules! json_resp_command {
    ($item:item) => {
        #[::redis_module_macros::command(
            {
                name: "json.resp",
                flags: [ReadOnly],
                acl_categories: [Read, Single("json")],
                arity: -2,
                complexity: "O(N) when path is evaluated to a single value, where N is the size of the value, O(N) when path is evaluated to multiple values, where N is the size of the key",
                since: "1.0.0",
                summary: "Return the JSON in key in Redis serialization protocol specification form",
                key_spec: [
                    {
                        flags: [ReadOnly],
                        begin_search: Index({ index: 1 }),
                        find_keys: Range({ last_key: 0, steps: 1, limit: 0 }),
                    }
                ],
                args: [
                    {
                        name: "key",
                        arg_type: Key,
                        key_spec_index: 0,
                    },
                    {
                        name: "path",
                        arg_type: String,
                        flags: [Optional],
                    }
                ]
            }
        )]
        $item
    };
}

pub fn json_resp_command_impl<M: Manager>(
    manager: M,
    ctx: &Context,
    args: Vec<RedisString>,
) -> RedisResult {
    let mut args = args.into_iter().skip(1);

    let key = args.next_arg()?;
    let path = match args.next() {
        None => Path::default(),
        Some(s) => Path::new(s.try_as_str()?),
    };

    let key = open_key_read_view(&manager, ctx, &key)?;
    key.get_value()?.map_or(Ok(RedisValue::Null), |doc| {
        KeyValue::new(doc).resp_serialize(path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    mod path_cache_admission {
        use super::*;
        use crate::ivalue_manager::RedisIValueJsonKeyManager;
        use ijson::IValue;
        use json_path::json_path::QueryRoot;

        // Each test runs on its own thread, so each starts with an empty path cache.

        fn manager() -> RedisIValueJsonKeyManager<'static> {
            RedisIValueJsonKeyManager {
                phantom: std::marker::PhantomData,
            }
        }

        fn doc() -> IValue {
            serde_json::from_str(r#"{"items":[{"qty":7},{"qty":1}]}"#).unwrap()
        }

        fn is_cached(path: &str) -> bool {
            matches!(compile(path).unwrap().root, QueryRoot::Ir(_))
        }

        /// MSET with auto-create validates a path in pass one, then compiles and
        /// applies it in pass two: one command, one sighting.
        fn mset_validate_and_prepare(path: &str, doc: &IValue) {
            validate_mset_path(doc, compile(path).unwrap()).unwrap();
            let value = IValue::from(1);
            let prepared = prepare_set(
                &manager(),
                doc,
                compile(path).unwrap(),
                &value,
                SetOptions::None,
            )
            .unwrap();
            assert_eq!(prepared.updates.len(), 1);
        }

        #[test]
        fn one_mset_does_not_cache_its_path() {
            let (doc, path) = (doc(), "$.items[?(@.qty>5)]");
            mset_validate_and_prepare(path, &doc);
            assert!(!is_cached(path));
            // The same path in a second MSET is a reuse.
            mset_validate_and_prepare(path, &doc);
            assert!(is_cached(path));
        }

        /// A SET that matches nothing evaluates clones of one compile to look for
        /// targets and to check an index it cannot create.
        #[test]
        fn one_set_without_a_match_does_not_cache_its_path() {
            let doc = doc();
            // A quote in the key leaves the path to pest. It names no node.
            let path = r#"$["it's"][5]"#;
            let set = || {
                let query = compile(path).unwrap();
                assert!(matches!(query.root, QueryRoot::Pest(_)));
                let value = IValue::from(1);
                let err = prepare_set(&manager(), &doc, query.clone(), &value, SetOptions::None)
                    .err()
                    .unwrap();
                assert_eq!(err.to_string(), "ERR array index out of range");
                assert_eq!(
                    nothing_to_write(query, &doc).unwrap_err().to_string(),
                    "ERR array index out of range"
                );
            };
            set();
            assert!(!is_cached(path));
            set();
            assert!(is_cached(path));
        }
    }

    #[test]
    fn test_prepare_paths_for_updating_with_numeric_pathes() {
        let mut pathes = vec![
            vec!["0".to_string()],
            vec!["1".to_string()],
            vec!["2".to_string()],
            vec!["3".to_string()],
            vec!["4".to_string()],
            vec!["5".to_string()],
            vec!["6".to_string()],
            vec!["7".to_string()],
            vec!["8".to_string()],
            vec!["9".to_string()],
            vec!["10".to_string()],
            vec!["20".to_string()],
            vec!["30".to_string()],
            vec!["40".to_string()],
            vec!["50".to_string()],
            vec!["60".to_string()],
            vec!["100".to_string()],
        ];
        let pathes_expected = pathes.clone().into_iter().rev().collect::<Vec<_>>();
        prepare_paths_for_updating(&mut pathes);
        assert_eq!(pathes, pathes_expected);
    }

    #[test]
    fn test_prepare_paths_for_updating_deduplicates_numeric_named_paths() {
        let path = |segments: &[&str]| segments.iter().map(|s| s.to_string()).collect_vec();
        let mut paths = vec![
            path(&["1", "0"]),
            path(&["01", "0"]),
            path(&["1", "0"]),
            path(&["1", "2"]),
        ];
        prepare_paths_for_updating(&mut paths);
        assert_eq!(
            paths,
            vec![path(&["1", "2"]), path(&["01", "0"]), path(&["1", "0"])]
        );
    }

    #[test]
    fn typed_update_paths_preserve_order_deduplication_and_overlap_pruning() {
        use json_path::json_path::{PTracker, PTrackerElement};
        use PTrackerElement::{Index, Key};
        let mut paths = vec![
            PTracker {
                elements: vec![Key("items".into()), Index(2)],
            },
            PTracker {
                elements: vec![Key("items".into()), Index(10)],
            },
            PTracker {
                elements: vec![Key("2".into())],
            },
            PTracker {
                elements: vec![Key("10".into())],
            },
            PTracker {
                elements: vec![Key("02".into())],
            },
            PTracker {
                elements: vec![Key("a".into()), Key("b".into())],
            },
            PTracker {
                elements: vec![Key("a,b".into())],
            },
            PTracker {
                elements: vec![Key("a".into())],
            },
            PTracker {
                elements: vec![Key("a".into())],
            },
            PTracker {
                elements: vec![Key("".into())],
            },
        ];
        let mut expected: Vec<_> = paths
            .iter()
            .cloned()
            .map(UserPathTracker::to_string_path)
            .collect();
        prepare_paths_for_updating(&mut expected);
        prepare_typed_paths_for_updating(&mut paths);
        assert_eq!(
            paths
                .iter()
                .cloned()
                .map(UserPathTracker::to_string_path)
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            paths
                .iter()
                .filter(|path| path.elements == [Key("a".into())])
                .count(),
            1
        );
        assert!(paths
            .iter()
            .any(|path| path.elements == [Key("a,b".into())]));
        let indices: Vec<_> = paths
            .iter()
            .filter_map(|path| match path.elements.last() {
                Some(Index(index)) => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(indices, vec![10, 2]);
        let numeric_keys: Vec<_> = paths
            .iter()
            .filter_map(|path| match path.elements.as_slice() {
                [Key(key)] if key.parse::<usize>().is_ok() => Some(key.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(numeric_keys, vec!["10", "02", "2"]);
        paths.push(PTracker {
            elements: Vec::new(),
        });
        prepare_typed_paths_for_updating(&mut paths);
        assert_eq!(
            paths,
            vec![PTracker {
                elements: Vec::new()
            }]
        );
    }

    #[test]
    fn test_prepare_paths_for_updating_keeps_comma_named_siblings() {
        let path = |segments: &[&str]| segments.iter().map(|s| s.to_string()).collect_vec();
        let mut paths = vec![path(&["a"]), path(&["a,b"]), path(&["a", "b"])];
        prepare_paths_for_updating(&mut paths);
        // `a,b` is a sibling of `a`, not nested under it; `a`/`b` is nested and dropped
        paths.sort();
        assert_eq!(paths, vec![path(&["a"]), path(&["a,b"])]);
    }
}
