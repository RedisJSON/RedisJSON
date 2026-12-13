use redis_module::{raw, Context, ContextFlags, RedisGILGuard, RedisResult, RedisString};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const DEFAULT_TIME_PERCENT: i64 = 5;
pub const MAX_TIME_PERCENT: i64 = 25;
pub static TIME_PERCENT: AtomicI64 = AtomicI64::new(DEFAULT_TIME_PERCENT);
const PATHS_PER_SECOND: usize = 1000;

#[derive(Default)]
struct Index {
    dbs: BTreeMap<i32, Vec<(u64, Vec<u8>)>>,
    next_db: i32,
}

impl Index {
    fn set(&mut self, db: i32, key: &[u8], next: Option<u64>) {
        if let Some(keys) = self.dbs.get_mut(&db) {
            if let Some(i) = keys.iter().position(|(_, k)| k == key) {
                if Some(keys[i].0) == next {
                    return;
                }
                keys.remove(i);
            }
            if keys.is_empty() && next.is_none() {
                self.dbs.remove(&db);
            }
        }
        if let Some(deadline) = next {
            let keys = self.dbs.entry(db).or_default();
            let i = keys.partition_point(|(ts, _)| *ts <= deadline);
            keys.insert(i, (deadline, key.to_vec()));
        }
    }

    fn visit_db(&mut self, now: u64) -> Option<(i32, Option<Vec<u8>>)> {
        let (&db, keys) = self
            .dbs
            .range(self.next_db..)
            .next()
            .or_else(|| self.dbs.first_key_value())?;
        self.next_db = db + 1;
        let key = keys
            .first()
            .filter(|(deadline, _)| *deadline <= now)
            .map(|(_, key)| key.clone());
        Some((db, key))
    }
}

static INDEX: LazyLock<RedisGILGuard<Index>> = LazyLock::new(RedisGILGuard::default);

pub(crate) fn set_next(ctx: &Context, key: &RedisString, next: Option<u64>) {
    // SAFETY: the live Redis context has a selected DB.
    let db = unsafe { raw::RedisModule_GetSelectedDb.unwrap()(ctx.get_raw()) };
    INDEX.lock(ctx).set(db, key.as_slice(), next);
}

pub fn cycle(ctx: &Context, hz: i32, sweep: impl Fn(&RedisString) -> RedisResult<usize>) {
    let percent = TIME_PERCENT
        .load(Ordering::Relaxed)
        .clamp(0, MAX_TIME_PERCENT);
    if percent == 0 || hz <= 0 || INDEX.lock(ctx).dbs.is_empty() {
        return;
    }
    let flags = ctx.get_flags();
    if !flags.contains(ContextFlags::MASTER)
        || flags.intersects(ContextFlags::LOADING | ContextFlags::ASYNC_LOADING)
        || ctx.avoid_replication_traffic()
    {
        return;
    }
    let start = Instant::now();
    let time_budget = Duration::from_micros(10_000 * percent as u64 / hz as u64);
    let mut remaining = (PATHS_PER_SECOND / hz as usize).max(1);
    let now = super::now_ms();
    let mut idle_dbs = 0;
    for iteration in 0usize.. {
        if iteration % 16 == 0 && start.elapsed() >= time_budget {
            break;
        }
        let Some((db, key)) = INDEX.lock(ctx).visit_db(now) else {
            break;
        };
        let Some(key) = key else {
            idle_dbs += 1;
            if idle_dbs >= INDEX.lock(ctx).dbs.len() {
                break;
            }
            continue;
        };
        idle_dbs = 0;
        // SAFETY: db came from GetSelectedDb; this event owns its temporary client.
        if unsafe { raw::RedisModule_SelectDb.unwrap()(ctx.get_raw(), db) }
            != raw::REDISMODULE_OK as i32
        {
            break;
        }
        let key = RedisString::create_from_slice(ctx.get_raw(), &key);
        if flags.contains(ContextFlags::CLUSTER) {
            // SAFETY: both slot APIs are available on cluster servers supporting key metadata.
            let accessible = unsafe {
                let slot = raw::RedisModule_ClusterKeySlot.unwrap()(key.inner);
                raw::RedisModule_ClusterCanAccessKeysInSlot.unwrap()(slot as i32) != 0
            };
            if !accessible {
                super::refresh_index(ctx, &key);
                break;
            }
        }
        let work = match sweep(&key) {
            Ok(0) => {
                super::refresh_index(ctx, &key);
                1
            }
            Ok(paths) => paths,
            Err(_) => break,
        };
        remaining = remaining.saturating_sub(work);
        if remaining == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reschedules_and_visits_only_indexed_dbs_in_rotation() {
        let mut index = Index::default();
        index.set(4, b"a", Some(10));
        index.set(4, b"b", Some(20));
        index.set(9, b"a", Some(15));
        index.set(4, b"a", Some(30));
        assert_eq!(index.visit_db(20), Some((4, Some(b"b".to_vec()))));
        assert_eq!(index.visit_db(10), Some((9, None)));
        index.set(4, b"a", Some(5));
        assert_eq!(index.visit_db(10), Some((4, Some(b"a".to_vec()))));
        index.set(4, b"a", None);
        index.set(4, b"b", None);
        assert_eq!(index.visit_db(15), Some((9, Some(b"a".to_vec()))));
        index.set(9, b"a", None);
        assert_eq!(index.visit_db(30), None);
    }
}
