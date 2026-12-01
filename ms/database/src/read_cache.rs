//! Shared, short-lived read cache (MS-FFI.md §3 "Read cache").
//!
//! A database step that sets `cache.ttlSeconds` keeps the rows of its read-only query for that
//! long, filed under the same key as the per-evaluation de-duplication (connection, SQL, bound
//! values). Every rule, version and caller of the engine that asks the same question within the
//! TTL gets those rows. Steps without the setting never read or fill it.
//!
//! Guards: the TTL is at least 30 s, one fetch at a time per key (concurrent misses wait for it), errors
//! are never kept, an answer above the per-entry limits is not kept, and the whole cache is held
//! under a byte budget with least-recently-used eviction.

use crate::error::DatabaseError;
use crate::scope::DedupKey;
use hashlink::LruCache;
use serde::Deserialize;
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OnceCell;
use tokio::time::Instant;

pub const DEFAULT_READ_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_READ_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_READ_CACHE_MAX_ENTRY_ROWS: usize = 10_000;
/// The shortest TTL a step can ask for: a lower `ttlSeconds` is raised to it. There is no maximum.
pub const READ_CACHE_MIN_TTL_SECONDS: u64 = 30;

/// Engine-wide limits of the read cache (`readCache` in the database configuration). Absent
/// fields take the defaults; `maxBytes: 0` turns the cache off for every step.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadCacheConfig {
    pub max_bytes: Option<usize>,
    pub max_entry_bytes: Option<usize>,
    pub max_entry_rows: Option<usize>,
}

/// A step's `cache` setting: `{ "ttlSeconds": 300 }`. Absent, null or 0 means no caching.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StepCache {
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

/// What the read cache did for one query, reported in the step's trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheOutcome {
    /// The step did not opt in, the cache is off, or the statement is not read-only.
    Bypass,
    /// Answered from kept rows fetched `age` ago (`shared` false: by an earlier identical query of
    /// the same evaluation).
    Hit { age: Duration, shared: bool },
    /// Fetched from the database; `kept` is false when the answer was above the entry limits.
    Miss { kept: bool },
}

impl CacheOutcome {
    /// The trace's `cache` object.
    pub fn to_json(self) -> Value {
        match self {
            CacheOutcome::Bypass => serde_json::json!({ "status": "bypass" }),
            CacheOutcome::Hit { age, shared } => serde_json::json!({
                "status": "hit",
                "ageMs": u64::try_from(age.as_millis()).unwrap_or(u64::MAX),
                "scope": if shared { "engine" } else { "evaluation" },
            }),
            CacheOutcome::Miss { kept } => serde_json::json!({ "status": "miss", "kept": kept }),
        }
    }
}

/// Counters and size of the read cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadCacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub bypasses: u64,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    max_bytes: usize,
    max_entry_bytes: usize,
    max_entry_rows: usize,
}

impl From<&ReadCacheConfig> for Limits {
    fn from(config: &ReadCacheConfig) -> Self {
        Self {
            max_bytes: config.max_bytes.unwrap_or(DEFAULT_READ_CACHE_MAX_BYTES),
            max_entry_bytes: config
                .max_entry_bytes
                .unwrap_or(DEFAULT_READ_CACHE_MAX_ENTRY_BYTES),
            max_entry_rows: config
                .max_entry_rows
                .unwrap_or(DEFAULT_READ_CACHE_MAX_ENTRY_ROWS),
        }
    }
}

/// Kept rows and when they arrived.
#[derive(Debug)]
struct Entry {
    rows: Arc<Vec<Value>>,
    fetched_at: Instant,
    bytes: usize,
}

#[derive(Debug)]
struct Kept {
    entries: LruCache<DedupKey, Entry>,
    bytes: usize,
}

type Fetched = Result<(Arc<Vec<Value>>, Instant), DatabaseError>;

/// One engine's read cache.
#[derive(Debug)]
pub(crate) struct ReadCache {
    limits: Limits,
    kept: Mutex<Kept>,
    /// Fetches in flight: callers that miss the same key wait for the first one's answer.
    inflight: Mutex<HashMap<DedupKey, Arc<OnceCell<Fetched>>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    bypasses: AtomicU64,
}

impl ReadCache {
    pub(crate) fn new(config: &ReadCacheConfig) -> Self {
        Self {
            limits: Limits::from(config),
            kept: Mutex::new(Kept {
                entries: LruCache::new_unbounded(),
                bytes: 0,
            }),
            inflight: Mutex::new(HashMap::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bypasses: AtomicU64::new(0),
        }
    }

    /// How long a step's answers are kept: its `ttlSeconds`, at least 30 s, or `None` (bypass)
    /// when the step did not opt in or the cache is off.
    pub(crate) fn ttl_for(&self, step: Option<StepCache>) -> Option<Duration> {
        let seconds = step?.ttl_seconds.filter(|s| *s > 0)?;
        if self.limits.max_bytes == 0 {
            return None;
        }
        Some(Duration::from_secs(seconds.max(READ_CACHE_MIN_TTL_SECONDS)))
    }

    pub(crate) fn record_bypass(&self) {
        self.bypasses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_evaluation_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Kept rows for `key` younger than `ttl`, or the rows of one fetch shared by every caller
    /// that misses the key while it runs. A fetch that fails is reported to everyone waiting for
    /// it and never kept.
    pub(crate) async fn get_or_fetch<F, Fut>(
        &self,
        key: &DedupKey,
        ttl: Duration,
        fetch: F,
    ) -> (Result<Arc<Vec<Value>>, DatabaseError>, CacheOutcome)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<Value>, DatabaseError>>,
    {
        if let Some((rows, age)) = self.fresh(key, ttl) {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return (Ok(rows), CacheOutcome::Hit { age, shared: true });
        }

        let cell = self
            .inflight
            .lock()
            .map(|mut inflight| inflight.entry(key.clone()).or_default().clone())
            .unwrap_or_else(|_| Arc::new(OnceCell::new()));
        let fetched_here = Cell::new(false);
        let fetched = cell
            .get_or_init(|| async {
                fetched_here.set(true);
                fetch().await.map(|rows| (Arc::new(rows), Instant::now()))
            })
            .await
            .clone();

        let mut kept = false;
        if fetched_here.get() {
            if let Ok((rows, fetched_at)) = &fetched {
                kept = self.keep(key, rows, *fetched_at);
            }
            if let Ok(mut inflight) = self.inflight.lock() {
                if inflight.get(key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
                    inflight.remove(key);
                }
            }
        }

        match fetched {
            Ok((rows, fetched_at)) if !fetched_here.get() => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                let age = fetched_at.elapsed();
                (Ok(rows), CacheOutcome::Hit { age, shared: true })
            }
            Ok((rows, _)) => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                (Ok(rows), CacheOutcome::Miss { kept })
            }
            Err(e) => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                (Err(e), CacheOutcome::Miss { kept: false })
            }
        }
    }

    /// Kept rows still younger than `ttl` (an older entry is dropped).
    fn fresh(&self, key: &DedupKey, ttl: Duration) -> Option<(Arc<Vec<Value>>, Duration)> {
        let mut kept = self.kept.lock().ok()?;
        let entry = kept.entries.get(key)?;
        let age = entry.fetched_at.elapsed();
        if age < ttl {
            return Some((entry.rows.clone(), age));
        }
        if let Some(stale) = kept.entries.remove(key) {
            kept.bytes -= stale.bytes;
        }
        None
    }

    /// Keeps `rows` unless they are above the entry limits; evicts the least recently used
    /// entries to stay under the byte budget. Whether the rows were kept.
    fn keep(&self, key: &DedupKey, rows: &Arc<Vec<Value>>, fetched_at: Instant) -> bool {
        if rows.len() > self.limits.max_entry_rows {
            return false;
        }
        let bytes = key.approx_bytes() + rows_bytes(rows);
        if bytes > self.limits.max_entry_bytes || bytes > self.limits.max_bytes {
            return false;
        }
        let Ok(mut kept) = self.kept.lock() else {
            return false;
        };
        if let Some(old) = kept.entries.remove(key) {
            kept.bytes -= old.bytes;
        }
        while kept.bytes + bytes > self.limits.max_bytes {
            match kept.entries.remove_lru() {
                Some((_, evicted)) => kept.bytes -= evicted.bytes,
                None => break,
            }
        }
        kept.bytes += bytes;
        kept.entries.insert(
            key.clone(),
            Entry {
                rows: rows.clone(),
                fetched_at,
                bytes,
            },
        );
        true
    }

    /// Drops every kept answer of `connection` (every answer when `None`). How many were dropped.
    pub(crate) fn flush(&self, connection: Option<&str>) -> usize {
        let Ok(mut kept) = self.kept.lock() else {
            return 0;
        };
        let doomed: Vec<DedupKey> = kept
            .entries
            .iter()
            .filter(|(key, _)| connection.is_none_or(|name| key.connection() == name))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &doomed {
            if let Some(entry) = kept.entries.remove(key) {
                kept.bytes -= entry.bytes;
            }
        }
        doomed.len()
    }

    pub(crate) fn stats(&self) -> ReadCacheStats {
        let (entries, bytes) = self
            .kept
            .lock()
            .map(|kept| (kept.entries.len(), kept.bytes))
            .unwrap_or_default();
        ReadCacheStats {
            entries,
            bytes,
            max_bytes: self.limits.max_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bypasses: self.bypasses.load(Ordering::Relaxed),
        }
    }
}

/// Approximate memory of decoded rows: string and key lengths plus a fixed cost per value.
fn rows_bytes(rows: &[Value]) -> usize {
    rows.iter().map(value_bytes).sum()
}

fn value_bytes(value: &Value) -> usize {
    const VALUE: usize = 32;
    VALUE
        + match value {
            Value::String(s) => s.len(),
            Value::Array(items) => items.iter().map(value_bytes).sum(),
            Value::Object(map) => map.iter().map(|(k, v)| k.len() + value_bytes(v)).sum(),
            _ => 0,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bind::{BindValue, BoundQuery};
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    fn key(region: &str) -> DedupKey {
        DedupKey::new(
            "sr",
            &BoundQuery {
                sql: "SELECT rate FROM fx WHERE region = ?".into(),
                params: vec![BindValue::Text(region.to_string())],
            },
        )
    }

    fn cache() -> ReadCache {
        ReadCache::new(&ReadCacheConfig::default())
    }

    const TTL: Duration = Duration::from_secs(60);

    async fn ask(
        cache: &ReadCache,
        key: &DedupKey,
        calls: &AtomicUsize,
        rows: Value,
    ) -> CacheOutcome {
        let (result, outcome) = cache
            .get_or_fetch(key, TTL, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![rows])
            })
            .await;
        assert!(result.is_ok());
        outcome
    }

    #[test]
    fn steps_without_a_ttl_bypass_and_the_ttl_is_at_least_30_s() {
        let cache = cache();
        assert_eq!(cache.ttl_for(None), None);
        assert_eq!(cache.ttl_for(Some(StepCache { ttl_seconds: None })), None);
        assert_eq!(
            cache.ttl_for(Some(StepCache {
                ttl_seconds: Some(0)
            })),
            None
        );
        assert_eq!(
            cache.ttl_for(Some(StepCache {
                ttl_seconds: Some(60)
            })),
            Some(TTL)
        );
        assert_eq!(
            cache.ttl_for(Some(StepCache {
                ttl_seconds: Some(5)
            })),
            Some(Duration::from_secs(READ_CACHE_MIN_TTL_SECONDS))
        );
        assert_eq!(
            cache.ttl_for(Some(StepCache {
                ttl_seconds: Some(30 * 86_400)
            })),
            Some(Duration::from_secs(30 * 86_400))
        );
        assert_eq!(
            cache.ttl_for(Some(StepCache {
                ttl_seconds: Some(u64::MAX)
            })),
            Some(Duration::from_secs(u64::MAX))
        );
        let off = ReadCache::new(&ReadCacheConfig {
            max_bytes: Some(0),
            ..Default::default()
        });
        assert_eq!(
            off.ttl_for(Some(StepCache {
                ttl_seconds: Some(60)
            })),
            None
        );
    }

    #[test]
    fn the_step_setting_reads_ttl_seconds() {
        let step: StepCache = serde_json::from_value(json!({"ttlSeconds": 60})).unwrap();
        assert_eq!(step.ttl_seconds, Some(60));
        let empty: StepCache = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty.ttl_seconds, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_read_within_the_ttl_is_a_hit_and_after_it_a_miss() {
        let cache = cache();
        let calls = AtomicUsize::new(0);
        let k = key("us");
        assert_eq!(
            ask(&cache, &k, &calls, json!({"rate": 1})).await,
            CacheOutcome::Miss { kept: true }
        );
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(matches!(
            ask(&cache, &k, &calls, json!({"rate": 2})).await,
            CacheOutcome::Hit { shared: true, .. }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            ask(&cache, &k, &calls, json!({"rate": 3})).await,
            CacheOutcome::Miss { kept: true }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses, stats.entries), (1, 2, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn each_step_judges_freshness_by_its_own_ttl() {
        let cache = cache();
        let calls = AtomicUsize::new(0);
        let k = key("us");
        let day = Duration::from_secs(86_400);
        let fetch = |rate: i64| {
            let calls = &calls;
            move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![json!({ "rate": rate })])
            }
        };
        let _ = cache.get_or_fetch(&k, day, fetch(1)).await;
        tokio::time::advance(Duration::from_secs(7_200)).await;
        let (_, long) = cache.get_or_fetch(&k, day, fetch(2)).await;
        assert!(matches!(long, CacheOutcome::Hit { .. }));
        let (rows, short) = cache.get_or_fetch(&k, TTL, fetch(3)).await;
        assert_eq!(short, CacheOutcome::Miss { kept: true });
        assert_eq!(*rows.unwrap(), vec![json!({"rate": 3})]);
        let (rows, _) = cache.get_or_fetch(&k, day, fetch(4)).await;
        assert_eq!(*rows.unwrap(), vec![json!({"rate": 3})]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn different_bound_values_never_share_an_entry() {
        let cache = cache();
        let calls = AtomicUsize::new(0);
        ask(&cache, &key("us"), &calls, json!({"rate": 1})).await;
        ask(&cache, &key("ca"), &calls, json!({"rate": 2})).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let (rows, _) = cache
            .get_or_fetch(&key("ca"), TTL, || async { unreachable!() })
            .await;
        assert_eq!(*rows.unwrap(), vec![json!({"rate": 2})]);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_misses_on_one_key_cause_one_fetch() {
        let cache = Arc::new(cache());
        let calls = Arc::new(AtomicUsize::new(0));
        let local = tokio::task::LocalSet::new();
        let outcomes = local
            .run_until(async {
                let tasks: Vec<_> = (0..50)
                    .map(|_| {
                        let (cache, calls) = (cache.clone(), calls.clone());
                        tokio::task::spawn_local(async move {
                            let (rows, outcome) = cache
                                .get_or_fetch(&key("us"), TTL, || async {
                                    calls.fetch_add(1, Ordering::SeqCst);
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                    Ok(vec![json!({"rate": 1})])
                                })
                                .await;
                            assert_eq!(*rows.unwrap(), vec![json!({"rate": 1})]);
                            outcome
                        })
                    })
                    .collect();
                let mut outcomes = Vec::new();
                for task in tasks {
                    outcomes.push(task.await.unwrap());
                }
                outcomes
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let misses = outcomes
            .iter()
            .filter(|o| matches!(o, CacheOutcome::Miss { .. }))
            .count();
        assert_eq!(misses, 1);
        assert!(cache.inflight.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_read_is_not_kept_and_the_next_call_retries() {
        let cache = cache();
        let (result, outcome) = cache
            .get_or_fetch(&key("us"), TTL, || async {
                Err(DatabaseError::Query("timeout".into()))
            })
            .await;
        assert!(result.is_err());
        assert_eq!(outcome, CacheOutcome::Miss { kept: false });
        assert_eq!(cache.stats().entries, 0);
        let calls = AtomicUsize::new(0);
        assert_eq!(
            ask(&cache, &key("us"), &calls, json!({"rate": 1})).await,
            CacheOutcome::Miss { kept: true }
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn answers_above_the_entry_limits_are_not_kept() {
        let cache = ReadCache::new(&ReadCacheConfig {
            max_entry_rows: Some(2),
            max_entry_bytes: Some(4096),
            ..Default::default()
        });
        let (_, outcome) = cache
            .get_or_fetch(&key("rows"), TTL, || async {
                Ok(vec![json!(1), json!(2), json!(3)])
            })
            .await;
        assert_eq!(outcome, CacheOutcome::Miss { kept: false });
        let (_, outcome) = cache
            .get_or_fetch(&key("bytes"), TTL, || async {
                Ok(vec![json!({"blob": "x".repeat(8192)})])
            })
            .await;
        assert_eq!(outcome, CacheOutcome::Miss { kept: false });
        assert_eq!(cache.stats().entries, 0);
    }

    #[tokio::test]
    async fn the_byte_budget_evicts_the_least_recently_used() {
        let cache = ReadCache::new(&ReadCacheConfig {
            max_bytes: Some(3000),
            ..Default::default()
        });
        let calls = AtomicUsize::new(0);
        let row = json!({"blob": "x".repeat(800)});
        for region in ["a", "b", "c"] {
            ask(&cache, &key(region), &calls, row.clone()).await;
        }
        // "a" is used again, so "b" is the least recently used when "d" needs room
        ask(&cache, &key("a"), &calls, row.clone()).await;
        ask(&cache, &key("d"), &calls, row.clone()).await;
        let stats = cache.stats();
        assert!(stats.bytes <= 3000, "{stats:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert!(matches!(
            ask(&cache, &key("a"), &calls, row.clone()).await,
            CacheOutcome::Hit { .. }
        ));
        assert_eq!(
            ask(&cache, &key("b"), &calls, row.clone()).await,
            CacheOutcome::Miss { kept: true }
        );
    }

    #[tokio::test]
    async fn flush_drops_one_connection_or_everything() {
        let cache = cache();
        let calls = AtomicUsize::new(0);
        ask(&cache, &key("us"), &calls, json!(1)).await;
        let pg = DedupKey::new(
            "pg",
            &BoundQuery {
                sql: "SELECT 1".into(),
                params: vec![],
            },
        );
        ask(&cache, &pg, &calls, json!(1)).await;
        assert_eq!(cache.flush(Some("sr")), 1);
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.flush(None), 1);
        assert_eq!(
            cache.stats(),
            ReadCacheStats {
                misses: 2,
                max_bytes: DEFAULT_READ_CACHE_MAX_BYTES,
                ..Default::default()
            }
        );
    }
}
