use crate::manager::{Manager, WriteHolder};
use json_path::select_value::SelectValue;
use redis_module::{key::RedisKey, raw, Context, RedisError, RedisResult, RedisString, Status};
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicI32, Ordering};

pub(crate) const MAX_TIMESTAMP: u64 = (1 << 46) - 1;
const VERSION: c_int = 1;
static CLASS: AtomicI32 = AtomicI32::new(-1);
type MemberPath = Vec<String>;
type Entries = Vec<Entry>;

#[derive(Clone)]
struct Entry {
    deadline_ms: u64,
    path: MemberPath,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Condition {
    Nx,
    Xx,
    Gt,
    Lt,
}

impl Condition {
    pub(crate) fn parse(token: &str) -> Option<Self> {
        [
            ("NX", Self::Nx),
            ("XX", Self::Xx),
            ("GT", Self::Gt),
            ("LT", Self::Lt),
        ]
        .into_iter()
        .find(|(s, _)| token.eq_ignore_ascii_case(s))
        .map(|(_, c)| c)
    }
}

fn set(entries: &mut Entries, deadline_ms: u64, path: MemberPath, cond: Option<Condition>) -> bool {
    let mut i = if let Some(i) = entries.iter().position(|entry| entry.path == path) {
        let old = entries[i].deadline_ms;
        if cond == Some(Condition::Nx)
            || (cond == Some(Condition::Gt) && deadline_ms <= old)
            || (cond == Some(Condition::Lt) && deadline_ms >= old)
        {
            return false;
        }
        entries[i].deadline_ms = deadline_ms;
        i
    } else {
        if matches!(cond, Some(Condition::Xx | Condition::Gt)) {
            return false;
        }
        entries.push(Entry { deadline_ms, path });
        entries.len() - 1
    };
    while i > 0 && entries[i - 1].deadline_ms > deadline_ms {
        entries.swap(i, i - 1);
        i -= 1;
    }
    while i + 1 < entries.len() && entries[i + 1].deadline_ms < deadline_ms {
        entries.swap(i, i + 1);
        i += 1;
    }
    true
}

fn sweep_due(
    entries: &mut Entries,
    now: u64,
    mut delete: impl FnMut(&[String]) -> RedisResult<()>,
) -> RedisResult<()> {
    let mut processed = 0;
    let result = entries
        .iter()
        .take_while(|entry| entry.deadline_ms <= now)
        .try_for_each(|entry| {
            delete(&entry.path)?;
            processed += 1;
            Ok(())
        });
    entries.drain(..processed);
    result
}

fn member_exists<V: SelectValue>(value: &V, path: &[String]) -> bool {
    path.split_first().is_none_or(|(name, rest)| {
        value
            .get_key(name)
            .is_some_and(|child| member_exists(child.as_ref(), rest))
    })
}

pub fn sweep<M: Manager>(manager: &M, ctx: &Context, key: &RedisString) -> RedisResult<()> {
    let id = CLASS.load(Ordering::Relaxed);
    if id < 0 {
        return Ok(());
    }
    let mode = raw::KeyMode::READ
        | raw::KeyMode::from_bits_retain(raw::REDISMODULE_OPEN_KEY_NOEFFECTS as c_int);
    let handle = raw::open_key(ctx.get_raw(), key.inner, mode);
    // SAFETY: the guard owns the read handle, including the null handle for an absent key.
    let _guard = unsafe { RedisKey::from_raw_parts(ctx.get_raw(), handle) };
    let mut slot = 0;
    // SAFETY: GetKeyMeta accepts null handles and leaves slot zero when the class is absent.
    unsafe { raw::RedisModule_GetKeyMeta.unwrap()(id, handle, &mut slot) };
    // SAFETY: this class owns the boxed Entries; the command runs under the Redis lock.
    let Some(entries) = (unsafe { (slot as *mut Entries).as_mut() }) else {
        return Ok(());
    };
    // SAFETY: the Redis clock API is initialized before the metadata class is registered.
    let now = unsafe { raw::RedisModule_CachedMicroseconds.unwrap()() } as u64 / 1000;
    if entries.first().is_none_or(|entry| entry.deadline_ms > now) {
        return Ok(());
    }
    let mut holder = manager.open_key_write(ctx, key.safe_clone(ctx))?;
    sweep_due(entries, now, |path| {
        if holder.get_value()?.is_some_and(|v| member_exists(v, path)) {
            holder.delete_path(path.to_vec())?;
        }
        Ok(())
    })
}

pub(crate) fn apply(
    ctx: &Context,
    key: &RedisString,
    paths: Vec<Option<MemberPath>>,
    timestamp: u64,
    cond: Option<Condition>,
) -> RedisResult<Vec<i64>> {
    let id = CLASS.load(Ordering::Relaxed);
    if id < 0 {
        return Err(RedisError::Str(
            "ERR path expiration requires Redis key metadata support",
        ));
    }
    if paths.iter().all(Option::is_none) {
        return Ok(vec![-2; paths.len()]);
    }
    let handle = raw::open_key(
        ctx.get_raw(),
        key.inner,
        raw::KeyMode::READ | raw::KeyMode::WRITE,
    );
    // SAFETY: this guard owns the freshly opened handle and closes it before ctx goes out of scope.
    let _guard = unsafe { RedisKey::from_raw_parts(ctx.get_raw(), handle) };
    let mut slot = 0;
    // SAFETY: the key exists and is open for writing. An absent class slot leaves slot zero.
    unsafe { raw::RedisModule_GetKeyMeta.unwrap()(id, handle, &mut slot) };
    let mut fresh = Entries::new();
    // SAFETY: this class stores only boxed Entries; the command holds the Redis lock and sole mutable access.
    let entries = unsafe { (slot as *mut Entries).as_mut() }.unwrap_or(&mut fresh);
    let replies = paths
        .into_iter()
        .map(|path| path.map_or(-2, |p| i64::from(set(entries, timestamp, p, cond))))
        .collect();
    if !fresh.is_empty() {
        let ptr = Box::into_raw(Box::new(fresh));
        // SAFETY: Redis takes ownership on success; there are no outstanding borrows of the key.
        if unsafe { raw::RedisModule_SetKeyMeta.unwrap()(id, handle, ptr as u64) }
            != raw::REDISMODULE_OK as c_int
        {
            // SAFETY: on failure the box was not attached to the key.
            drop(unsafe { Box::from_raw(ptr) });
            return Err(RedisError::Str(
                "ERR could not attach path expiration metadata",
            ));
        }
    }
    Ok(replies)
}

fn valid_entries(entries: &[Entry]) -> bool {
    let mut seen = HashSet::new();
    entries.is_sorted_by_key(|entry| entry.deadline_ms)
        && entries.iter().all(|entry| {
            entry.deadline_ms <= MAX_TIMESTAMP && !entry.path.is_empty() && seen.insert(&entry.path)
        })
}

fn load_entries(io: *mut raw::RedisModuleIO) -> Option<Entries> {
    let mut entries = Entries::new();
    for _ in 0..raw::load_unsigned(io).ok()? {
        let deadline_ms = raw::load_unsigned(io).ok()?;
        let mut path = MemberPath::new();
        for _ in 0..raw::load_unsigned(io).ok()? {
            path.push(raw::load_string_buffer(io).ok()?.to_string().ok()?);
        }
        entries.push(Entry { deadline_ms, path });
    }
    valid_entries(&entries).then_some(entries)
}

unsafe extern "C" fn load(io: *mut raw::RedisModuleIO, slot: *mut u64, version: c_int) -> c_int {
    if version != VERSION {
        return -1;
    }
    let Some(entries) = load_entries(io) else {
        return -1;
    };
    if entries.is_empty() {
        return 0;
    }
    // SAFETY: Redis supplies the out-slot and takes ownership on a return value of 1.
    unsafe { *slot = Box::into_raw(Box::new(entries)) as u64 };
    1
}

unsafe extern "C" fn save(io: *mut raw::RedisModuleIO, _: *mut c_void, slot: *mut u64) {
    // SAFETY: Redis calls save only for a live, nonzero slot owned by this class.
    let entries = unsafe { &*(*slot as *const Entries) };
    raw::save_unsigned(io, entries.len() as u64);
    for entry in entries {
        raw::save_unsigned(io, entry.deadline_ms);
        raw::save_unsigned(io, entry.path.len() as u64);
        for segment in &entry.path {
            raw::save_slice(io, segment.as_bytes());
        }
    }
}

unsafe extern "C" fn free(_: *const c_char, slot: u64) {
    // SAFETY: each nonzero slot owns one box, released exactly once by Redis.
    drop(unsafe { Box::from_raw(slot as *mut Entries) });
}

unsafe extern "C" fn copy(_: *mut raw::RedisModuleKeyOptCtx, slot: *mut u64) -> c_int {
    // SAFETY: the callback receives a temporary copy of the source slot; the destination needs its own box.
    unsafe { *slot = Box::into_raw(Box::new((*(*slot as *const Entries)).clone())) as u64 };
    1
}

pub fn init(ctx: &Context) -> Status {
    // SAFETY: during module initialization Redis has populated the optional API table; it copies the config.
    unsafe {
        let Some(create) = raw::RedisModule_CreateKeyMetaClass else {
            return Status::Ok;
        };
        let mut config = raw::RedisModuleKeyMetaClassConfig {
            version: raw::REDISMODULE_KEY_META_VERSION.into(),
            flags: 1 << raw::REDISMODULE_META_ALLOW_IGNORE,
            reset_value: 0,
            copy: Some(copy),
            rename: None,
            move_: None,
            unlink: None,
            free: Some(free),
            rdb_load: Some(load),
            rdb_save: Some(save),
            aof_rewrite: None,
            defrag: None,
            mem_usage: None,
            free_effort: None,
        };
        let id = create(ctx.get_raw(), c"JExp".as_ptr(), VERSION, &mut config);
        if id <= 0 {
            return Status::Err;
        }
        CLASS.store(id, Ordering::Relaxed);
    }
    Status::Ok
}

#[cfg(test)]
mod tests;
