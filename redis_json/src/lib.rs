/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

extern crate redis_module;

use redis_module::native_types::RedisType;
use redis_module::raw::RedisModuleTypeMethods;
#[cfg(not(feature = "as-library"))]
use redis_module::AclCategory;
#[cfg(not(feature = "as-library"))]
use redis_module::InfoContext;

#[cfg(not(feature = "as-library"))]
use redis_module::Status;

#[cfg(not(feature = "as-library"))]
use redis_module::RedisResult;
use redis_module::{Context, RedisValue};

#[cfg(not(feature = "as-library"))]
use redis_module::key::KeyFlags;

#[cfg(any(not(feature = "as-library"), test))]
use crate::c_api::{
    json_api_alloc_json, json_api_free_iter, json_api_free_json, json_api_free_key_values_iter,
    json_api_get, json_api_get_array, json_api_get_at, json_api_get_boolean, json_api_get_double,
    json_api_get_int, json_api_get_json, json_api_get_json_from_iter, json_api_get_key_value,
    json_api_get_len, json_api_get_string, json_api_get_type,
    json_api_get_value_from_handle_internal, json_api_get_with_path, json_api_is_json,
    json_api_len, json_api_next, json_api_next_key_value, json_api_open_key_internal,
    json_api_open_key_with_flags_internal, json_api_reset_iter, LLAPI_CTX,
};

use crate::commands::{
    json_arr_append_command_impl, json_arr_index_command_impl, json_arr_insert_command_impl,
    json_arr_len_command_impl, json_arr_pop_command_impl, json_arr_trim_command_impl,
    json_bool_toggle_command_impl, json_clear_command_impl, json_copy_command_impl,
    json_count_command_impl, json_debug_command_impl, json_del_command_impl, json_get_command_impl,
    json_merge_command_impl, json_mget_command_impl, json_mset_command_impl,
    json_num_incrby_command_impl, json_num_multby_command_impl, json_num_powby_command_impl,
    json_obj_keys_command_impl, json_obj_len_command_impl, json_path_command_impl,
    json_resp_command_impl, json_set_command_impl, json_str_append_command_impl,
    json_str_len_command_impl, json_type_command_impl,
};
use crate::redisjson::Format;

mod array_index;
pub mod auto_create;
mod backward;
pub mod c_api;
pub mod commands;
pub mod defrag;
mod formatter;
pub mod ivalue_manager;
mod key_value;
pub mod manager;
pub mod number;
pub mod path_expiration;
pub mod rdb_persistence;
#[doc(hidden)]
pub use rdb_persistence::{
    DEFAULT_RDB_DICTIONARY_MAX_MEMORY_PERCENT, RDB_DICTIONARY_MAX_MEMORY_PERCENT,
};
pub mod redisjson;

#[doc(hidden)]
pub use backward::LEGACY_RDB_DEPTH_LIMIT;

pub const GIT_SHA: Option<&str> = std::option_env!("GIT_SHA");
pub const GIT_BRANCH: Option<&str> = std::option_env!("GIT_BRANCH");
pub const MODULE_NAME: &str = "ReJSON";
pub const MODULE_TYPE_NAME: &str = "ReJSON-RL";

pub const REDIS_JSON_TYPE_VERSION: i32 = 5;

pub static REDIS_JSON_TYPE: RedisType = RedisType::new(
    MODULE_TYPE_NAME,
    REDIS_JSON_TYPE_VERSION,
    RedisModuleTypeMethods {
        version: redis_module::TYPE_METHOD_VERSION,

        rdb_load: Some(redisjson::type_methods::rdb_load),
        rdb_save: Some(redisjson::type_methods::rdb_save),
        aof_rewrite: None, // TODO add support
        free: Some(redisjson::type_methods::free),

        // Currently unused by Redis
        mem_usage: Some(redisjson::type_methods::mem_usage),
        digest: None,

        // Auxiliary data (v2)
        aux_load: None,
        aux_save: None,
        aux_save_triggers: 0,

        free_effort: None,
        unlink: None,
        copy: Some(redisjson::type_methods::copy),
        defrag: Some(defrag::defrag),

        free_effort2: None,
        unlink2: None,
        copy2: None,
        mem_usage2: None,
        aux_save2: None,
    },
);
/////////////////////////////////////////////////////

/// Run optional setup before selecting a manager. The setup result is ignored for LLAPI use;
/// command wrappers check their hook separately and return its error before calling this macro.
#[macro_export]
macro_rules! run_on_manager {
    (
    $(pre_command: $pre_command_expr:expr,)?
    get_manage: {
        $( $condition:expr => $manager_ident:ident { $($field:ident: $value:expr),* $(,)? } ),* $(,)?
        _ => $default_manager:expr $(,)?
    },
    run: $run_expr:expr,
    ) => {{
        // Shared API calls use the hook for setup; command wrappers propagate errors separately.
        $(let _ = $pre_command_expr();)?

        $(
            if $condition {
                let mngr = $manager_ident {
                    $( $field: $value, )*
                };
                return $run_expr(mngr);
            }
        )*

        // Handle default case (Option<Manager>)
        match $default_manager {
            Some(mngr) => $run_expr(mngr),
            None => {
                let mngr = $crate::ivalue_manager::RedisIValueJsonKeyManager {
                    phantom: PhantomData,
                };
                $run_expr(mngr)
            }
        }
    }};
}

/// The pre-command hook returns `RedisResult<()>`; errors stop JSON commands before dispatch.
/// Shared C API calls still run the hook for setup but ignore its result.
/// Omit `pre_command_function` when no setup or command guard is needed.
/// Consumers requiring per-call setup must supply it.
/// LLAPI calls pass empty arguments; setup must still complete when returning an error.
/// This hook guards JSON commands, not access through the shared C API.
/// The `init` callback may select one string dictionary implementation for all managers
/// through [`rdb_persistence::set_dictionary_factory`]; omission uses the address dictionary.
#[macro_export]
macro_rules! redis_json_module_create {
    (
        data_types: [
            $($data_type:ident),* $(,)*
        ],
        $(pre_command_function: $pre_command_function_expr:expr,)?
        get_manage: {
            $( $condition:expr => $manager_ident:ident { $($field:ident: $value:expr),* $(,)? } ),* $(,)?
            _ => $default_manager:expr $(,)?
        },
        version: $version:expr,
        init: $init_func:expr,
        info: $info_func:ident,
    ) => {

        use redis_module::RedisString;
        use std::marker::PhantomData;
        use std::os::raw::{c_double, c_int, c_longlong};
        use redis_module::raw as rawmod;
        use rawmod::ModuleOptions;
        use redis_module::redis_module;
        use redis_module::logging::RedisLogLevel;

        use std::{
            ffi::{CStr, CString},
            os::raw::{c_char, c_void},
        };
        use libc::size_t;
        use std::collections::HashMap;
        use $crate::c_api::create_rmstring;

        macro_rules! json_command {
            (@auto_sweep sweep_first_key) => { true };
            (@auto_sweep no_auto_sweep) => { false };
            ($cmd:path, $policy:ident) => {
                |ctx: &Context, args: Vec<RedisString>| -> RedisResult {
                    $($pre_command_function_expr(ctx, &args)?;)?
                    run_on_manager!(
                        get_manage: {
                            $( $condition => $manager_ident { $($field: $value),* } ),*
                            _ => $default_manager
                        },
                        run: |mngr| {
                            if json_command!(@auto_sweep $policy) {
                                if let Some(key) = args.get(1) {
                                    $crate::path_expiration::sweep(&mngr, ctx, key)?;
                                }
                            }
                            $cmd(mngr, ctx, args)
                        },
                    )
                }
            };
        }

        // Wrap the commands in the macro that will generate the command info and register the command itself
        // We can't call json_command from commands.rs

        json_get_command!(
            pub fn json_get(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_get_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_copy_command!(
            pub fn json_copy(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_copy_command_impl, no_auto_sweep)(ctx, args)
            }
        );

        json_set_command!(
            pub fn json_set(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_set_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_merge_command!(
            pub fn json_merge(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_merge_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_mset_command!(
            pub fn json_mset(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                // TODO(MOD-20230): Sweep path expirations for each JSON.MSET key.
                json_command!(json_mset_command_impl, no_auto_sweep)(ctx, args)
            }
        );

        json_mget_command!(
            pub fn json_mget(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                // TODO(MOD-20230): Sweep path expirations for each JSON.MGET key.
                json_command!(json_mget_command_impl, no_auto_sweep)(ctx, args)
            }
        );

        json_count_command!(
            pub fn json_count(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_count_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_path_command!(
            pub fn json_path(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_path_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_expire_command!(
            "json.expireat",
            "Set expiry for JSON path using an absolute Unix timestamp (seconds)",
            "unix-time-seconds", UnixTime,
            pub fn json_expireat(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expire_command_impl::<_, 1000, false>, sweep_first_key)(ctx, args)
            }
        );

        json_expire_command!(
            "json.pexpireat",
            "Set expiry for JSON path using an absolute Unix timestamp (milliseconds)",
            "unix-time-milliseconds", UnixTime,
            pub fn json_pexpireat(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expire_command_impl::<_, 1, false>, sweep_first_key)(ctx, args)
            }
        );

        json_expire_command!(
            "json.expire",
            "Set the time to live for JSON paths in seconds",
            "seconds", Integer,
            pub fn json_expire(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expire_command_impl::<_, 1000, true>, sweep_first_key)(ctx, args)
            }
        );

        json_expire_command!(
            "json.pexpire",
            "Set the time to live for JSON paths in milliseconds",
            "milliseconds", Integer,
            pub fn json_pexpire(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expire_command_impl::<_, 1, true>, sweep_first_key)(ctx, args)
            }
        );

        $crate::json_deadline_command!("json.expiretime", "Get the absolute path expiration time in seconds", ReadOnly, Read, [ReadOnly, Access],
            pub fn json_expiretime(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expiretime_command_impl::<_, 1000, false>, no_auto_sweep)(ctx, args)
            }
        );

        $crate::json_deadline_command!("json.pexpiretime", "Get the absolute path expiration time in milliseconds", ReadOnly, Read, [ReadOnly, Access],
            pub fn json_pexpiretime(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expiretime_command_impl::<_, 1, false>, no_auto_sweep)(ctx, args)
            }
        );

        $crate::json_deadline_command!("json.ttl", "Get the remaining time to live for JSON paths in seconds", ReadOnly, Read, [ReadOnly, Access],
            pub fn json_ttl(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expiretime_command_impl::<_, 1000, true>, no_auto_sweep)(ctx, args)
            }
        );

        $crate::json_deadline_command!("json.pttl", "Get the remaining time to live for JSON paths in milliseconds", ReadOnly, Read, [ReadOnly, Access],
            pub fn json_pttl(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_expiretime_command_impl::<_, 1, true>, no_auto_sweep)(ctx, args)
            }
        );

        $crate::json_deadline_command!("json.persist", "Remove path expiration without deleting the value", Write, Write, [ReadWrite, Update],
            pub fn json_persist(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!($crate::commands::json_persist_command_impl, no_auto_sweep)(ctx, args)
            }
        );

        json_type_command!(
            pub fn json_type(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_type_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_del_command!(
            "json.del",
            pub fn json_del(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_del_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_del_command!(
            "json.forget",
            pub fn json_forget(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_del(ctx, args)
            }
        );

        json_numincrby_command!(
            pub fn json_num_incrby(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_num_incrby_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_nummultby_command!(
            pub fn json_num_multby(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_num_multby_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_numpowby_command!(
            pub fn json_num_powby(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_num_powby_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_toggle_command!(
            pub fn json_toggle(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_bool_toggle_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_strappend_command!(
            pub fn json_strappend(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_str_append_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_strlen_command!(
            pub fn json_strlen(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_str_len_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_arrappend_command!(
            pub fn json_arrappend(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_arr_append_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_arrindex_command!(
            pub fn json_arrindex(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_arr_index_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_arrinsert_command!(
            pub fn json_arrinsert(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_arr_insert_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_arrlen_command!(
            pub fn json_arrlen(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_arr_len_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_arrpop_command!(
            pub fn json_arrpop(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_arr_pop_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_arrtrim_command!(
            pub fn json_arrtrim(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_arr_trim_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_objkeys_command!(
            pub fn json_objkeys(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_obj_keys_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_objlen_command!(
            pub fn json_objlen(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_obj_len_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_clear_command!(
            pub fn json_clear(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_clear_command_impl, sweep_first_key)(ctx, args)
            }
        );

        json_debug_command!(
            pub fn json_debug(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_debug_command_impl, no_auto_sweep)(ctx, args)
            }
        );

        json_resp_command!(
            pub fn json_resp(ctx: &Context, args: Vec<RedisString>) -> RedisResult {
                json_command!(json_resp_command_impl, sweep_first_key)(ctx, args)
            }
        );

        #[cfg(not(test))]
        macro_rules! get_allocator {
            () => {
                redis_module::alloc::RedisAlloc
            };
        }

        #[cfg(test)]
        macro_rules! get_allocator {
            () => {
                std::alloc::System
            };
        }

        redis_json_module_export_shared_api! {
            get_manage: {
                $( $condition => $manager_ident { $($field: $value),* } ),*
                _ => $default_manager
            },
            $(pre_command_function: $pre_command_function_expr,)?
        }

        unsafe extern "C" fn json_expiration_cron(raw_ctx: *mut rawmod::RedisModuleCtx, _: rawmod::RedisModuleEvent, _: u64, data: *mut c_void) {
            let ctx = &Context::new(raw_ctx);
            // SAFETY: the CronLoop v1 subscription supplies RedisModuleCronLoopV1 for this call.
            let hz = unsafe { (*data.cast::<rawmod::RedisModuleCronLoopV1>()).hz };
            $crate::path_expiration::active::cycle(ctx, hz, |key| {
                $($pre_command_function_expr(ctx, &Vec::new())?;)?
                run_on_manager!(
                    get_manage: {
                        $( $condition => $manager_ident { $($field: $value),* } ),*
                        _ => $default_manager
                    },
                    run: |mngr| $crate::path_expiration::sweep(&mngr, ctx, key),
                )
            });
        }

        fn initialize(ctx: &Context, args: &[RedisString]) -> Status {
            $crate::setup_panic_handler();

            ctx.log_notice(&format!("version: {} git sha: {} branch: {}",
                $version,
                match GIT_SHA { Some(val) => val, _ => "unknown"},
                match GIT_BRANCH { Some(val) => val, _ => "unknown"},
                ));
            export_shared_api(ctx);
            ctx.set_module_options(ModuleOptions::HANDLE_IO_ERRORS);
            ctx.log_notice("Enabled diskless replication");
            // Always enable thread-safe cache for ASM support
            // RwLock has zero overhead when there's no contention
            if let Err(e) = $crate::init_ijson_shared_string_cache(true) {
                ctx.log(RedisLogLevel::Warning, &format!("Failed initializing shared string cache, {e}."));
                return Status::Err;
            }
            ctx.log_notice("Initialized shared string cache, thread safe: true.");
            if $crate::path_expiration::init(ctx, Some(json_expiration_cron)) != Status::Ok || $crate::init_rdb_persistence(ctx) != Status::Ok {
                return Status::Err;
            }
            // Mirror Redis core's `hide-user-data-from-log` so our trace logs
            // redact user data whenever the server is configured to hide it.
            $crate::sync_hide_user_data_from_log(ctx);
            $init_func(ctx, args)
        }

        fn json_init_config(ctx: &Context, args: &[RedisString]) -> Status{
            if args.len() % 2 != 0 {
                ctx.log(RedisLogLevel::Warning, "RedisJson arguments must be key:value pairs");
                return Status::Err;
            }
            let mut args_map = HashMap::<String, String>::new();
            for i in (0..args.len()).step_by(2) {
                args_map.insert(args[i].to_string_lossy(), args[i + 1].to_string_lossy());
            }

            Status::Ok
        }

        use AclCategory as ACL;
        redis_module! {
            name: $crate::MODULE_NAME,
            version: $version,
            allocator: (get_allocator!(), get_allocator!()),
            data_types: [$($data_type,)*],
            acl_categories: [ACL::from("json"), ],
            init: json_init_config,
            init: initialize,
            info: $info_func,
            configurations: [
                i64: [[
                    "json-active-expire-time-percent",
                    &$crate::path_expiration::active::TIME_PERCENT,
                    $crate::path_expiration::active::DEFAULT_TIME_PERCENT,
                    0,
                    $crate::path_expiration::active::MAX_TIME_PERCENT,
                    ::redis_module::configuration::ConfigurationFlags::UNPREFIXED,
                    None
                ], [
                    "json-rdb-dictionary-max-memory-percent",
                    &$crate::RDB_DICTIONARY_MAX_MEMORY_PERCENT,
                    $crate::DEFAULT_RDB_DICTIONARY_MAX_MEMORY_PERCENT,
                    0,
                    100,
                    ::redis_module::configuration::ConfigurationFlags::UNPREFIXED,
                    None
                ]],
                string: [],
                bool: [[
                    "json-auto-create-deep-paths",
                    &$crate::auto_create::AUTO_CREATE_DEEP_PATHS,
                    false,
                    ::redis_module::configuration::ConfigurationFlags::UNPREFIXED,
                    None
                ], [
                    "json-legacy-rdb-depth-limit",
                    &$crate::LEGACY_RDB_DEPTH_LIMIT,
                    false,
                    ::redis_module::configuration::ConfigurationFlags::UNPREFIXED,
                    None
                ]],
                enum: [],
                module_args_as_configuration: true,
            ]
        }
    }
}

#[cfg(not(feature = "as-library"))]
const fn dummy_init(_ctx: &Context, _args: &[RedisString]) -> Status {
    Status::Ok
}

#[doc(hidden)]
pub fn init_rdb_persistence(ctx: &Context) -> redis_module::Status {
    rdb_persistence::init(ctx)
}

pub fn init_ijson_shared_string_cache(is_bigredis: bool) -> Result<(), String> {
    ijson::init_shared_string_cache(is_bigredis)
}

pub fn setup_panic_handler() {
    use redis_module::logging::log_warning;
    use std::panic;

    let default_hook = panic::take_hook();

    panic::set_hook(Box::new(move |panic_info| {
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Unknown panic payload".to_string()
        };

        let location = panic_info
            .location()
            .map(|location| {
                format!(
                    " at {}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or("UNKNOWN PANIC LOCATION".to_string());

        let message = format!("PANIC in RedisJSON module: {payload}{location}");

        log_warning(&message);
        default_hook(panic_info);
    }));
}

/// Whether a `CONFIG GET` reply says `yes`.
fn config_is_yes(reply: RedisValue) -> bool {
    // RESP2 replies with a flat `[name, value]` array, RESP3 with a `{name: value}` map.
    let value = match reply {
        RedisValue::Array(mut items) if items.len() == 2 => items.pop(),
        RedisValue::Map(map) => map.into_values().next(),
        _ => None,
    };
    matches!(
        value,
        Some(RedisValue::SimpleString(s) | RedisValue::BulkString(s)) if s == "yes"
    )
}

/// Read a yes/no Redis server config, such as `hide-user-data-from-log`, via `CONFIG GET`.
/// Returns `false` (the server's own default for that one) when the config cannot be read
/// or parsed, as on a core that lacks it.
pub(crate) fn read_yes_no_config(ctx: &Context, name: &str) -> bool {
    ctx.call("CONFIG", &["GET", name]).is_ok_and(config_is_yes)
}

/// Refresh the json path engine's cached copy of Redis' `hide-user-data-from-log`
/// server config, so its trace logs redact user data exactly when Redis core
/// does. Called once at module load and again on every relevant `CONFIG SET`.
pub fn sync_hide_user_data_from_log(ctx: &Context) {
    json_path::set_hide_user_data_from_log(read_yes_no_config(ctx, "hide-user-data-from-log"));
}

/// Keep the cached `hide-user-data-from-log` value in sync when it is changed at
/// runtime via `CONFIG SET`.
#[::redis_module_macros::config_changed_event_handler]
fn hide_user_data_config_changed(ctx: &Context, changed_configs: &[&str]) {
    if changed_configs.contains(&"hide-user-data-from-log") {
        sync_hide_user_data_from_log(ctx);
    }
}

#[cfg(not(feature = "as-library"))]
const fn dummy_info(_ctx: &InfoContext, _for_crash_report: bool) {}

const fn version() -> i32 {
    let string = env!("CARGO_PKG_VERSION");
    let mut bytes = string.as_bytes();
    let mut value: i32 = 0;
    let mut result = 0;
    let mut multiplier = 10000;

    while let [byte, rest @ ..] = bytes {
        bytes = rest;
        match byte {
            b'0'..=b'9' => {
                value = value * 10 + (*byte - b'0') as i32;
            }
            b'.' => {
                result += value * multiplier;
                multiplier /= 100;
                value = 0;
            }
            _ => {
                // The provided string is not a valid version specification.
                unreachable!()
            }
        }
    }

    result + value
}

#[cfg(not(feature = "as-library"))]
redis_json_module_create! {
    data_types: [REDIS_JSON_TYPE],
    get_manage: {
    _ => Some(crate::ivalue_manager::RedisIValueJsonKeyManager {
        phantom: PhantomData,
    })
    },
    version: version(),
    init: dummy_init,
    info: dummy_info,
}

#[cfg(test)]
mod tests {
    use super::*;
    use redis_module::redisvalue::RedisValueKey;
    use redis_module::RedisError;

    // Unit tests run concurrently without invoking the Redis module initializer.
    #[ctor::ctor]
    fn initialize_test_string_cache() {
        ijson::init_shared_string_cache(true).expect("initialize test string cache");
    }

    #[test]
    fn a_config_reply_is_yes_only_when_it_holds_the_value_yes() {
        let name = || RedisValue::SimpleString("a-config".to_owned());
        let value = |text: &str| RedisValue::SimpleString(text.to_owned());
        let pair = |value: RedisValue| RedisValue::Array(vec![name(), value]);
        let map = |value: RedisValue| {
            RedisValue::Map(std::collections::HashMap::from([(
                RedisValueKey::String("a-config".to_owned()),
                value,
            )]))
        };
        for (said, expected) in [("yes", true), ("no", false)] {
            assert_eq!(config_is_yes(pair(value(said))), expected);
            assert_eq!(config_is_yes(map(value(said))), expected);
        }
        // A core without the config has no such reply, and nothing else is an answer either.
        for reply in [
            RedisValue::Array(Vec::new()),
            RedisValue::Map(std::collections::HashMap::new()),
            RedisValue::Array(vec![name()]),
            pair(RedisValue::Integer(1)),
            RedisValue::Null,
            RedisValue::StringBuffer(b"ERR unknown command".to_vec()),
        ] {
            assert!(!config_is_yes(reply.clone()), "{reply:?}");
        }
    }

    #[cfg(feature = "as-library")]
    use crate::c_api::get_llapi_ctx;
    #[cfg(feature = "as-library")]
    use redis_module::{key::KeyFlags, AclCategory, InfoContext, RedisResult, Status};

    #[cfg(feature = "as-library")]
    thread_local! {
        static HOOK_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    // Exercise a consumer's hook without duplicating the OSS module's exported symbols.
    #[cfg(feature = "as-library")]
    redis_json_module_create! {
        data_types: [],
        pre_command_function: self::pre_command,
        get_manage: {
            _ => None::<crate::ivalue_manager::RedisIValueJsonKeyManager>
        },
        version: 1,
        init: |_, _| {
            crate::rdb_persistence::set_dictionary_factory(|| {
                Box::new(ijson::ContentDictionary::default())
            });
            Status::Ok
        },
        info: info,
    }

    #[cfg(feature = "as-library")]
    fn pre_command(_ctx: &Context, _args: &[RedisString]) -> RedisResult<()> {
        if HOOK_FAILS.get() {
            return Err(RedisError::Str("ERR commands disabled"));
        }
        Ok(())
    }

    #[cfg(feature = "as-library")]
    fn info(_ctx: &InfoContext, _for_crash_report: bool) {}

    #[cfg(not(feature = "as-library"))]
    #[test]
    fn command_without_pre_command_runs() {
        fn command_handler<M>(_manager: M, _ctx: &Context, _args: Vec<RedisString>) -> RedisResult {
            Ok(RedisValue::SimpleStringStatic("executed"))
        }

        let result = json_command!(command_handler, sweep_first_key)(&Context::dummy(), Vec::new());

        assert_eq!(result.unwrap(), RedisValue::SimpleStringStatic("executed"));
    }

    #[cfg(feature = "as-library")]
    #[test]
    fn pre_command_error_skips_command() {
        fn command_handler<M>(_manager: M, _ctx: &Context, _args: Vec<RedisString>) -> RedisResult {
            panic!("command handler must not run after a pre-command error");
        }

        HOOK_FAILS.set(true);
        let result = json_command!(command_handler, sweep_first_key)(&Context::dummy(), Vec::new());

        assert!(matches!(
            result,
            Err(RedisError::Str("ERR commands disabled"))
        ));
    }

    #[cfg(feature = "as-library")]
    #[test]
    fn pre_command_success_runs_command() {
        fn command_handler<M>(_manager: M, _ctx: &Context, _args: Vec<RedisString>) -> RedisResult {
            Ok(RedisValue::SimpleStringStatic("executed"))
        }

        HOOK_FAILS.set(false);
        let result = json_command!(command_handler, sweep_first_key)(&Context::dummy(), Vec::new());

        assert_eq!(result.unwrap(), RedisValue::SimpleStringStatic("executed"));
    }

    #[test]
    fn shared_api_ignores_pre_command_error() {
        let hook_called = std::cell::Cell::new(false);
        let result = run_on_manager!(
            pre_command: || {
                hook_called.set(true);
                Err::<(), _>(RedisError::Str("ERR commands disabled"))
            },
            get_manage: {
                _ => None::<crate::ivalue_manager::RedisIValueJsonKeyManager>
            },
            run: |_manager| 7_usize,
        );

        assert!(hook_called.get());
        assert_eq!(result, 7);
    }
}
