use super::{index, set_next};
use crate::path_expiration::{next_deadline, Entries};
use redis_module::{raw, Context, RedisString, Status};
use std::ffi::{c_char, c_int, c_void, CStr};

pub(crate) unsafe extern "C" fn unlink(ctx: *mut raw::RedisModuleKeyOptCtx, _: *mut u64) {
    // SAFETY: logical unlink supplies the old key name and DB while the key is still live.
    let (db, key) = unsafe {
        (
            raw::RedisModule_GetDbIdFromOptCtx.unwrap()(ctx),
            raw::RedisModule_GetKeyNameFromOptCtx.unwrap()(ctx),
        )
    };
    index().set(db, RedisString::string_as_slice(key), None);
}

unsafe fn index_destination(ctx: *mut raw::RedisModuleKeyOptCtx, entries: &Entries) {
    let Some(first) = entries.first() else { return };
    // SAFETY: Redis supplies the destination DB; MOVE keeps the source name and omits the destination name.
    let (db, key) = unsafe {
        let to = raw::RedisModule_GetToKeyNameFromOptCtx.unwrap()(ctx);
        (
            raw::RedisModule_GetToDbIdFromOptCtx.unwrap()(ctx),
            if to.is_null() {
                raw::RedisModule_GetKeyNameFromOptCtx.unwrap()(ctx)
            } else {
                to
            },
        )
    };
    index().set(
        db,
        RedisString::string_as_slice(key),
        Some(first.deadline_ms),
    );
}

pub(crate) unsafe extern "C" fn transfer(
    ctx: *mut raw::RedisModuleKeyOptCtx,
    slot: *mut u64,
) -> c_int {
    // SAFETY: RENAME/MOVE hand this live slot to the destination and reset the source slot before unlink.
    unsafe {
        unlink(ctx, slot);
        index_destination(ctx, &*(*slot as *const Entries));
    }
    1
}

pub(crate) unsafe extern "C" fn copy(ctx: *mut raw::RedisModuleKeyOptCtx, slot: *mut u64) -> c_int {
    // SAFETY: the callback receives a temporary copy of the source slot; the destination needs its own box.
    unsafe {
        let entries = Box::new((*(*slot as *const Entries)).clone());
        index_destination(ctx, &entries);
        *slot = Box::into_raw(entries) as u64;
    }
    1
}

unsafe extern "C" fn installed(
    ctx: *mut raw::RedisModuleCtx,
    kind: c_int,
    event: *const c_char,
    key: *mut raw::RedisModuleString,
) -> c_int {
    // SAFETY: Redis supplies a terminated event name for the duration of the notification.
    if kind == raw::REDISMODULE_NOTIFY_LOADED || unsafe { CStr::from_ptr(event) } == c"restore" {
        // SAFETY: a loaded notification can supply a stack-backed key. HoldString copies it if needed.
        let held = unsafe { raw::RedisModule_HoldString.unwrap()(ctx, key) };
        let key = RedisString::from_redis_module_string(ctx, held);
        let ctx = Context::new(ctx);
        if let Some(next) = next_deadline(&ctx, &key) {
            set_next(&ctx, &key, Some(next));
        }
    }
    raw::REDISMODULE_OK as c_int
}

unsafe extern "C" fn db_event(
    _: *mut raw::RedisModuleCtx,
    event: raw::RedisModuleEvent,
    subevent: u64,
    data: *mut c_void,
) {
    match event.id {
        raw::REDISMODULE_EVENT_FLUSHDB if subevent == raw::REDISMODULE_SUBEVENT_FLUSHDB_END => {
            // SAFETY: the v1 flush event carries the DB number, or -1 for all DBs.
            index().flush(unsafe { (*data.cast::<raw::RedisModuleFlushInfoV1>()).dbnum });
        }
        raw::REDISMODULE_EVENT_SWAPDB => {
            // SAFETY: Redis provides the two swapped DB numbers in this v1 payload.
            let swap = unsafe { &*data.cast::<raw::RedisModuleSwapDbInfoV1>() };
            index().swap(swap.dbnum_first, swap.dbnum_second);
        }
        _ => (),
    }
}

pub(crate) fn subscribe(ctx: &Context, cron: raw::RedisModuleEventCallback) -> Status {
    for (id, handler) in [
        (raw::REDISMODULE_EVENT_CRON_LOOP, cron),
        (raw::REDISMODULE_EVENT_FLUSHDB, Some(db_event)),
        (raw::REDISMODULE_EVENT_SWAPDB, Some(db_event)),
    ] {
        let event = raw::RedisModuleEvent { id, dataver: 1 };
        if raw::subscribe_to_server_event(ctx.get_raw(), event, handler) != Status::Ok {
            return Status::Err;
        }
    }
    // SAFETY: the loaded module owns the callback for the lifetime of its subscription.
    unsafe {
        raw::RedisModule_SubscribeToKeyspaceEvents.unwrap()(
            ctx.get_raw(),
            raw::REDISMODULE_NOTIFY_LOADED | raw::REDISMODULE_NOTIFY_GENERIC,
            Some(installed),
        )
        .into()
    }
}
