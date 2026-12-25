//! Per-target music catalogs for the Subsonic API.
//!
//! The target run writes the track ids that survived its pipeline to
//! `music_tracks.json` in the target storage directory. This holder
//! reads that file lazily per target and caches the set keyed by the
//! file path, modification time and length, so a rewritten file is
//! picked up on the next read. A missing or unreadable file reads as
//! an empty set. The playlist update event drops the cached entries
//! of the published targets, so a new run is visible at once even
//! when the rewritten file keeps its size and modification time.
//! Each load captures the target generation registered at its
//! start and stores its result only while that exact generation
//! stands; invalidation drops the entry, and the next load
//! registers a fresh one from a monotonic counter, so a load that
//! started before a rewrite (or before the target was removed and
//! recreated) never installs the old set afterwards. Dropping the
//! entry on invalidation also keeps the generation map bounded by
//! the targets with a load in flight or a cached entry.
//! Every load also stamps its set with a strictly increasing time,
//! which the music view exposes as part of its change stamp.

use crate::api::model::app_state::AppState;
use log::warn;
use shared::model::{EventKind, EventKindMask, EventMessage};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::SystemTime,
};
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::Config;

/// The music track ids of one target. The sorted ids share one
/// text buffer, so a large catalog costs no allocation per id.
#[derive(Debug, Default)]
pub struct TargetMusicSet {
    ids: Box<str>,
    /// End offset of every id in `ids`.
    ends: Box<[usize]>,
    stamp_ms: i64,
}

impl TargetMusicSet {
    pub fn new(track_ids: impl IntoIterator<Item = String>) -> Self { Self::new_stamped(track_ids, 0) }

    /// A set loaded by the catalog holder, stamped with its load
    /// time so a catalog change alone moves the view change stamp.
    pub fn new_stamped(track_ids: impl IntoIterator<Item = String>, stamp_ms: i64) -> Self {
        let mut sorted: Vec<String> = track_ids.into_iter().collect();
        sorted.sort_unstable();
        sorted.dedup();
        let ends = sorted
            .iter()
            .scan(0, |end, id| {
                *end += id.len();
                Some(*end)
            })
            .collect();
        Self { ids: sorted.concat().into_boxed_str(), ends, stamp_ms }
    }

    /// An empty set stamped like [`Self::new_stamped`].
    pub fn empty_stamped(stamp_ms: i64) -> Self { Self { stamp_ms, ..Self::default() } }

    /// Load time of this set in milliseconds since the epoch, or 0
    /// for a set built without the catalog holder.
    pub fn stamp_ms(&self) -> i64 { self.stamp_ms }

    fn id_at(&self, position: usize) -> &str {
        let start = position.checked_sub(1).map_or(0, |previous| self.ends[previous]);
        &self.ids[start..self.ends[position]]
    }

    pub fn contains(&self, track_id: &str) -> bool {
        let (mut low, mut high) = (0, self.ends.len());
        while low < high {
            let middle = low + (high - low) / 2;
            match self.id_at(middle).cmp(track_id) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return true,
            }
        }
        false
    }

    pub fn is_empty(&self) -> bool { self.ends.is_empty() }

    pub fn len(&self) -> usize { self.ends.len() }

    pub fn track_ids(&self) -> impl Iterator<Item = &str> { (0..self.len()).map(|position| self.id_at(position)) }
}

#[derive(Clone, PartialEq, Eq)]
struct CatalogKey {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

struct CachedCatalog {
    key: Option<CatalogKey>,
    set: Arc<TargetMusicSet>,
}

#[derive(Default)]
struct CatalogState {
    entries: HashMap<String, CachedCatalog>,
    generations: HashMap<String, u64>,
    /// Source of fresh generation values, advanced on every
    /// registration so a recreated target never reuses the
    /// generation a stale load captured before its removal.
    next_generation: u64,
}

/// Lazy per-target music catalogs with a file-stamp cache. The lock is
/// never held across an await: concurrent first loads may both read
/// the file, and a load stores its result only while the target
/// generation it captured still stands.
#[derive(Default)]
pub struct MusicTargetCatalogs {
    state: Mutex<CatalogState>,
    last_stamp: std::sync::atomic::AtomicI64,
    empty: Arc<TargetMusicSet>,
}

impl MusicTargetCatalogs {
    pub fn new() -> Self { Self::default() }

    /// Number of targets with a cached entry.
    pub fn cached_targets(&self) -> usize {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entries.len()
    }

    /// Drops one target's cached entry and its generation, so a
    /// load that started earlier cannot install its old result.
    /// Unknown targets are ignored and register nothing.
    pub fn remove(&self, target_name: &str) { self.invalidate(Some(target_name)); }

    /// Drops cached entries and the generations of the dropped
    /// targets. `None` drops every target. A load in flight finds
    /// its captured generation gone (or replaced by the fresh one
    /// a later load registered) and is refused at store time.
    pub fn invalidate(&self, target_name: Option<&str>) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(name) = target_name {
            state.entries.remove(name);
            state.generations.remove(name);
        } else {
            state.entries.clear();
            state.generations.clear();
        }
    }

    /// The generation of one target and its cached set when the
    /// file stamp still matches. Capturing registers the target
    /// with a fresh generation when none stands, so a later
    /// invalidation refuses even a load in flight.
    fn capture_generation(&self, target_name: &str, key: Option<&CatalogKey>) -> (u64, Option<Arc<TargetMusicSet>>) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let generation = if let Some(generation) = state.generations.get(target_name) {
            *generation
        } else {
            let generation = state.next_generation;
            state.next_generation = state.next_generation.wrapping_add(1);
            state.generations.insert(target_name.to_string(), generation);
            generation
        };
        let hit = state
            .entries
            .get(target_name)
            .filter(|cached| cached.key.as_ref() == key)
            // A present set under a missing key is a raced install: the
            // file it came from no longer matches the missing stamp.
            .filter(|cached| cached.key.is_some() || cached.set.is_empty())
            .map(|cached| Arc::clone(&cached.set));
        (generation, hit)
    }

    /// Installs one loaded set under its captured generation.
    /// Returns the set when the generation stood, `None` for a stale
    /// load after an invalidation, so the caller can retry under the
    /// current generation instead of serving the stale ids. A
    /// failed-publication marker that landed while the read was in
    /// flight also refuses the set: the ids just read may come from
    /// the stale file the failed publication left behind. A read
    /// that ran while the marker stood (`clean` is false) is refused
    /// the same way, even when a later write already cleared the
    /// marker: only a clean read is stored.
    fn accept_load(
        &self,
        target_name: &str,
        generation: u64,
        key: Option<CatalogKey>,
        set: Arc<TargetMusicSet>,
        target_path: &std::path::Path,
        clean: bool,
    ) -> Option<Arc<TargetMusicSet>> {
        if !clean || tuliprox_repository::target_music_catalog_publication_failed(target_path) {
            self.remove(target_name);
            return None;
        }
        self.store_if_current(target_name, generation, key, Arc::clone(&set)).then_some(set)
    }

    /// Stores one loaded set while the captured generation still
    /// stands. Returns false for a stale load after an
    /// invalidation; the next read then loads the current file.
    fn store_if_current(
        &self,
        target_name: &str,
        generation: u64,
        key: Option<CatalogKey>,
        set: Arc<TargetMusicSet>,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.generations.get(target_name).copied() != Some(generation) {
            return false;
        }
        state.entries.insert(target_name.to_string(), CachedCatalog { key, set });
        true
    }

    /// The next strictly increasing load stamp.
    fn next_stamp(&self) -> i64 {
        use std::sync::atomic::Ordering;
        let now = now_ms();
        let mut current = self.last_stamp.load(Ordering::SeqCst);
        loop {
            let next = now.max(current.saturating_add(1));
            match self.last_stamp.compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// The catalog of one target. A missing file, a corrupt file and
    /// an unresolvable storage path all read as an empty set. A load
    /// that an invalidation overtakes retries once under the current
    /// generation; a second stale load serves empty. Ids from a
    /// stale read never reach the current request.
    pub async fn get(&self, config: &Config, target_name: &str) -> Arc<TargetMusicSet> {
        let Some(target_path) = tuliprox_repository::get_target_storage_path(config, target_name) else {
            return Arc::clone(&self.empty);
        };
        // A failed publication left the stale file in place; serve
        // empty until the next successful catalog write clears it.
        // Drop the cached entry too, so the first read after the
        // clearing write reloads even when the rewritten file keeps
        // the old size and modification time.
        if tuliprox_repository::target_music_catalog_publication_failed(&target_path) {
            self.remove(target_name);
            return Arc::new(TargetMusicSet::empty_stamped(self.next_stamp()));
        }
        let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_path);
        for attempt in 0..2 {
            let key = catalog_key(&file_path);
            let (generation, hit) = self.capture_generation(target_name, key.as_ref());
            if let Some(set) = hit {
                return set;
            }
            let (set, clean, present) = match tuliprox_repository::load_target_music_tracks_detailed(&target_path).await
            {
                Ok(tuliprox_repository::LoadedTargetMusicTracks::Present(track_ids)) => {
                    (Arc::new(TargetMusicSet::new_stamped(track_ids, self.next_stamp())), true, true)
                }
                Ok(tuliprox_repository::LoadedTargetMusicTracks::Missing) => {
                    (Arc::new(TargetMusicSet::empty_stamped(self.next_stamp())), true, false)
                }
                // A read done while the failure mark stood served
                // no file at all. It stays uncached, so the retry
                // below reads the file a later write published.
                Ok(tuliprox_repository::LoadedTargetMusicTracks::Marked) => {
                    (Arc::new(TargetMusicSet::empty_stamped(self.next_stamp())), false, false)
                }
                Err(err) => {
                    // A failed read serves empty for this request only.
                    // Caching it under the file stamp would hide a later
                    // successful read of the same file version.
                    warn!("Music catalog for target '{target_name}' is unreadable, serving an empty set: {err}");
                    return Arc::new(TargetMusicSet::empty_stamped(self.next_stamp()));
                }
            };
            // The stamp sampled before the read must still describe
            // the file just read. A moved stamp retries under the
            // new stamp instead of caching the ids under the old one.
            let key_after = catalog_key(&file_path);
            let consistent = key_after == key && present == key_after.is_some();
            let clean = clean && consistent;
            match self.accept_load(target_name, generation, key, set, &target_path, clean) {
                Some(set) => return set,
                // Stale on the first attempt: loop retries once
                // under the current generation.
                None if attempt == 0 => {}
                None => return Arc::new(TargetMusicSet::empty_stamped(self.next_stamp())),
            }
        }
        Arc::new(TargetMusicSet::empty_stamped(self.next_stamp()))
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

fn catalog_key(file_path: &std::path::Path) -> Option<CatalogKey> {
    let metadata = std::fs::metadata(file_path).ok()?;
    Some(CatalogKey { path: file_path.to_path_buf(), modified: metadata.modified().ok(), len: metadata.len() })
}

impl AppState {
    /// The music catalog of one target, loaded lazily and cached.
    pub async fn target_music_set(&self, target_name: &str) -> Arc<TargetMusicSet> {
        let config = self.app_config.config.load();
        self.music_target_catalogs.get(&config, target_name).await
    }

    /// Drops cached music catalogs when a playlist update publishes
    /// targets, so the next read sees the files the run just wrote.
    pub(crate) fn spawn_music_target_catalog_listener(self: &Arc<Self>, cancel_token: &CancellationToken) {
        let mask = EventKindMask::new().with(EventKind::PlaylistUpdate);
        let mut receiver = self.event_manager.subscribe_filtered(mask);
        let catalogs = Arc::clone(&self.music_target_catalogs);
        let series_loads = Arc::clone(&self.series_loads);
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    () = cancel_token.cancelled() => break,
                    message = receiver.recv() => message,
                };
                match message {
                    Ok(EventMessage::PlaylistUpdate(summary)) => {
                        for name in summary.processed_targets() {
                            catalogs.invalidate(Some(name));
                            series_loads.clear_target(name);
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        catalogs.invalidate(None);
                        series_loads.clear_all();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{catalog_key, MusicTargetCatalogs, TargetMusicSet};
    use std::{path::PathBuf, sync::Arc};
    use tuliprox_core::model::Config;

    fn test_config(storage_dir: &std::path::Path) -> Config {
        Config { storage_dir: storage_dir.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn target_dir(storage_dir: &std::path::Path) -> PathBuf { storage_dir.join("music-target") }

    async fn save_ids(storage_dir: &std::path::Path, ids: &[&str]) {
        let owned: Vec<String> = ids.iter().map(std::string::ToString::to_string).collect();
        tuliprox_repository::save_target_music_tracks(&target_dir(storage_dir), &owned)
            .await
            .expect("save music tracks");
    }

    #[test]
    fn set_finds_every_id_and_nothing_between_them() {
        assert!(!TargetMusicSet::default().contains(""));
        let ids = ["tr-a", "tr-ab", "tr-b", "tr-c", "tr-c"];
        let set = TargetMusicSet::new(ids.map(str::to_string));
        assert_eq!(set.track_ids().collect::<Vec<_>>(), ["tr-a", "tr-ab", "tr-b", "tr-c"]);
        assert!(ids.iter().all(|id| set.contains(id)));
        assert!(["", "tr-", "tr-aa", "tr-bb", "tr-d"].iter().all(|id| !set.contains(id)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_read_is_not_cached_under_the_file_stamp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-a"]).await;
        let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_dir(dir.path()));
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o000)).expect("block the read");
        if std::fs::read(&file_path).is_ok() {
            // Permitted to read anyway (for example as root): nothing to prove.
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).expect("restore the read");
            return;
        }

        let blocked = catalogs.get(&config, "music-target").await;
        assert_eq!(blocked.len(), 0, "an unreadable catalog serves empty for that request");

        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644)).expect("restore the read");
        let set = catalogs.get(&config, "music-target").await;
        assert!(set.contains("tr-a"), "the next read retries instead of serving the cached failure");
        assert_eq!(catalogs.cached_targets(), 1);
    }

    #[tokio::test]
    async fn a_present_set_cached_under_a_missing_key_never_serves_stale_ids() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        // A load sampled the key while the file was missing, then
        // read the file after a target run created it. The raced
        // install stores the present ids under the missing key.
        let (generation, hit) = catalogs.capture_generation("music-target", None);
        assert!(hit.is_none());
        let raced = Arc::new(TargetMusicSet::new(["tr-1".to_string()]));
        assert!(catalogs.store_if_current("music-target", generation, None, raced));

        // The file is gone again (fail-closed removal). The stale
        // ids must not serve from the missing-key entry.
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0, "a present set under a missing key serves empty once the file is gone");
        assert!(!set.contains("tr-1"));

        save_ids(dir.path(), &["tr-2"]).await;
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-2"));
        assert!(!set.contains("tr-1"));
    }

    #[tokio::test]
    async fn missing_file_reads_as_empty_set() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0);
        assert!(set.is_empty());
        assert!(!set.contains("tr-a"));
    }

    #[tokio::test]
    async fn removed_file_reloads_as_empty_set_without_invalidation() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-a"]).await;
        assert!(catalogs.get(&config, "music-target").await.contains("tr-a"));

        // Fail-closed removal after a failed catalog write: the file
        // stamp changes to missing, so the next read serves empty.
        let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_dir(dir.path()));
        std::fs::remove_file(&file_path).expect("remove catalog file");
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0);
        assert!(!set.contains("tr-a"));
    }

    #[tokio::test]
    async fn reads_the_written_file_and_reloads_after_it_changes() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-b", "tr-a"]).await;

        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 2);
        assert!(set.contains("tr-a"));
        assert!(set.contains("tr-b"));
        assert!(!set.contains("tr-c"));
        let ids: Vec<String> = set.track_ids().map(std::string::ToString::to_string).collect();
        assert_eq!(ids, vec!["tr-a".to_string(), "tr-b".to_string()]);
        assert_eq!(catalogs.cached_targets(), 1);

        save_ids(dir.path(), &["tr-a", "tr-b", "tr-c"]).await;
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 3);
        assert!(set.contains("tr-c"));
    }

    #[tokio::test]
    async fn invalidate_forces_a_reload() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-a"]).await;
        assert!(catalogs.get(&config, "music-target").await.contains("tr-a"));

        save_ids(dir.path(), &["tr-b"]).await;
        catalogs.invalidate(Some("music-target"));
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-b"));
        assert!(!set.contains("tr-a"));
    }

    #[tokio::test]
    async fn corrupt_file_reads_as_empty_and_a_fixed_file_recovers() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        std::fs::create_dir_all(target_dir(dir.path())).expect("target dir");
        let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_dir(dir.path()));
        std::fs::write(&file_path, b"not json").expect("write corrupt file");

        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0);
        assert!(set.is_empty());

        save_ids(dir.path(), &["tr-a", "tr-b"]).await;
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 2);
        assert!(set.contains("tr-a"));
    }

    #[tokio::test]
    async fn remove_and_invalidate_prune_the_generation_entry() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-a"]).await;
        assert!(catalogs.get(&config, "music-target").await.contains("tr-a"));
        assert_eq!(catalogs.state.lock().unwrap().generations.len(), 1, "a load registers one generation");

        catalogs.remove("music-target");
        assert_eq!(catalogs.state.lock().unwrap().generations.len(), 0, "remove drops the generation entry");

        catalogs.remove("never-loaded");
        assert_eq!(
            catalogs.state.lock().unwrap().generations.len(),
            0,
            "removing an unknown target registers no generation"
        );

        assert!(catalogs.get(&config, "music-target").await.contains("tr-a"));
        catalogs.invalidate(Some("music-target"));
        assert_eq!(catalogs.state.lock().unwrap().generations.len(), 0, "invalidate drops the generation entry");
    }

    #[tokio::test]
    async fn a_stale_load_never_installs_after_the_target_is_recreated() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());

        // The target goes away and comes back under the same name; a
        // load for the new incarnation registers a fresh generation.
        catalogs.remove("music-target");
        save_ids(dir.path(), &["tr-new"]).await;
        assert!(catalogs.get(&config, "music-target").await.contains("tr-new"));

        // The load from before the removal must not install its old
        // set over the recreated target's entry.
        let old_set = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        assert!(!catalogs.store_if_current("music-target", generation, tracks_key(dir.path()), old_set));
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-new"), "the recreated target keeps its own set");
        assert!(!set.contains("tr-old"));
    }

    #[tokio::test]
    async fn remove_drops_the_cached_entry() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-a"]).await;
        assert!(catalogs.get(&config, "music-target").await.contains("tr-a"));
        assert_eq!(catalogs.cached_targets(), 1);

        catalogs.remove("music-target");
        assert_eq!(catalogs.cached_targets(), 0);

        let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_dir(dir.path()));
        std::fs::write(&file_path, b"broken").expect("write corrupt file");
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0, "after removal the corrupt file is read again and serves an empty set");
    }

    fn tracks_key(storage_dir: &std::path::Path) -> Option<super::CatalogKey> {
        let file_path = tuliprox_repository::get_target_music_tracks_file_path(&target_dir(storage_dir));
        catalog_key(&file_path)
    }

    #[tokio::test]
    async fn load_started_before_an_invalidate_never_installs_the_old_set() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        // A load captures the generation, then the file is
        // rewritten and the invalidation lands before it stores.
        let (generation, hit) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());
        assert!(hit.is_none());
        save_ids(dir.path(), &["tr-new"]).await;
        catalogs.invalidate(Some("music-target"));

        let old_set = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        assert!(
            !catalogs.store_if_current("music-target", generation, tracks_key(dir.path()), old_set),
            "the stale load must not install the old set"
        );
        assert_eq!(catalogs.cached_targets(), 0);

        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-new"));
        assert!(!set.contains("tr-old"));
    }

    #[tokio::test]
    async fn load_started_before_a_remove_never_installs_the_old_set() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());
        catalogs.remove("music-target");

        let old_set = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        assert!(!catalogs.store_if_current("music-target", generation, tracks_key(dir.path()), old_set));
        assert_eq!(catalogs.cached_targets(), 0);

        save_ids(dir.path(), &["tr-new"]).await;
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-new"));
    }

    #[tokio::test]
    async fn load_started_before_a_full_invalidate_never_installs_the_old_set() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());
        catalogs.invalidate(None);

        let old_set = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        assert!(!catalogs.store_if_current("music-target", generation, tracks_key(dir.path()), old_set));
        assert_eq!(catalogs.cached_targets(), 0);
    }

    #[tokio::test]
    async fn every_load_stamps_the_set_with_a_strictly_increasing_time() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-a"]).await;

        let first = catalogs.get(&config, "music-target").await;
        assert!(first.stamp_ms() > 0, "a loaded set carries its load stamp");
        let cached = catalogs.get(&config, "music-target").await;
        assert_eq!(cached.stamp_ms(), first.stamp_ms(), "a cache hit keeps the load stamp");

        save_ids(dir.path(), &["tr-a", "tr-b"]).await;
        catalogs.invalidate(Some("music-target"));
        let second = catalogs.get(&config, "music-target").await;
        assert!(second.contains("tr-b"));
        assert!(second.stamp_ms() > first.stamp_ms(), "a reload stamps strictly later than the previous load");
    }

    #[tokio::test]
    async fn a_stale_load_never_reaches_the_current_request() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        // A read in flight captured the generation, then a
        // publication rewrote the file and invalidated the target
        // before the read finished.
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());
        save_ids(dir.path(), &["tr-new"]).await;
        catalogs.invalidate(Some("music-target"));

        let stale = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        let accepted = catalogs.accept_load(
            "music-target",
            generation,
            tracks_key(dir.path()),
            stale,
            &target_dir(dir.path()),
            true,
        );
        assert!(accepted.is_none(), "the rejected read must not serve its ids to the current request");
        assert_eq!(catalogs.cached_targets(), 0);

        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-new"));
        assert!(!set.contains("tr-old"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_publication_serves_empty_until_the_next_successful_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        assert!(catalogs.get(&config, "music-target").await.contains("tr-old"));

        let target_path = target_dir(dir.path());
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o500)).expect("block writes");
        if std::fs::write(target_path.join("probe"), b"x").is_ok() {
            // Writes still succeed (for example as root): nothing to prove.
            let _ = std::fs::remove_file(target_path.join("probe"));
            std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o700)).expect("restore writes");
            return;
        }
        let failed = tuliprox_repository::publish_target_music_tracks(&target_path, &["tr-new".to_string()]).await;
        assert!(failed.is_err(), "both the catalog write and the stale removal fail in a read-only directory");

        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0, "a poisoned target serves empty, not the stale cached set");
        assert!(!set.contains("tr-old"));

        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o700)).expect("restore writes");
        tuliprox_repository::publish_target_music_tracks(&target_path, &["tr-new".to_string()])
            .await
            .expect("the next write succeeds");
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1, "a successful write clears the failure marker");
        assert!(set.contains("tr-new"));
        assert!(!set.contains("tr-old"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_finished_after_a_failed_publication_is_not_served() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        let target_path = target_dir(dir.path());

        // Without a failure marker the finished read is accepted
        // and served unchanged.
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());
        let read_set = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        let accepted =
            catalogs.accept_load("music-target", generation, tracks_key(dir.path()), read_set, &target_path, true);
        assert!(accepted.as_ref().is_some_and(|set| set.contains("tr-old")), "a clean read is served");
        assert_eq!(catalogs.cached_targets(), 1);

        catalogs.invalidate(Some("music-target"));
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());

        // The publication fails after the read captured its
        // generation: the stale file stays on disk and the target
        // is poisoned.
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o500)).expect("block writes");
        if std::fs::write(target_path.join("probe"), b"x").is_ok() {
            // Writes still succeed (for example as root): nothing to prove.
            let _ = std::fs::remove_file(target_path.join("probe"));
            std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o700)).expect("restore writes");
            return;
        }
        let failed = tuliprox_repository::publish_target_music_tracks(&target_path, &["tr-new".to_string()]).await;
        assert!(failed.is_err(), "the publication fails and poisons the target");

        // The read that started before the failure now finishes
        // with the stale ids. Acceptance must refuse them instead
        // of serving or caching them.
        let stale_read = Arc::new(TargetMusicSet::new(["tr-old".to_string()]));
        let accepted =
            catalogs.accept_load("music-target", generation, tracks_key(dir.path()), stale_read, &target_path, true);
        assert!(accepted.is_none(), "a read finished after the failed publication is not served");
        assert_eq!(catalogs.cached_targets(), 0, "the refused read installs nothing");
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 0, "the poisoned target serves empty");

        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o700)).expect("restore writes");
        tuliprox_repository::publish_target_music_tracks(&target_path, &["tr-new".to_string()])
            .await
            .expect("the next write succeeds");
        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-new"));
        assert!(!set.contains("tr-old"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_done_while_marked_is_not_cached_after_the_mark_clears() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = test_config(dir.path());
        let catalogs = MusicTargetCatalogs::new();
        save_ids(dir.path(), &["tr-old"]).await;
        let target_path = target_dir(dir.path());

        // The in-flight read captures its generation while no
        // failure mark stands.
        let (generation, _) = catalogs.capture_generation("music-target", tracks_key(dir.path()).as_ref());

        // The publication fails while the read runs, so the read
        // completes as a marked read (an empty set), not as a clean
        // missing file. The next successful write clears the mark
        // and publishes the new ids at the same file stamp length.
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o500)).expect("block writes");
        if std::fs::write(target_path.join("probe"), b"x").is_ok() {
            let _ = std::fs::remove_file(target_path.join("probe"));
            std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o700)).expect("restore writes");
            return;
        }
        let failed = tuliprox_repository::publish_target_music_tracks(&target_path, &["tr-new".to_string()]).await;
        assert!(failed.is_err(), "the publication fails and poisons the target");
        std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o700)).expect("restore writes");
        tuliprox_repository::publish_target_music_tracks(&target_path, &["tr-new".to_string()])
            .await
            .expect("the next write succeeds and clears the mark");

        // Acceptance of the marked read must refuse it, even though
        // the mark no longer stands when it finishes.
        let marked_read = Arc::new(TargetMusicSet::empty_stamped(1));
        let accepted =
            catalogs.accept_load("music-target", generation, tracks_key(dir.path()), marked_read, &target_path, false);
        assert!(accepted.is_none(), "a read done while marked is not served");
        assert_eq!(catalogs.cached_targets(), 0, "a read done while marked is not cached");

        let set = catalogs.get(&config, "music-target").await;
        assert_eq!(set.len(), 1);
        assert!(set.contains("tr-new"), "the next read loads the clean file instead of a cached marked read");
        assert!(!set.contains("tr-old"));
    }
}
