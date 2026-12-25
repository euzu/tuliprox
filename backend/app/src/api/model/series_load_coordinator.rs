use lru::LruCache;
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

/// How long a failed series episode fetch is remembered per target and series.
pub(crate) const FAILED_SERIES_TTL: Duration = Duration::from_mins(10);

/// Maximum number of failed series entries held in memory at once.
pub(crate) const MAX_FAILED_SERIES_ENTRIES: usize = 1000;

type SeriesKey = (String, u32);

#[derive(Debug, Clone, Copy)]
struct FailedSeriesEntry {
    expires_at: Instant,
    epoch: u64,
}

/// Coalesces concurrent series detail loads and remembers recent failures per target and series.
///
/// Failed reads are bounded by [`MAX_FAILED_SERIES_ENTRIES`] and expire after
/// [`FAILED_SERIES_TTL`] or when the target's playlist epoch advances.
pub(crate) struct SeriesLoadCoordinator {
    guards: Mutex<HashMap<SeriesKey, Weak<Mutex<()>>>>,
    failed: StdMutex<LruCache<SeriesKey, FailedSeriesEntry>>,
    ttl: Duration,
}

impl Default for SeriesLoadCoordinator {
    fn default() -> Self { Self::with_limits(MAX_FAILED_SERIES_ENTRIES, FAILED_SERIES_TTL) }
}

impl SeriesLoadCoordinator {
    pub(crate) fn with_limits(max_entries: usize, ttl: Duration) -> Self {
        let capacity = NonZeroUsize::new(max_entries).unwrap_or(NonZeroUsize::MIN);
        Self { guards: Mutex::new(HashMap::new()), failed: StdMutex::new(LruCache::new(capacity)), ttl }
    }

    fn lock_failed(&self) -> MutexGuard<'_, LruCache<SeriesKey, FailedSeriesEntry>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the single-flight lock for `(target, series_id)`, pruning finished guards.
    pub(crate) async fn guard_for(&self, target: &str, series_id: u32) -> Arc<Mutex<()>> {
        let key = (target.to_string(), series_id);
        let mut guards = self.guards.lock().await;
        guards.retain(|_, guard| guard.strong_count() > 0);
        if let Some(guard) = guards.get(&key).and_then(Weak::upgrade) {
            return guard;
        }
        let guard = Arc::new(Mutex::new(()));
        guards.insert(key, Arc::downgrade(&guard));
        guard
    }

    /// True when `(target, series_id)` failed recently for `epoch`. Drops expired or stale entries.
    pub(crate) fn is_failed(&self, target: &str, series_id: u32, epoch: u64) -> bool {
        let key = (target.to_string(), series_id);
        let now = Instant::now();
        let mut cache = self.lock_failed();
        let Some(entry) = cache.get(&key).copied() else {
            return false;
        };
        if entry.expires_at > now && entry.epoch == epoch {
            true
        } else {
            cache.pop(&key);
            false
        }
    }

    /// Records a failed read for `(target, series_id)` at `epoch`, dropping expired entries first.
    pub(crate) fn record_failure(&self, target: &str, series_id: u32, epoch: u64) {
        let now = Instant::now();
        let mut cache = self.lock_failed();
        let stale: Vec<SeriesKey> = cache
            .iter()
            .filter(|((entry_target, _), entry)| {
                entry.expires_at <= now || (entry_target == target && entry.epoch != epoch)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            cache.pop(&key);
        }
        cache.put((target.to_string(), series_id), FailedSeriesEntry { expires_at: now + self.ttl, epoch });
    }

    /// Clears a remembered failure after episodes are available.
    pub(crate) fn clear_entry(&self, target: &str, series_id: u32) {
        self.lock_failed().pop(&(target.to_string(), series_id));
    }

    /// Clears every remembered failure for `target`.
    pub(crate) fn clear_target(&self, target: &str) {
        let mut cache = self.lock_failed();
        let keys: Vec<SeriesKey> = cache.iter().filter(|((t, _), _)| t == target).map(|(k, _)| k.clone()).collect();
        for key in keys {
            cache.pop(&key);
        }
    }

    /// Clears every remembered failure across all targets.
    pub(crate) fn clear_all(&self) { self.lock_failed().clear(); }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize { self.lock_failed().len() }
}

#[cfg(test)]
mod tests {
    use super::{SeriesLoadCoordinator, FAILED_SERIES_TTL, MAX_FAILED_SERIES_ENTRIES};
    use std::{sync::Arc, time::Duration};

    #[tokio::test(start_paused = true)]
    async fn failure_expires_after_ttl_and_drops_expired_entries() {
        let coord = SeriesLoadCoordinator::default();
        coord.record_failure("main", 301, 1);
        assert!(coord.is_failed("main", 301, 1));
        // Different target or different epoch does not match.
        assert!(!coord.is_failed("other", 301, 1));

        tokio::time::advance(FAILED_SERIES_TTL.saturating_sub(Duration::from_secs(1))).await;
        assert!(coord.is_failed("main", 301, 1));

        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!coord.is_failed("main", 301, 1));
        assert_eq!(coord.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cache_is_bounded_and_drops_expired_before_eviction() {
        let coord = SeriesLoadCoordinator::default();
        for id in 0..u32::try_from(MAX_FAILED_SERIES_ENTRIES).unwrap() {
            coord.record_failure("main", id, 1);
        }
        assert_eq!(coord.len(), MAX_FAILED_SERIES_ENTRIES);

        // Inserting one more active entry keeps the cache at 1000 and evicts LRU (0).
        coord.record_failure("main", 1000, 1);
        assert_eq!(coord.len(), MAX_FAILED_SERIES_ENTRIES);
        assert!(!coord.is_failed("main", 0, 1));
        assert!(coord.is_failed("main", 1, 1));
        assert!(coord.is_failed("main", 1000, 1));

        // After TTL passes, recording one entry drops all expired ones.
        tokio::time::advance(FAILED_SERIES_TTL).await;
        coord.record_failure("main", 2000, 1);
        assert_eq!(coord.len(), 1);
        assert!(coord.is_failed("main", 2000, 1));
    }

    #[tokio::test]
    async fn clear_entry_and_clear_target_and_single_flight() {
        let coord = SeriesLoadCoordinator::default();
        coord.record_failure("main", 1, 1);
        coord.record_failure("main", 2, 1);
        coord.record_failure("other", 1, 1);

        coord.clear_entry("main", 1);
        assert!(!coord.is_failed("main", 1, 1));
        assert!(coord.is_failed("main", 2, 1));
        assert!(coord.is_failed("other", 1, 1));

        coord.clear_target("main");
        assert!(!coord.is_failed("main", 2, 1));
        assert!(coord.is_failed("other", 1, 1));

        let g1 = coord.guard_for("main", 301).await;
        let g2 = coord.guard_for("main", 301).await;
        assert!(Arc::ptr_eq(&g1, &g2));
        drop(g1);
        drop(g2);
        let g3 = coord.guard_for("main", 301).await;
        assert_eq!(Arc::strong_count(&g3), 1);
    }
}
