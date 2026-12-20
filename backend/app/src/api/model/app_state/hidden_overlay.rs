//! Bounded cache of resolved hidden overlay rows for Explorer target listings.
//!
//! One entry holds the headers of every effectively hidden item of one target and cluster,
//! with the input and target overrides already applied, before the per-request filter and
//! projection. An entry is reused only while its fingerprint stands: the content revisions
//! of the target and feeding input override files plus the length and modification time of
//! each feeding input playlist database. An empty result is cached too: hidden ids that
//! resolve to nothing (for example after the provider removed the item) would otherwise
//! rescan every feeding input on each listing. The cache keeps at most
//! [`HIDDEN_OVERLAY_CACHE_CAPACITY`] entries and
//! [`HIDDEN_OVERLAY_CACHE_MAX_HEADERS`] cached headers in total, and evicts the least
//! recently used entry first. Concurrent resolves of one key share one pass: callers wait
//! on a per-key gate and recheck the cache before resolving themselves.

use super::AppState;
use shared::model::{PlaylistItemHeader, XtreamCluster};
use std::sync::Arc;

/// Maximum number of cached (target, cluster) hidden overlays.
pub(crate) const HIDDEN_OVERLAY_CACHE_CAPACITY: usize = 16;

/// Maximum number of cached headers across all entries. One entry larger
/// than the bound is not cached at all; storing smaller entries evicts
/// least recently used entries until the total fits again.
pub(crate) const HIDDEN_OVERLAY_CACHE_MAX_HEADERS: usize = 100_000;

/// Cheap change signal of one feeding input: its override revision and database stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenInputFingerprint {
    pub parent: String,
    pub override_revision: String,
    /// Database length in bytes; 0 when the database does not exist.
    pub db_len: u64,
    /// Database modification time as nanoseconds since the Unix epoch; 0 when absent or unknown.
    pub db_mtime_nanos: u128,
    /// Resolved catalog identity for inputs whose stored database
    /// belongs to a portal (Stalker); 0 for every other input. A
    /// portal or device change misses the cache even when the
    /// manifest file stamp does not move.
    pub catalog_identity: u64,
}

/// Everything the resolved hidden rows depend on for one target request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HiddenOverlayFingerprint {
    pub target_revision: String,
    pub inputs: Vec<HiddenInputFingerprint>,
    /// Alias resolution the hidden rows were collected under: removing
    /// an alias changes which override sections map to a parent, so a
    /// standing fingerprint must not serve rows resolved with it.
    pub aliases: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HiddenOverlayKey {
    pub target: String,
    pub cluster: XtreamCluster,
}

struct HiddenOverlayEntry {
    key: HiddenOverlayKey,
    fingerprint: HiddenOverlayFingerprint,
    rows: Arc<Vec<PlaylistItemHeader>>,
}

/// Least recently used cache of resolved hidden rows, bounded by entry
/// count and by the total number of cached headers. Entries are kept in
/// use order: the front entry is the least recently used one.
pub struct HiddenOverlayCache {
    entries: Vec<HiddenOverlayEntry>,
    total_rows: usize,
    max_headers: usize,
}

impl Default for HiddenOverlayCache {
    fn default() -> Self { Self { entries: Vec::new(), total_rows: 0, max_headers: HIDDEN_OVERLAY_CACHE_MAX_HEADERS } }
}

impl HiddenOverlayCache {
    /// The cached rows for `key` when `fingerprint` still stands.
    pub fn get(
        &mut self,
        key: &HiddenOverlayKey,
        fingerprint: &HiddenOverlayFingerprint,
    ) -> Option<Arc<Vec<PlaylistItemHeader>>> {
        let position = self.entries.iter().position(|entry| &entry.key == key && &entry.fingerprint == fingerprint)?;
        let entry = self.entries.remove(position);
        let rows = Arc::clone(&entry.rows);
        self.entries.push(entry);
        Some(rows)
    }

    /// Stores `rows` under `key` and `fingerprint`, evicting least
    /// recently used entries. An empty row set is stored as an empty
    /// entry, so a key whose hidden ids resolve to nothing does not
    /// rescan its inputs while the fingerprint stands; storing under a
    /// new fingerprint replaces the previous entry of the key. An entry
    /// larger than the header bound is skipped entirely.
    pub fn store(
        &mut self,
        key: HiddenOverlayKey,
        fingerprint: HiddenOverlayFingerprint,
        rows: Vec<PlaylistItemHeader>,
    ) {
        if let Some(position) = self.entries.iter().position(|entry| entry.key == key) {
            self.total_rows -= self.entries.remove(position).rows.len();
        }
        if rows.len() > self.max_headers {
            return;
        }
        self.total_rows += rows.len();
        self.entries.push(HiddenOverlayEntry { key, fingerprint, rows: Arc::new(rows) });
        while self.entries.len() > HIDDEN_OVERLAY_CACHE_CAPACITY || self.total_rows > self.max_headers {
            self.total_rows -= self.entries.remove(0).rows.len();
        }
    }

    pub fn len(&self) -> usize { self.entries.len() }

    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    /// Total number of cached headers across all entries.
    pub fn rows_len(&self) -> usize { self.total_rows }
}

impl AppState {
    /// The cached hidden rows for one target and cluster, when the fingerprint still stands.
    pub fn hidden_overlay_cached(
        &self,
        key: &HiddenOverlayKey,
        fingerprint: &HiddenOverlayFingerprint,
    ) -> Option<Arc<Vec<PlaylistItemHeader>>> {
        self.overrides.hidden_cache().lock().ok()?.get(key, fingerprint)
    }

    /// Stores resolved hidden rows for later requests with the same fingerprint.
    pub fn store_hidden_overlay(
        &self,
        key: HiddenOverlayKey,
        fingerprint: HiddenOverlayFingerprint,
        rows: Vec<PlaylistItemHeader>,
    ) {
        if let Ok(mut cache) = self.overrides.hidden_cache().lock() {
            cache.store(key, fingerprint, rows);
        }
    }

    /// The per-key gate registration that coalesces concurrent
    /// hidden resolves: the caller that holds the gate resolves and
    /// stores the rows, waiters then recheck the cache instead of
    /// scanning the inputs again. The registration keeps the key
    /// mapped to this gate until its last holder drops.
    pub(crate) fn hidden_overlay_gate(&self, key: &HiddenOverlayKey) -> super::override_state::HiddenGateRegistration {
        self.overrides.hidden_gate(key.clone())
    }

    /// Number of cached hidden overlays; used by tests.
    #[cfg(test)]
    pub(crate) fn hidden_overlay_cache_len(&self) -> usize {
        self.overrides.hidden_cache().lock().map_or(0, |cache| cache.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(id: &str) -> PlaylistItemHeader {
        PlaylistItemHeader { id: id.into(), name: id.into(), ..Default::default() }
    }

    fn fingerprint(revision: &str) -> HiddenOverlayFingerprint {
        HiddenOverlayFingerprint {
            target_revision: revision.to_string(),
            aliases: Vec::new(),
            inputs: vec![HiddenInputFingerprint {
                parent: "input-a".to_string(),
                override_revision: "in-1".to_string(),
                db_len: 10,
                db_mtime_nanos: 42,
                catalog_identity: 0,
            }],
        }
    }

    fn key(cluster: XtreamCluster) -> HiddenOverlayKey { HiddenOverlayKey { target: "target-a".to_string(), cluster } }

    #[test]
    fn cache_hit_requires_the_same_fingerprint_and_evicts_least_recently_used() {
        let mut cache = HiddenOverlayCache::default();
        cache.store(key(XtreamCluster::Live), fingerprint("t1"), vec![header("a")]);
        assert_eq!(cache.len(), 1);
        let hit = cache.get(&key(XtreamCluster::Live), &fingerprint("t1")).expect("same fingerprint hits");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].id.as_ref(), "a");
        assert!(cache.get(&key(XtreamCluster::Live), &fingerprint("t2")).is_none(), "changed revision misses");
        assert!(cache.get(&key(XtreamCluster::Video), &fingerprint("t1")).is_none(), "other cluster misses");

        cache.store(key(XtreamCluster::Live), fingerprint("t2"), Vec::new());
        assert_eq!(cache.len(), 1, "an empty store replaces the previous entry with an empty one");
        let empty = cache.get(&key(XtreamCluster::Live), &fingerprint("t2")).expect("empty entry hits");
        assert_eq!(empty.len(), 0);
        assert!(cache.get(&key(XtreamCluster::Live), &fingerprint("t1")).is_none(), "the replaced rows stay gone");

        let mut bounded = HiddenOverlayCache::default();
        for index in 0..(HIDDEN_OVERLAY_CACHE_CAPACITY + 2) {
            bounded.store(
                HiddenOverlayKey { target: format!("t{index}"), cluster: XtreamCluster::Live },
                fingerprint("t1"),
                vec![header("x")],
            );
        }
        assert_eq!(bounded.len(), HIDDEN_OVERLAY_CACHE_CAPACITY);
        let oldest = HiddenOverlayKey { target: "t0".to_string(), cluster: XtreamCluster::Live };
        assert!(bounded.get(&oldest, &fingerprint("t1")).is_none(), "the oldest entry is evicted first");
    }

    #[test]
    fn cache_caps_total_rows_and_skips_oversized_entries() {
        let mut cache = HiddenOverlayCache { max_headers: 3, ..HiddenOverlayCache::default() };
        let first = HiddenOverlayKey { target: "t1".to_string(), cluster: XtreamCluster::Live };
        let second = HiddenOverlayKey { target: "t2".to_string(), cluster: XtreamCluster::Live };
        cache.store(first.clone(), fingerprint("t1"), vec![header("a"), header("b")]);
        assert_eq!(cache.rows_len(), 2);
        cache.store(second.clone(), fingerprint("t1"), vec![header("c"), header("d")]);
        assert_eq!(cache.len(), 1, "storing the second entry evicts the first to fit the row bound");
        assert_eq!(cache.rows_len(), 2);
        assert!(cache.get(&first, &fingerprint("t1")).is_none(), "the evicted entry stays gone");
        assert_eq!(cache.get(&second, &fingerprint("t1")).expect("second entry hits").len(), 2);

        let oversized = HiddenOverlayKey { target: "t3".to_string(), cluster: XtreamCluster::Live };
        cache.store(oversized.clone(), fingerprint("t1"), vec![header("e"), header("f"), header("g"), header("h")]);
        assert_eq!(cache.len(), 1, "an entry over the row bound is not cached");
        assert_eq!(cache.rows_len(), 2);
        assert!(cache.get(&oversized, &fingerprint("t1")).is_none(), "the oversized entry never hits");
    }
}
