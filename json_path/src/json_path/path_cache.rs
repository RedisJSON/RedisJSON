/*
 * Copyright (c) 2006-Present, Redis Ltd.
 * All rights reserved.
 *
 * Licensed under your choice of (a) the Redis Source Available License 2.0
 * (RSALv2); or (b) the Server Side Public License v1 (SSPLv1); or (c) the
 * GNU Affero General Public License v3 (AGPLv3).
 */

//! The per-thread compiled-path cache: owned forms of repeatedly evaluated dynamic paths,
//! keyed by the exact path bytes.

use super::ir::lower_path;
use super::*;

/// Paths the compiled-path cache of one thread holds.
const PATH_CACHE_ENTRIES: usize = 64;
// `PathCache::seen_rejected` has one bit per slot of the miss ring.
const _: () = assert!(PATH_CACHE_ENTRIES <= u64::BITS as usize);
/// A longer path is compiled every time.
pub(super) const PATH_CACHE_MAX_PATH_BYTES: usize = 256;
/// A path whose key plus owned form takes more heap than this is compiled every time, so
/// the cache of one thread holds at most 64 x 1,024 bytes besides its fixed tables.
const PATH_CACHE_MAX_ENTRY_BYTES: usize = 1024;

struct PathCacheEntry {
    /// `PathCache::tick` at the last hit or at the insert: the smallest is evicted.
    used: u64,
    /// Heap bytes of `path` and `ir`, for [`PathCacheStats::bytes`].
    #[cfg(test)]
    bytes: usize,
    path: Box<str>,
    ir: Arc<PathIr>,
}

/// Counters of the calling thread's compiled-path cache (see [`path_cache_stats`]).
/// Kept only in test builds.
#[cfg(test)]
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

/// Count an event of the compiled-path cache. The counters exist only in test builds.
macro_rules! count {
    ($cache:expr, $counter:ident) => {
        #[cfg(test)]
        {
            $cache.stats.$counter += 1;
        }
    };
}

/// The calling thread's cache of owned dynamic paths, matched by exact path bytes.
/// A miss becomes eligible for admission on its second by-value evaluation while
/// its first evaluation remains in the 64-slot ring. Each compile counts once, however
/// many of its clones are evaluated (see `Query::admit`). Compiling a query to inspect
/// its projection or its shape leaves the ring untouched. Rejected paths stay
/// ineligible while their hash remains in the ring.
///
/// The hash is aHash with fixed seeds. Two paths with one hash are still told apart by
/// their bytes; at worst the second is admitted sooner.
struct PathCache {
    tick: u64,
    /// Paths held now.
    entries: usize,
    #[cfg(test)]
    stats: PathCacheStats,
    /// Hashes of the last paths that missed without being admitted, oldest overwritten.
    seen: [u64; PATH_CACHE_ENTRIES],
    /// `seen_by[i]` is the compile (`Query::admit`) whose evaluation put `seen[i]` in the
    /// ring: an evaluation of one of its clones is the same sighting.
    seen_by: [u32; PATH_CACHE_ENTRIES],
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
            entries: 0,
            #[cfg(test)]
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
            seen_by: [0; PATH_CACHE_ENTRIES],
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

/// Fixed seeds: the hash only has to be stable within the process.
static PATH_CACHE_HASHER: ahash::RandomState = ahash::RandomState::with_seeds(
    0x243F_6A88_85A3_08D3,
    0x1319_8A2E_0370_7344,
    0xA409_3822_299F_31D0,
    0x082E_FA98_EC4E_6C89,
);

fn path_cache_hash(path: &str) -> u64 {
    // Zero denotes an unused slot in the admission ring.
    PATH_CACHE_HASHER.hash_one(path).max(1)
}

/// Run `f` on the calling thread's cache. `None` while the thread is shutting down (its
/// thread-locals are gone): the caller then compiles as if the cache were empty.
fn with_path_cache<R>(f: impl FnOnce(&mut PathCache) -> R) -> Option<R> {
    PATH_CACHE.try_with(|cache| f(&mut cache.borrow_mut())).ok()
}

/// The id of a compile, for `Query::admit`: the tick, never zero.
fn compile_id(tick: u64) -> u32 {
    (tick as u32).max(1)
}

/// A new compile id (see `Query::admit`), for a pest compile that did not look the
/// cache up.
#[allow(dead_code)]
pub(super) fn path_cache_new_compile() -> u32 {
    with_path_cache(|cache| {
        cache.tick += 1;
        compile_id(cache.tick)
    })
    .unwrap_or(0)
}

/// Find an already compiled path. Merely inspecting a query must not admit it. On a miss,
/// the id of this compile (see `Query::admit`); zero while the thread is shutting down.
pub(super) fn path_cache_lookup(path: &str) -> Result<Arc<PathIr>, u32> {
    with_path_cache(|cache| {
        cache.tick += 1;
        if cache.entries > 0 {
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
                count!(cache, hits);
                return Ok(ir);
            }
        }
        count!(cache, misses);
        Err(compile_id(cache.tick))
    })
    .unwrap_or(Err(0))
}

impl PathCache {
    /// Count evaluations, so a compile used only to inspect a path cannot warm the ring.
    /// `compile` is the evaluated query's compile: its clones are one sighting.
    fn should_admit(&mut self, hash: u64, compile: u32) -> bool {
        if let Some(i) = self.seen.iter().position(|h| *h == hash) {
            return self.seen_by[i] != compile && self.seen_rejected & (1u64 << i) == 0;
        }
        let i = self.seen_next;
        self.seen[i] = hash;
        self.seen_by[i] = compile;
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
        count!(cache, rejected);
        cache.reject(hash);
    });
}

/// Add a repeatedly evaluated path, evicting the least recently used
/// one when the cache is full. False when the path was not added: it is too large (and
/// is then not admitted again), or the thread is shutting down.
fn path_cache_insert(path: &str, ir: &Arc<PathIr>) -> bool {
    let bytes = path.len() + ir.heap_bytes();
    let hash = path_cache_hash(path);
    with_path_cache(|cache| {
        if bytes > PATH_CACHE_MAX_ENTRY_BYTES {
            count!(cache, oversize);
            cache.reject(hash);
            return false;
        }
        cache.tick += 1;
        let entry = PathCacheEntry {
            used: cache.tick,
            #[cfg(test)]
            bytes,
            path: path.into(),
            ir: Arc::clone(ir),
        };
        // `Some(evicted entry)` once inserted in a full table; `Err` during thread teardown.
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
                table.hashes[lru] = hash;
                Some(std::mem::replace(&mut table.slots[lru], entry))
            }
        });
        let Ok(evicted) = inserted else {
            return false;
        };
        if let Some(_evicted) = evicted {
            cache.entries -= 1;
            #[cfg(test)]
            {
                cache.stats.evictions += 1;
                cache.stats.bytes -= _evicted.bytes;
            }
        }
        cache.entries += 1;
        #[cfg(test)]
        {
            cache.stats.inserts += 1;
            cache.stats.bytes += bytes;
        }
        true
    })
    .unwrap_or(false)
}

/// Build and insert the owned form of an admitted path (see [`Query::take_admission`]).
/// `None` when the path has none or it is not cached (it is too large, or the thread is
/// shutting down): this evaluation then uses the pest tree, as the later ones do.
pub(super) fn path_cache_admit(path: &str, root: &Pairs<'_, Rule>, compile: u32) -> Option<IrPath> {
    let hash = path_cache_hash(path);
    if !with_path_cache(|cache| cache.should_admit(hash, compile))? {
        return None;
    }
    // Another compile of this path, made before it was cached, may already have admitted
    // it. Reusing that entry is a use, as a hit is: it must not be the next one evicted.
    let held = PATH_CACHE_SLOTS
        .try_with(|table| {
            let table = &mut *table.borrow_mut();
            let i = table
                .hashes
                .iter()
                .zip(&table.slots)
                .position(|(h, entry)| *h == hash && *entry.path == *path)?;
            let entry = &mut table.slots[i];
            entry.used = with_path_cache(|cache| {
                cache.tick += 1;
                cache.tick
            })?;
            Some(Arc::clone(&entry.ir))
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
            if !path_cache_insert(path, &ir) {
                return None;
            }
            ir
        }
    };
    Some(IrPath {
        len: ir.segs.len(),
        ir,
    })
}

/// Counters and current size of the calling thread's compiled-path cache.
#[cfg(test)]
#[must_use]
pub fn path_cache_stats() -> PathCacheStats {
    with_path_cache(|cache| PathCacheStats {
        entries: cache.entries,
        ..cache.stats
    })
    .unwrap_or_default()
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
        assert!(q.admit != 0);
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
        super::ir::CACHED_FILTER_LOWERING_CALLS.with(|count| count.set(0));
        assert!(get(path, &doc).is_empty());
        assert_eq!(
            super::ir::CACHED_FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
            0
        );
        assert!(get(path, &doc).is_empty());
        assert_eq!(
            super::ir::CACHED_FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
            1
        );
        assert!(get(path, &doc).is_empty());
        assert_eq!(
            super::ir::CACHED_FILTER_LOWERING_CALLS.with(std::cell::Cell::get),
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

    /// A path refused for its size is evaluated by the interpreter on the evaluation that
    /// admitted it too, not only on the later ones.
    #[test]
    fn an_oversize_path_never_uses_its_owned_form() {
        let doc = doc();
        let wide = format!("$.items{}", "[*]".repeat(80));
        for _ in 0..4 {
            let mut q = compile(&wide).unwrap();
            q.take_admission();
            assert!(matches!(q.root, QueryRoot::Pest(_)));
            assert!(calc(&q, &doc).is_empty());
        }
        let stats = path_cache_stats();
        assert_eq!((stats.entries, stats.oversize), (0, 1));
    }

    /// A compile made before its path was cached, admitted later, reuses the held entry
    /// and refreshes it, so the cache evicts a path that is not in use instead.
    #[test]
    fn reusing_a_held_entry_keeps_it_from_eviction() {
        let doc = doc();
        let held = "$.items[?(@.qty>5)].name";
        let mut compiles: Vec<_> = (0..3).map(|_| compile(held).unwrap()).collect();
        let mut evaluate_next = || calc_owned(compiles.remove(0), &doc).len();
        // The second compile admits and inserts the path.
        for _ in 0..2 {
            assert_eq!(evaluate_next(), 2);
        }
        let filler = |i: usize| format!("$.items[*].k{i}");
        for i in 0..PATH_CACHE_ENTRIES - 1 {
            for _ in 0..2 {
                assert!(get(&filler(i), &doc).is_empty());
            }
        }
        assert_eq!(path_cache_stats().entries, PATH_CACHE_ENTRIES);
        // The third compile reuses the held entry: it is now the most recently used.
        assert_eq!(evaluate_next(), 2);
        assert_eq!(path_cache_stats().inserts, PATH_CACHE_ENTRIES as u64);
        // One more path evicts the least recently used entry, the first filler.
        for _ in 0..2 {
            assert!(get(&filler(PATH_CACHE_ENTRIES), &doc).is_empty());
        }
        assert_eq!(path_cache_stats().evictions, 1);
        assert!(matches!(compile(held).unwrap().root, QueryRoot::Ir(_)));
        assert!(matches!(
            compile(&filler(0)).unwrap().root,
            QueryRoot::Pest(_)
        ));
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

    /// One compile is one sighting, however many of its clones are evaluated: a command
    /// that validates with one clone and applies with another has not repeated the path.
    #[test]
    fn clones_of_one_compile_are_one_sighting() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        let _ = compile(path).unwrap();
        let q = compile(path).unwrap();
        assert!(q.admit != 0);
        // `PathCalculator::create` borrows the query and does not admit.
        assert_eq!(calc(&q, &doc).len(), 2);
        for _ in 0..4 {
            assert_eq!(calc_owned(q.clone(), &doc).len(), 2);
        }
        // So is the original, evaluated after its clones.
        assert_eq!(calc_owned(q, &doc).len(), 2);
        let stats = path_cache_stats();
        assert_eq!((stats.inserts, stats.entries, stats.rejected), (0, 0, 0));
        assert!(matches!(compile(path).unwrap().root, QueryRoot::Pest(_)));
    }

    /// Separate compiles are separate sightings, even when every one was made before the
    /// first was evaluated: the second evaluated compile admits the path.
    #[test]
    fn two_evaluated_compiles_admit_the_path() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        let (first, second) = (compile(path).unwrap(), compile(path).unwrap());
        assert_eq!(calc_owned(first, &doc).len(), 2);
        assert_eq!(path_cache_stats().entries, 0);
        assert_eq!(calc_owned(second, &doc).len(), 2);
        let stats = path_cache_stats();
        assert_eq!((stats.inserts, stats.entries), (1, 1));
        assert!(matches!(compile(path).unwrap().root, QueryRoot::Ir(_)));
    }

    /// After an earlier sighting, the first evaluated clone of the next compile admits the
    /// path; its other clones neither count again nor insert it twice.
    #[test]
    fn clones_of_an_admitted_query_insert_the_path_once() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        assert_eq!(get(path, &doc).len(), 2);
        let q = compile(path).unwrap();
        for _ in 0..4 {
            assert_eq!(calc_owned(q.clone(), &doc).len(), 2);
        }
        let stats = path_cache_stats();
        assert_eq!((stats.inserts, stats.entries, stats.rejected), (1, 1, 0));
        assert!(matches!(compile(path).unwrap().root, QueryRoot::Ir(_)));
    }

    /// A clone shortened by a pop does not evaluate the path, so it leaves the shared token
    /// to the clone that does.
    #[test]
    fn a_popped_clone_leaves_the_sighting_to_the_full_query() {
        let doc = doc();
        let path = "$.items[?(@.qty>5)].name";
        assert_eq!(get(path, &doc).len(), 2);
        let q = compile(path).unwrap();
        let mut parent = q.clone();
        assert_eq!(parent.pop_last_object_key(), Some("name".to_string()));
        assert_eq!(calc_owned(parent, &doc).len(), 2);
        assert_eq!(path_cache_stats().entries, 0);
        assert_eq!(calc_owned(q, &doc), vec![json!("b"), json!("c")]);
        assert_eq!(path_cache_stats().inserts, 1);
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
                admit: 0,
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
