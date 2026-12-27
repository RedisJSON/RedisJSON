use crate::manager::{Manager, ReadHolder, WriteHolder};
use json_path::select_value::SelectValue;
use redis_module::{
    key::RedisKey, raw, Context, ContextFlags, NotifyEvent, RedisError, RedisResult, RedisString,
    Status,
};
use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicI32, Ordering};

pub mod active;

// Match redis HPEXPIREAT's 46-bit limit for absolute Unix timestamps in milliseconds.
// See redis' SUBEXPIRE_MAX_ABS_TIME_MSEC definition.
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

fn condition_matches(cond: Option<Condition>, old: Option<u64>, timestamp: u64) -> bool {
    match cond {
        None => true,
        Some(Condition::Nx) => old.is_none(),
        Some(Condition::Xx) => old.is_some(),
        Some(Condition::Gt) => old.is_some_and(|old| timestamp > old),
        Some(Condition::Lt) => old.is_none_or(|old| timestamp < old),
    }
}

fn set(entries: &mut Entries, deadline_ms: u64, path: MemberPath, cond: Option<Condition>) -> bool {
    let index = entries.iter().position(|entry| entry.path == path);
    if !condition_matches(cond, index.map(|i| entries[i].deadline_ms), deadline_ms) {
        return false;
    }
    let mut i = if let Some(i) = index {
        entries[i].deadline_ms = deadline_ms;
        i
    } else {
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
) -> RedisResult<usize> {
    let mut processed = 0;
    let result = entries
        .iter()
        .take_while(|entry| entry.deadline_ms < now)
        .try_for_each(|entry| {
            delete(&entry.path)?;
            processed += 1;
            Ok(())
        });
    entries.drain(..processed);
    result.map(|()| processed)
}

fn with_entries<T>(
    ctx: &Context,
    key: &RedisString,
    id: c_int,
    visit: impl FnOnce(Option<(&mut Entries, RedisKey)>) -> T,
) -> T {
    if id < 0 {
        return visit(None);
    }
    let mode = raw::KeyMode::READ
        | raw::KeyMode::from_bits_retain(raw::REDISMODULE_OPEN_KEY_NOEFFECTS as c_int);
    let handle = raw::open_key(ctx.get_raw(), key.inner, mode);
    // SAFETY: the guard owns the read handle, including the null handle for an absent key.
    let read_key = unsafe { RedisKey::from_raw_parts(ctx.get_raw(), handle) };
    let mut slot = 0;
    // SAFETY: GetKeyMeta accepts null handles and leaves slot zero when the class is absent.
    unsafe { raw::RedisModule_GetKeyMeta.unwrap()(id, handle, &mut slot) };
    // SAFETY: this class owns the boxed Entries; the command runs under the Redis lock.
    let entries = unsafe { (slot as *mut Entries).as_mut() };
    visit(entries.map(|entries| (entries, read_key)))
}

fn now_ms() -> u64 {
    // SAFETY: the Redis clock API is initialized before the metadata class is registered.
    unsafe { raw::RedisModule_CachedMicroseconds.unwrap()() as u64 / 1000 }
}

pub(crate) fn time_base_ms(relative: bool) -> RedisResult<u64> {
    if !relative {
        return Ok(0);
    }
    class_id()?;
    Ok(now_ms())
}

fn next_deadline(ctx: &Context, key: &RedisString) -> Option<u64> {
    with_entries(ctx, key, CLASS.load(Ordering::Relaxed), |metadata| {
        metadata.and_then(|(entries, _)| entries.first().map(|e| e.deadline_ms))
    })
}

fn refresh_index(ctx: &Context, key: &RedisString) {
    active::set_next(ctx, key, next_deadline(ctx, key));
}

fn with_due_entries<T>(
    ctx: &Context,
    key: &RedisString,
    id: c_int,
    visit: impl FnOnce(&mut Entries, u64, RedisKey) -> RedisResult<T>,
) -> RedisResult<Option<T>> {
    with_entries(ctx, key, id, |metadata| {
        let Some((entries, read_key)) = metadata else {
            return Ok(None);
        };
        let now = now_ms();
        if entries.first().is_none_or(|entry| entry.deadline_ms >= now) {
            return Ok(None);
        }
        visit(entries, now, read_key).map(Some)
    })
}

pub(crate) fn forget_deadline(ctx: &Context, key: &RedisString, path: &[String]) -> bool {
    with_entries(ctx, key, CLASS.load(Ordering::Relaxed), |metadata| {
        let Some((entries, _read_key)) = metadata else {
            return false;
        };
        let Some(i) = entries.iter().position(|entry| entry.path == path) else {
            return false;
        };
        entries.remove(i);
        if i == 0 {
            active::set_next(ctx, key, entries.first().map(|entry| entry.deadline_ms));
        }
        true
    })
}

pub(crate) fn delete_paths<M: Manager>(
    ctx: &Context,
    key: &RedisString,
    holder: &mut M::WriteHolder,
    paths: Vec<MemberPath>,
) -> RedisResult<i64> {
    if paths.is_empty() {
        return Ok(0);
    }
    with_entries(ctx, key, CLASS.load(Ordering::Relaxed), |mut metadata| {
        let mut deleted = 0;
        for path in paths {
            if let Some((entries, _)) = metadata.as_mut().filter(|(entries, _)| !entries.is_empty())
            {
                if holder
                    .get_value()?
                    .is_some_and(|doc| crate::manager::member_exists(doc, &path))
                {
                    if holder.delete_path(path.clone())? {
                        let old = entries[0].deadline_ms;
                        entries.retain(|entry| !entry.path.starts_with(&path));
                        let next = entries.first().map(|e| e.deadline_ms);
                        if next != Some(old) {
                            active::set_next(ctx, key, next);
                        }
                        deleted += 1;
                    }
                    continue;
                }
            }
            deleted += i64::from(holder.delete_path(path)?);
        }
        Ok(deleted)
    })
}

fn literal_path(members: &[String]) -> String {
    let mut path = String::from("$");
    for name in members {
        path.push_str("['");
        for ch in name.chars() {
            if matches!(ch, '\\' | '\'') {
                path.push('\\');
            }
            path.push(ch);
        }
        path.push_str("']");
    }
    path
}

fn propagate_deletion(ctx: &Context, key: &RedisString, path: &[String]) -> RedisResult<()> {
    let selector = RedisString::create_from_slice(ctx.get_raw(), literal_path(path).as_bytes());
    if raw::replicate(ctx.get_raw(), "JSON.DEL", &[key, &selector]) != Status::Ok {
        return Err(RedisError::Str(
            "ERR could not propagate JSON path deletion",
        ));
    }
    Ok(())
}

pub(crate) fn notify(
    ctx: &Context,
    key: &RedisString,
    class: NotifyEvent,
    event: &CStr,
    paths: &[RedisString],
) -> RedisResult<()> {
    let class = class.bits();
    let mut subkeys: Vec<_> = paths.iter().map(|path| path.inner).collect();
    // SAFETY: Redis fills the API table once at module load; the key, event and subkeys outlive the call.
    let status = unsafe {
        match raw::RedisModule_NotifyKeyspaceEventWithSubkeys {
            Some(with_subkeys) if !subkeys.is_empty() => with_subkeys(
                ctx.get_raw(),
                class,
                event.as_ptr(),
                key.inner,
                subkeys.as_mut_ptr(),
                subkeys.len() as c_int,
            ),
            _ => raw::RedisModule_NotifyKeyspaceEvent.unwrap()(
                ctx.get_raw(),
                class,
                event.as_ptr(),
                key.inner,
            ),
        }
    };
    if status != raw::REDISMODULE_OK as c_int {
        return Err(RedisError::Str("failed notify key space event"));
    }
    Ok(())
}

const REPLAY: ContextFlags = ContextFlags::REPLICATED.union(ContextFlags::LOADING);

pub fn sweep<M: Manager>(manager: &M, ctx: &Context, key: &RedisString) -> RedisResult<usize> {
    let id = CLASS.load(Ordering::Relaxed);
    if id < 0
        || ctx.get_flags().intersects(ContextFlags::SLAVE | REPLAY)
        || ctx.avoid_replication_traffic()
    {
        return Ok(0);
    }
    let mut empty_key = None;
    let mut expired = false;
    let result = with_due_entries(ctx, key, id, |entries, now, _read_key| {
        let mut holder = manager.open_key_write(ctx, key.safe_clone(ctx))?;
        let mut deleted = HashSet::new();
        let result = sweep_due(entries, now, |path| {
            if holder.delete_member_path(path)? {
                deleted.insert(path.to_vec());
            }
            propagate_deletion(ctx, key, path)
        });
        expired = !deleted.is_empty();
        if expired {
            if holder
                .get_value()?
                .is_some_and(|v| v.is_empty() == Some(true))
            {
                empty_key = Some(holder);
            } else {
                entries.retain(|entry| {
                    !(1..entry.path.len()).any(|n| deleted.contains(&entry.path[..n]))
                });
            }
        }
        result
    });
    if !matches!(result, Ok(None)) {
        let removed_key = empty_key.is_some();
        let delete_result = empty_key.map_or(Ok(()), |mut holder| holder.delete());
        refresh_index(ctx, key);
        let notified = if expired {
            notify(ctx, key, NotifyEvent::MODULE, c"json.expired", &[])
        } else {
            Ok(())
        };
        delete_result?;
        notified?;
        if removed_key {
            notify(ctx, key, NotifyEvent::GENERIC, c"del", &[])?;
        }
    }
    Ok(result?.unwrap_or(0))
}

/// Clones the value, omitting the specified object-member paths without modifying the original.
pub(crate) fn clone_without_members<M: Manager>(
    manager: &M,
    doc: &M::V,
    paths: &[&[String]],
) -> RedisResult<M::O> {
    let Some(items) = doc.items() else {
        return Ok(manager.clone_value(doc));
    };
    let mut branches: HashMap<&str, Vec<&[String]>> = HashMap::new();
    for path in paths {
        if let Some((name, rest)) = path.split_first() {
            branches.entry(name).or_default().push(rest);
        }
    }
    let mut fields = Vec::with_capacity(doc.len().unwrap_or_default());
    for (name, value) in items {
        let child = match branches.get(name) {
            Some(tails) if tails.iter().any(|tail| tail.is_empty()) => continue,
            Some(tails) => clone_without_members(manager, value.as_ref(), tails)?,
            None => manager.clone_value(value.as_ref()),
        };
        fields.push((name.to_owned(), child));
    }
    manager.create_object(fields)
}

enum VisibleRead<M: Manager> {
    Stored(M::ReadHolder),
    Filtered(M::O),
}

impl<M: Manager> ReadHolder<M::V> for VisibleRead<M> {
    fn get_value(&self) -> RedisResult<Option<&M::V>> {
        match self {
            Self::Stored(holder) => holder.get_value(),
            Self::Filtered(doc) => Ok(Some(doc.borrow())),
        }
    }
}

/// Opens a key for reading. On replicas outside replay or loading, hides expired
/// members without modifying the stored document.
pub(crate) fn open_key_read_view<M: Manager>(
    manager: &M,
    ctx: &Context,
    key: &RedisString,
) -> RedisResult<impl ReadHolder<M::V>> {
    let stored = manager.open_key_read(ctx, key)?;
    let id = CLASS.load(Ordering::Relaxed);
    if id < 0 {
        return Ok(VisibleRead::Stored(stored));
    }
    let flags = ctx.get_flags();
    if !flags.intersects(REPLAY)
        && (flags.contains(ContextFlags::SLAVE) || ctx.avoid_replication_traffic())
    {
        if let Some(doc) = stored.get_value()? {
            if let Some(filtered) = with_due_entries(ctx, key, id, |entries, now, _| {
                let paths = entries
                    .iter()
                    .take_while(|e| e.deadline_ms < now)
                    .map(|e| e.path.as_slice())
                    .collect::<Vec<_>>();
                manager.clone_without_members(doc, &paths)
            })? {
                return Ok(VisibleRead::<M>::Filtered(filtered));
            }
        }
    }
    Ok(VisibleRead::Stored(stored))
}

fn expire_now<M: Manager>(
    manager: &M,
    ctx: &Context,
    key: &RedisString,
    paths: Vec<Option<MemberPath>>,
    timestamp: u64,
    cond: Option<Condition>,
) -> RedisResult<Vec<i64>> {
    let mut holder = manager.open_key_write(ctx, key.safe_clone(ctx))?;
    let mut deleted = false;
    let result = with_entries(ctx, key, CLASS.load(Ordering::Relaxed), |mut metadata| {
        let mut replies = Vec::with_capacity(paths.len());
        for path in paths {
            let Some(path) = path else {
                replies.push(-2);
                continue;
            };
            if cond.is_some() {
                let old = metadata.as_ref().and_then(|(entries, _)| {
                    entries
                        .iter()
                        .find(|e| e.path == path)
                        .map(|e| e.deadline_ms)
                });
                if !condition_matches(cond, old, timestamp) {
                    let exists = holder
                        .get_value()?
                        .is_some_and(|doc| crate::manager::member_exists(doc, &path));
                    replies.push(if exists { 0 } else { -2 });
                    continue;
                }
            }
            if holder.delete_member_path(&path)? {
                deleted = true;
                if let Some((entries, _)) = metadata.as_mut() {
                    entries.retain(|e| !e.path.starts_with(&path));
                }
                propagate_deletion(ctx, key, &path)?;
                replies.push(2);
            } else {
                replies.push(-2);
            }
        }
        Ok(replies)
    });
    if deleted {
        let removed_key = holder
            .get_value()?
            .is_some_and(|v| v.is_empty() == Some(true));
        if removed_key {
            holder.delete()?;
        }
        refresh_index(ctx, key);
        notify(ctx, key, NotifyEvent::MODULE, c"json.del", &[])?;
        if removed_key {
            notify(ctx, key, NotifyEvent::GENERIC, c"del", &[])?;
        }
    }
    result
}

pub(crate) fn apply<M: Manager>(
    manager: &M,
    ctx: &Context,
    key: &RedisString,
    paths: Vec<Option<MemberPath>>,
    timestamp: u64,
    cond: Option<Condition>,
) -> RedisResult<Vec<i64>> {
    let id = class_id()?;
    if paths.iter().all(Option::is_none) {
        return Ok(vec![-2; paths.len()]);
    }
    if timestamp <= now_ms() && !ctx.get_flags().intersects(ContextFlags::SLAVE | REPLAY) {
        return expire_now(manager, ctx, key, paths, timestamp, cond);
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
    let old = entries.first().map(|e| e.deadline_ms);
    let replies = paths
        .into_iter()
        .map(|path| path.map_or(-2, |p| i64::from(set(entries, timestamp, p, cond))))
        .collect();
    let next = entries.first().map(|e| e.deadline_ms);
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
    if old != next {
        active::set_next(ctx, key, next);
    }
    Ok(replies)
}

fn class_id() -> RedisResult<c_int> {
    let id = CLASS.load(Ordering::Relaxed);
    (id >= 0).then_some(id).ok_or(RedisError::Str(
        "ERR path expiration requires Redis key metadata support",
    ))
}

pub(crate) fn deadlines(
    ctx: &Context,
    key: &RedisString,
    paths: Vec<Option<MemberPath>>,
    persist: bool,
) -> RedisResult<Vec<i64>> {
    let id = class_id()?;
    let now = now_ms();
    let replaying_persist = persist && ctx.get_flags().intersects(REPLAY);
    Ok(with_entries(ctx, key, id, |metadata| {
        let Some((entries, _read_key)) = metadata else {
            return paths
                .iter()
                .map(|p| if p.is_some() { -1 } else { -2 })
                .collect();
        };
        let old = entries.first().map(|e| e.deadline_ms);
        let mut write_key = None;
        let replies = paths
            .into_iter()
            .map(|path| {
                let Some(path) = path else { return -2 };
                if !replaying_persist
                    && entries
                        .iter()
                        .take_while(|e| e.deadline_ms < now)
                        .any(|e| path.starts_with(&e.path))
                {
                    return -2;
                }
                let Some(i) = entries.iter().position(|e| e.path == path) else {
                    return -1;
                };
                if !persist {
                    return entries[i].deadline_ms as i64;
                }
                write_key.get_or_insert_with(|| ctx.open_key_writable(key));
                entries.remove(i);
                1
            })
            .collect();
        let next = entries.first().map(|e| e.deadline_ms);
        if next != old {
            active::set_next(ctx, key, next);
        }
        replies
    }))
}

pub(crate) fn propagate_partial_persist(
    ctx: &Context,
    args: &[RedisString],
    replies: &[i64],
) -> RedisResult<()> {
    let count = ctx.create_string(replies.iter().filter(|&&r| r == 1).count().to_string());
    let mut argv = vec![&args[0], &args[1], &count];
    argv.extend(
        args[3..]
            .iter()
            .zip(replies)
            .filter_map(|(arg, &r)| (r == 1).then_some(arg)),
    );
    // SAFETY: the v argument references live Redis strings for the duration of this call.
    if raw::replicate(ctx.get_raw(), "JSON.PERSIST", argv.as_slice()) != Status::Ok {
        return Err(RedisError::Str("ERR could not propagate JSON.PERSIST"));
    }
    Ok(())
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

pub fn init(ctx: &Context, cron: raw::RedisModuleEventCallback) -> Status {
    // SAFETY: during module initialization Redis has populated the optional API table; it copies the config.
    unsafe {
        let Some(create) = raw::RedisModule_CreateKeyMetaClass else {
            return Status::Ok;
        };
        let mut config = raw::RedisModuleKeyMetaClassConfig {
            version: raw::REDISMODULE_KEY_META_VERSION.into(),
            flags: 1 << raw::REDISMODULE_META_ALLOW_IGNORE,
            reset_value: 0,
            copy: Some(active::lifecycle::copy),
            rename: Some(active::lifecycle::transfer),
            move_: Some(active::lifecycle::transfer),
            unlink: Some(active::lifecycle::unlink),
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
    active::lifecycle::subscribe(ctx, cron)
}

#[cfg(test)]
mod tests;
