use redis_module::{raw, Context, ContextFlags, RedisResult, RedisString};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard};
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

    fn flush(&mut self, db: i32) {
        if db == -1 {
            self.dbs.clear();
        } else {
            self.dbs.remove(&db);
        }
    }

    fn swap(&mut self, a: i32, b: i32) {
        if a != b {
            let first = self.dbs.remove(&a);
            if let Some(keys) = self.dbs.remove(&b) {
                self.dbs.insert(a, keys);
            }
            if let Some(keys) = first {
                self.dbs.insert(b, keys);
            }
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

pub(super) mod lifecycle;

fn index() -> MutexGuard<'static, Index> {
    static INDEX: Mutex<Index> = Mutex::new(Index {
        dbs: BTreeMap::new(),
        next_db: 0,
    });
    INDEX.lock().unwrap()
}

pub(super) fn set_next(ctx: &Context, key: &RedisString, next: Option<u64>) {
    // SAFETY: the live Redis context has a selected DB.
    let db = unsafe { raw::RedisModule_GetSelectedDb.unwrap()(ctx.get_raw()) };
    index().set(db, key.as_slice(), next);
}

pub fn cycle(ctx: &Context, hz: i32, sweep: impl Fn(&RedisString) -> RedisResult<usize>) {
    let percent = TIME_PERCENT
        .load(Ordering::Relaxed)
        .clamp(0, MAX_TIME_PERCENT);
    if percent == 0 || hz <= 0 || index().dbs.is_empty() {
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
        let Some((db, key)) = index().visit_db(now) else {
            break;
        };
        let Some(key) = key else {
            idle_dbs += 1;
            if idle_dbs >= index().dbs.len() {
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
        let accessible = if flags.contains(ContextFlags::CLUSTER) {
            // SAFETY: both slot APIs are available on cluster servers supporting key metadata.
            unsafe {
                let slot = raw::RedisModule_ClusterKeySlot.unwrap()(key.inner);
                raw::RedisModule_ClusterCanAccessKeysInSlot.unwrap()(slot as i32) != 0
            }
        } else {
            true
        };
        let work = if accessible {
            match sweep(&key) {
                Ok(0) => {
                    super::refresh_index(ctx, &key);
                    1
                }
                Ok(paths) => paths,
                Err(_) => break,
            }
        } else {
            index().set(db, key.as_slice(), Some(now + 1));
            1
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
    fn swapping_and_flushing_updates_only_the_named_dbs() {
        let mut index = Index::default();
        index.set(0, b"a", Some(10));
        index.set(1, b"b", Some(20));
        index.swap(0, 1);
        assert_eq!(index.dbs[&0][0].1, b"b");
        index.swap(1, 2);
        index.swap(2, 2);
        assert!(!index.dbs.contains_key(&1));
        index.flush(0);
        assert_eq!(index.dbs.len(), 1);
        assert_eq!(index.dbs[&2][0].1, b"a");
        index.flush(-1);
        assert!(index.dbs.is_empty());
    }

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
