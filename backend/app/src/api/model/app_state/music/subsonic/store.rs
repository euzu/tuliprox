use super::{
    db::{is_corruption_error, load_user_db},
    disk_listing::{DiskHeaderCache, DiskListingCache},
    flush::{commit_version, FlushSnapshot, PendingDirSyncs},
    lock, now_ms,
    records::{recent_records_index, record_value, StateKey},
    state_stem, NowPlayingEntry, PendingLastFmAuth, ScrobbleHook, UserStateData, UserStateError, WebPlaybackAttempt,
    IDLE_SWEEP_INTERVAL, IDLE_UNLOAD_AFTER,
};
#[cfg(test)]
use super::{disk_listing::TestDiskListing, TestGatePoint, TestLoadHold};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use tuliprox_core::utils::KeyedLocks;

pub(super) struct UserEntry {
    pub(super) data: Mutex<UserStateData>,
    pub(super) loaded: AtomicBool,
    /// Set while this load cycle has a database file on disk:
    /// the load found one, or a persist wrote one. Cleared when
    /// the state unloads. A later flush that finds the file gone
    /// writes the complete state instead of one incremental
    /// batch into a fresh empty database, and a state without a
    /// file never gets one created by an empty flush.
    pub(super) has_disk_file: AtomicBool,
    /// The (rollover generation, version) pair last written to disk.
    /// A version counts as persisted only in its own generation.
    pub(super) persisted: Mutex<(u64, u64)>,
    /// Set when a commit error leaves it unknown whether the batch
    /// landed on disk. The next flush re-reads the database and
    /// diffs against what is really stored instead of trusting the
    /// record keys this entry tracked.
    pub(super) baseline_unknown: AtomicBool,
    /// Bumped when the version wraps past `u64::MAX`. A flush snapshot
    /// from before the wrap must never mark the new version persisted.
    pub(super) rollover_generation: AtomicU64,
    pub(super) flush_generation: AtomicU64,
    /// Set when the key left the configured accounts. A delayed
    /// flush of such an entry must never recreate its file.
    pub(super) retired: AtomicBool,
    /// Last read or update access, on the Tokio clock so tests
    /// can pause it. The idle sweep unloads the resident state
    /// once this passes the idle bound.
    pub(super) last_access: Mutex<tokio::time::Instant>,
    /// The write gate of the entry key. The store keeps one gate per
    /// key across retire and reactivation, so a reactivated entry
    /// waits for a retired writer of the same key.
    pub(super) write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes capture with its write, so two flushes of one
    /// version cannot take the pending keys apart.
    pub(super) capture_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    pub(super) test_flush_hold: Mutex<Option<Arc<TestLoadHold>>>,
    #[cfg(test)]
    pub(super) test_fail_after_write: AtomicBool,
    #[cfg(test)]
    pub(super) test_fail_dir_sync: AtomicBool,
}

impl UserEntry {
    pub(super) fn new(write_lock: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            data: Mutex::new(UserStateData::default()),
            loaded: AtomicBool::new(false),
            has_disk_file: AtomicBool::new(false),
            persisted: Mutex::new((0, 0)),
            baseline_unknown: AtomicBool::new(false),
            rollover_generation: AtomicU64::new(0),
            flush_generation: AtomicU64::new(0),
            retired: AtomicBool::new(false),
            last_access: Mutex::new(tokio::time::Instant::now()),
            write_lock,
            capture_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_flush_hold: Mutex::new(None),
            #[cfg(test)]
            test_fail_after_write: AtomicBool::new(false),
            #[cfg(test)]
            test_fail_dir_sync: AtomicBool::new(false),
        }
    }

    /// Marks one read or update access at the entry point, so a
    /// state in active use never reads idle at the sweep recheck.
    pub(super) fn touch_access(&self) { *lock(&self.last_access) = tokio::time::Instant::now(); }

    pub(super) fn last_access_at(&self) -> tokio::time::Instant { *lock(&self.last_access) }

    pub(super) fn persisted_marker(&self) -> (u64, u64) { *lock(&self.persisted) }

    /// Advances the persisted marker. The marker only moves
    /// forward within its generation, so a flush that resumes
    /// after a cancelled dispatch cannot move the version a newer
    /// flush already persisted backwards.
    pub(super) fn mark_persisted(&self, generation: u64, version: u64) {
        let mut persisted = lock(&self.persisted);
        if generation > persisted.0 || (generation == persisted.0 && version > persisted.1) {
            *persisted = (generation, version);
        }
    }

    pub(super) fn baseline_is_unknown(&self) -> bool { self.baseline_unknown.load(Ordering::SeqCst) }

    pub(super) fn mark_baseline_unknown(&self) { self.baseline_unknown.store(true, Ordering::SeqCst); }

    pub(super) fn clear_baseline_unknown(&self) { self.baseline_unknown.store(false, Ordering::SeqCst); }

    /// Puts record keys a failed or skipped write took back into
    /// the pending sets. A key a newer commit already tracked in
    /// the other set keeps the newer tracking.
    pub(super) fn restore_dirty(&self, dirty: &BTreeSet<StateKey>, removed: &BTreeSet<StateKey>) {
        let mut data = lock(&self.data);
        for key in removed {
            if !data.dirty_records.contains(key) {
                data.mark_removed(key.clone());
            }
        }
        for key in dirty {
            if !data.removed_records.contains(key) {
                data.dirty_records.insert(key.clone());
            }
        }
    }

    /// Takes the pending record keys of the live state and builds
    /// only their records, so a flush writes the tracked records
    /// and nothing else. Keys a commit tracks while the write runs
    /// stay pending for the next flush.
    pub(super) fn capture(&self, username: &str) -> FlushSnapshot {
        let generation = self.rollover_generation.load(Ordering::SeqCst);
        let mut data = lock(&self.data);
        let version = data.version;
        let dirty = std::mem::take(&mut data.dirty_records);
        let removed = std::mem::take(&mut data.removed_records);
        let recent_records = recent_records_index(&data, &dirty);
        let mut upserts = Vec::new();
        let mut deletes = Vec::new();
        for key in &removed {
            deletes.push(key.clone());
        }
        for key in &dirty {
            match record_value(&data, key, username, recent_records.as_ref()) {
                Some(record) => upserts.push((key.clone(), record)),
                None => deletes.push(key.clone()),
            }
        }
        FlushSnapshot { generation, version, upserts, deletes, dirty_keys: dirty, removed_keys: removed }
    }
}

/// The configured accounts of this store, by music state key and
/// by username. `loaded` stays false until the first authoritative
/// account list arrives; state access and the disk listings fail
/// closed while it is false. A key that more than one account maps
/// to stays in `blocked` and serves no account, so colliding
/// accounts never share one state. Accounts without a music id have
/// no key and appear in neither map. `by_handle` maps the public
/// subject handle of a key to the key and is built in the same
/// write as `by_key`, so the two lookups never disagree.
#[derive(Default)]
pub(super) struct MusicAccounts {
    pub(super) loaded: bool,
    pub(super) by_key: HashMap<String, String>,
    pub(super) by_username: HashMap<String, String>,
    pub(super) by_handle: HashMap<String, String>,
    pub(super) blocked: HashMap<String, Vec<String>>,
}

/// The per-user state store behind `AppState`. The store is bound to
/// the storage directory it was created with: every load and write
/// stays in that directory, even when a reload points the config at a
/// new one. Cached state moving to the new directory needs a restart.
pub struct SubsonicUserState {
    pub(super) storage_dir: PathBuf,
    /// State entries by effective state key.
    pub(super) users: Mutex<HashMap<String, Arc<UserEntry>>>,
    /// Entries of the keys the latest sync removed, kept until an
    /// explicit account delete consumed them, so the delete can wait
    /// for their write lock before it unlinks the state files.
    pub(super) retired_entries: Mutex<HashMap<String, Arc<UserEntry>>>,
    /// One write gate per key for the life of the store. Entries
    /// come and go across retire and reactivation; the gate stays,
    /// so a load of a reactivated key waits for a writer admitted
    /// under the retired entry, exactly like the delete does. A
    /// different key has its own gate and loads independently.
    pub(super) write_locks: KeyedLocks<String>,
    /// Directory syncs a failed publication left unacknowledged,
    /// keyed by target path. Store level, so replacing a user
    /// entry on reload keeps the obligation.
    pub(super) pending_dir_syncs: Arc<PendingDirSyncs>,
    /// The configured accounts, synced from the published api-proxy
    /// config at startup and after every accounts reload or change.
    pub(super) accounts: Mutex<MusicAccounts>,
    pub(super) now_playing: Mutex<Vec<NowPlayingEntry>>,
    /// Next now playing report sequence. Zero stays unused.
    pub(super) now_playing_reports: AtomicU64,
    /// Arrival times of admitted Web UI play reports per key.
    pub(super) web_reports: Mutex<HashMap<String, VecDeque<std::time::Instant>>>,
    /// Live Web UI playback attempts per key, oldest first.
    pub(super) web_playbacks: Mutex<HashMap<String, Vec<WebPlaybackAttempt>>>,
    /// Next Web playback claim token. Zero stays unused, so an
    /// unclaimed attempt never matches a release or confirm.
    pub(super) web_claims: AtomicU64,
    pub(super) scrobble_hook: Mutex<Option<Arc<dyn ScrobbleHook>>>,
    pub(super) lastfm_pending: Mutex<HashMap<String, PendingLastFmAuth>>,
    pub(super) shutdown: Option<CancellationToken>,
    /// Playlist headers of unloaded user files, keyed by path and
    /// validated by mtime plus length. Bounded by file count; see
    /// `DiskHeaderCache`.
    pub(super) disk_cache: Arc<Mutex<DiskHeaderCache>>,
    pub(super) disk_listing_cache: Arc<DiskListingCache>,
    pub(super) disk_listing_generation: Arc<AtomicU64>,
    pub(super) disk_reads: AtomicU64,
    /// Incarnation id per effective key. Ids come from one store-wide
    /// counter, so a recreated account never reuses an older id, not
    /// even under a different key.
    pub(super) epochs: Mutex<HashMap<String, u64>>,
    pub(super) incarnations: AtomicU64,
    pub(super) lastfm_attempts: AtomicU64,
    #[cfg(test)]
    pub(super) test_load_hold: Mutex<Option<Arc<TestLoadHold>>>,
    #[cfg(test)]
    pub(super) test_disk_listing: TestDiskListing,
}

impl SubsonicUserState {
    /// A store over files below the directory the provider returns at
    /// creation time. Later answers of the provider do not move it.
    pub fn new(storage_dir: impl Fn() -> PathBuf + Send + Sync + 'static) -> Self { Self::open(storage_dir(), None) }

    /// A store bound to the storage directory of the config at
    /// creation time. It flushes pending writes when `shutdown` cancels.
    /// When the config already carries published accounts, the store
    /// syncs them at once; otherwise the first sync marks the account
    /// list as loaded.
    pub fn for_app_config(app_config: &Arc<crate::model::AppConfig>, shutdown: Option<CancellationToken>) -> Arc<Self> {
        let store = Arc::new(Self::open(app_config.resolve_storage_dir(), shutdown));
        store.sync_from_config(app_config);
        store.spawn_idle_sweep();
        store
    }

    /// Starts the one idle sweep task of this store. It unloads
    /// states idle past the bound and prunes empty Web evidence
    /// shells, until the shutdown token cancels.
    pub(super) fn spawn_idle_sweep(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let store = Arc::clone(self);
        let shutdown = self.shutdown.clone();
        handle.spawn(async move {
            let mut interval = tokio::time::interval(IDLE_SWEEP_INTERVAL);
            // The first tick completes at once; the sweep starts
            // with the first real interval.
            interval.tick().await;
            loop {
                let cancelled = async {
                    match &shutdown {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    () = cancelled => break,
                    _ = interval.tick() => store.unload_idle_entries().await,
                }
            }
        });
    }

    /// One idle sweep: prune empty Web report deques and playback
    /// vectors, then unload every state idle past the bound.
    pub(crate) async fn unload_idle_entries(&self) {
        lock(&self.web_reports).retain(|_, reports| !reports.is_empty());
        lock(&self.web_playbacks).retain(|_, attempts| !attempts.is_empty());
        let entries: Vec<(String, Arc<UserEntry>)> =
            lock(&self.users).iter().map(|(key, entry)| (key.clone(), Arc::clone(entry))).collect();
        for (key, entry) in entries {
            self.unload_entry(&key, &entry).await;
        }
    }

    /// Unloads one idle state. Dirty records flush through the
    /// existing persist path first, fenced on the epoch captured
    /// here. The drop then runs under the capture lock and the
    /// write gate, in the flush path's lock order, and rechecks
    /// configured, epoch, retirement, idleness, the baseline, a
    /// pending directory sync and the dirty sets under the data
    /// lock: a writer that committed
    /// meanwhile refreshed the access time, so the state stays
    /// loaded, and an unknown baseline keeps the only copy that
    /// can still reconcile against disk. A writer that passed its
    /// load before the drop reads `loaded` false under the data
    /// lock and fences like a retired entry; a writer still
    /// waiting in its load takes the gate after the drop and
    /// reloads the flushed state. The drop evicts the user file
    /// from the disk header cache and invalidates the listing.
    async fn unload_entry(&self, key: &str, entry: &Arc<UserEntry>) {
        if entry.retired.load(Ordering::SeqCst)
            || !entry.loaded.load(Ordering::SeqCst)
            || !self.is_configured(key)
            || entry.last_access_at().elapsed() < IDLE_UNLOAD_AFTER
        {
            return;
        }
        let epoch = self.epoch(key);
        let dirty = {
            let data = lock(&entry.data);
            !data.dirty_records.is_empty() || !data.removed_records.is_empty()
        };
        let pending_sync = self.pending_dir_syncs.is_pending(&self.user_path(key));
        if dirty || pending_sync || entry.baseline_is_unknown() {
            if let Err(err) = self.flush_user_entry(entry, key, Some(epoch)).await {
                if !matches!(err, UserStateError::Retired | UserStateError::Stale) {
                    log::warn!("Subsonic user state unload for {key} keeps the state loaded: flush failed: {err}");
                }
                return;
            }
        }
        let _capture_guard = entry.capture_lock.lock().await;
        let _gate = entry.write_lock.lock().await;
        let mut data = lock(&entry.data);
        let idle = entry.last_access_at().elapsed() >= IDLE_UNLOAD_AFTER;
        if !entry.loaded.load(Ordering::SeqCst)
            || entry.retired.load(Ordering::SeqCst)
            || !self.is_configured(key)
            || self.epoch(key) != epoch
            || !idle
            || entry.baseline_is_unknown()
            || self.pending_dir_syncs.is_pending(&self.user_path(key))
            || !data.dirty_records.is_empty()
            || !data.removed_records.is_empty()
        {
            return;
        }
        // The drop resets the bookkeeping of the loaded copy: the
        // persisted marker, the database file flag and the
        // baseline belong to the next load, and the rollover and
        // flush generations fence stale snapshots and debounced
        // flushes. Retirement, the access time and the per-key
        // locks keep their identity across load cycles.
        entry.flush_generation.fetch_add(1, Ordering::SeqCst);
        entry.has_disk_file.store(false, Ordering::SeqCst);
        entry.clear_baseline_unknown();
        let generation = entry.rollover_generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        entry.mark_persisted(generation, 0);
        entry.loaded.store(false, Ordering::SeqCst);
        *data = UserStateData::default();
        drop(data);
        lock(&self.disk_cache).remove(&self.user_path(key));
        self.invalidate_disk_listing();
    }

    pub(super) fn open(storage_dir: PathBuf, shutdown: Option<CancellationToken>) -> Self {
        Self {
            storage_dir,
            users: Mutex::new(HashMap::new()),
            retired_entries: Mutex::new(HashMap::new()),
            write_locks: KeyedLocks::new(),
            pending_dir_syncs: Arc::new(PendingDirSyncs::default()),
            accounts: Mutex::new(MusicAccounts::default()),
            now_playing: Mutex::new(Vec::new()),
            now_playing_reports: AtomicU64::new(0),
            web_reports: Mutex::new(HashMap::new()),
            web_playbacks: Mutex::new(HashMap::new()),
            web_claims: AtomicU64::new(0),
            scrobble_hook: Mutex::new(None),
            lastfm_pending: Mutex::new(HashMap::new()),
            shutdown,
            disk_cache: Arc::new(Mutex::new(DiskHeaderCache::default())),
            disk_listing_cache: Arc::new(Mutex::new(None)),
            disk_listing_generation: Arc::new(AtomicU64::new(0)),
            disk_reads: AtomicU64::new(0),
            epochs: Mutex::new(HashMap::new()),
            incarnations: AtomicU64::new(0),
            lastfm_attempts: AtomicU64::new(u64::try_from(now_ms()).unwrap_or(0)),
            #[cfg(test)]
            test_load_hold: Mutex::new(None),
            #[cfg(test)]
            test_disk_listing: Mutex::new(None),
        }
    }

    /// Drops the mapped entry when it is still the entry a removal
    /// ran on. A successor entry stays untouched.
    pub(super) fn drop_deleted_entry(&self, key: &str, entry: Option<&Arc<UserEntry>>) {
        let Some(entry) = entry else { return };
        let mut users = lock(&self.users);
        if users.get(key).is_some_and(|current| Arc::ptr_eq(current, entry)) {
            users.remove(key);
        }
    }

    /// Arms one test hold: from now on, calls of `key` park at
    /// `point` until the returned hold releases them. Test builds only.
    #[cfg(test)]
    pub fn arm_test_hold(&self, key: &str, point: TestGatePoint) -> Arc<TestLoadHold> {
        let (released, _) = tokio::sync::watch::channel(false);
        let hold = Arc::new(TestLoadHold { key: key.to_string(), point, entered: AtomicU64::new(0), released });
        *lock(&self.test_load_hold) = Some(Arc::clone(&hold));
        if matches!(
            point,
            TestGatePoint::BeforeAtomicWrite | TestGatePoint::DuringAtomicWrite | TestGatePoint::BeforeRetryReconcile
        ) {
            if let Some(entry) = lock(&self.users).get(key).cloned() {
                *lock(&entry.test_flush_hold) = Some(Arc::clone(&hold));
            }
        }
        hold
    }

    /// Makes directory syncs of `key` fail or succeed again.
    /// Test builds only.
    #[cfg(test)]
    pub fn set_test_fail_dir_sync(&self, key: &str, fail: bool) {
        self.entry_for(key).test_fail_dir_sync.store(fail, Ordering::SeqCst);
    }

    /// Parks the caller at an armed test gate for this key and
    /// point. Without an armed hold this returns at once.
    #[cfg(test)]
    pub(crate) async fn test_gate(&self, key: &str, point: TestGatePoint) {
        let hold = {
            let armed = lock(&self.test_load_hold);
            armed.as_ref().filter(|hold| hold.key == key && hold.point == point).map(Arc::clone)
        };
        let Some(hold) = hold else { return };
        hold.entered.fetch_add(1, Ordering::SeqCst);
        let mut released = hold.released.subscribe();
        let _ = released.wait_for(|value| *value).await;
    }

    /// The write gate of one key, created on first sight. The
    /// entry keeps its `Arc`, so the gate stays the same across
    /// retire and reactivation while the entry lives.
    fn write_lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> { self.write_locks.lock_for(key) }

    pub(super) fn entry_for(&self, key: &str) -> Arc<UserEntry> {
        let write_lock = self.write_lock_for(key);
        let mut users = lock(&self.users);
        let entry =
            users.entry(key.to_string()).or_insert_with(|| Arc::new(UserEntry::new(Arc::clone(&write_lock)))).clone();
        #[cfg(test)]
        {
            let armed = lock(&self.test_load_hold);
            if armed.as_ref().is_some_and(|hold| {
                hold.key == key
                    && matches!(hold.point, TestGatePoint::BeforeAtomicWrite | TestGatePoint::DuringAtomicWrite)
            }) {
                *lock(&entry.test_flush_hold) = armed.clone();
            }
        }
        entry
    }

    /// The entry of one key, unless the key belongs to no configured
    /// account. The configured check runs before the entry lookup,
    /// so querying an unconfigured key never inserts an unloaded
    /// entry that no later sync removes again.
    pub(super) fn entry_for_active(&self, key: &str) -> Result<Arc<UserEntry>, UserStateError> {
        if !self.is_configured(key) {
            return Err(UserStateError::Retired);
        }
        let entry = self.entry_for(key);
        if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) {
            // Removed while the entry was looked up. Drop a fresh
            // entry that never loaded; a loaded or retired entry
            // stays for the sync that owns its removal.
            if !entry.loaded.load(Ordering::SeqCst) && !entry.retired.load(Ordering::SeqCst) {
                self.drop_deleted_entry(key, Some(&entry));
            }
            return Err(UserStateError::Retired);
        }
        Ok(entry)
    }

    /// The current usernames of the configured keys with state
    /// loaded or created so far, sorted.
    pub fn usernames(&self) -> Vec<String> {
        let accounts = lock(&self.accounts);
        let by_key: HashMap<String, String> = accounts.by_key.clone();
        let blocked = accounts.blocked.clone();
        drop(accounts);
        let mut names: Vec<String> = lock(&self.users)
            .keys()
            .filter(|key| !blocked.contains_key(*key))
            .filter_map(|key| by_key.get(key).cloned())
            .collect();
        names.sort();
        names
    }

    pub(super) fn user_path(&self, key: &str) -> PathBuf {
        self.storage_dir.join("subsonic").join("users").join(format!("{}.db", state_stem(key)))
    }

    /// Loads the state file of one user once. A missing file loads as
    /// empty. A file that does not decode moves aside first, so the
    /// next flush cannot overwrite it with an empty state. Any other
    /// read error keeps the entry not loaded and fails the caller
    /// instead, so nothing overwrites the file either.
    pub(super) async fn ensure_loaded(&self, entry: &Arc<UserEntry>, key: &str) -> Result<(), UserStateError> {
        if entry.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::Load).await;
        let _guard = entry.write_lock.lock().await;
        if entry.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) {
            return Err(UserStateError::Retired);
        }
        let path = self.user_path(key);
        // A directory at the file place is an operator error, not a
        // corrupt database: fail without touching it.
        if tokio::fs::metadata(&path).await.is_ok_and(|metadata| metadata.is_dir()) {
            return Err(UserStateError::Io(format!("user state {} is a directory", path.display())));
        }
        // Opening the database, replaying its log and reading its
        // records block on disk, so they run on the blocking pool
        // instead of the async executor. The write gate stays held
        // across the load, so a reactivated key still waits for a
        // retired writer of the same key.
        let load_path = path.clone();
        let loaded = match tokio::task::spawn_blocking(move || load_user_db(&load_path)).await {
            Ok(loaded) => loaded,
            Err(err) => {
                return Err(UserStateError::Io(format!("user state {} could not be loaded: {err}", path.display())));
            }
        };
        match loaded {
            Ok(Some(mut data)) => {
                let generation = entry.rollover_generation.load(Ordering::SeqCst);
                entry.has_disk_file.store(true, Ordering::SeqCst);
                entry.mark_persisted(generation, data.version);
                if let Some(username) = self.username_for_key(key) {
                    data.username = username;
                }
                *lock(&entry.data) = data;
            }
            Ok(None) => {}
            Err(err) => {
                // Only a confirmed decode failure of the main file
                // quarantines it. A WAL recovery failure and every
                // other I/O error keep the entry unloaded so the
                // next call retries against the untouched database.
                if tuliprox_repository::is_wal_recovery_error(&err) || !is_corruption_error(&err) {
                    return Err(UserStateError::Io(format!(
                        "user state {} could not be loaded: {err}",
                        path.display()
                    )));
                }
                let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs());
                let mut corrupt_name = path.clone().into_os_string();
                corrupt_name.push(format!(".corrupt-{secs}"));
                let corrupt = PathBuf::from(corrupt_name);
                match tokio::fs::rename(&path, &corrupt).await {
                    Ok(()) => {
                        // The log and index sidecars belong to the
                        // corrupt database; keep none of them beside
                        // the fresh file the next flush creates.
                        for sidecar in [
                            tuliprox_repository::wal_path(&path),
                            tuliprox_repository::wal_temporary_path(&path),
                            tuliprox_repository::get_file_path_for_db_index(&path),
                        ] {
                            let _ = tokio::fs::remove_file(&sidecar).await;
                        }
                        lock(&self.disk_cache).remove(&path);
                        log::warn!(
                            "Subsonic user state {} is unreadable: {err}. Moved to {}. Starting empty.",
                            path.display(),
                            corrupt.display()
                        );
                    }
                    // The corrupt file stays in place, so the entry
                    // must stay unloaded: a later commit writing an
                    // empty state over it would destroy the evidence.
                    Err(rename_err) => {
                        return Err(UserStateError::Io(format!(
                            "user state {} is unreadable ({err}) and could not be moved aside: {rename_err}",
                            path.display()
                        )));
                    }
                }
            }
        }
        entry.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Reads the state of one key through a synchronous closure. The
    /// closure runs under the per-key lock and must not await.
    pub async fn read<T>(&self, key: &str, apply: impl FnOnce(&UserStateData) -> T) -> Result<T, UserStateError> {
        let entry = self.entry_for_active(key)?;
        entry.touch_access();
        self.ensure_loaded(&entry, key).await?;
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::BeforeDataLock).await;
        let data = lock(&entry.data);
        if entry.retired.load(Ordering::SeqCst) || !entry.loaded.load(Ordering::SeqCst) || !self.is_configured(key) {
            return Err(UserStateError::Retired);
        }
        Ok(apply(&data))
    }

    /// Reads the state of one key only when its incarnation epoch
    /// still equals `epoch`. The check runs inside the same critical
    /// section as the read, so credentials never cross a recreation.
    /// A mismatched epoch answers `Ok(None)`.
    pub async fn read_if_epoch<T>(
        &self,
        key: &str,
        epoch: u64,
        apply: impl FnOnce(&UserStateData) -> T,
    ) -> Result<Option<T>, UserStateError> {
        let entry = self.entry_for_active(key)?;
        entry.touch_access();
        self.ensure_loaded(&entry, key).await?;
        let data = lock(&entry.data);
        if entry.retired.load(Ordering::SeqCst)
            || !entry.loaded.load(Ordering::SeqCst)
            || !self.is_configured(key)
            || self.epoch(key) != epoch
        {
            return Ok(None);
        }
        Ok(Some(apply(&data)))
    }

    /// Whether the state of one key is loaded in memory. Callers
    /// treat a loaded state as authoritative over any disk copy.
    pub fn is_loaded(&self, key: &str) -> bool {
        let entry = lock(&self.users).get(key).cloned();
        entry.is_some_and(|entry| entry.loaded.load(Ordering::SeqCst) && !entry.retired.load(Ordering::SeqCst))
            && self.is_configured(key)
    }

    /// Commits one read-modify-write of a user state. The closure runs
    /// as one critical section under the per-user lock and must not
    /// await; it validates before it mutates, so an error leaves the
    /// state unchanged. A successful commit bumps the version and
    /// schedules a debounced flush.
    ///
    /// # Errors
    /// Returns the error the closure returned, unchanged.
    pub async fn update<T>(
        &self,
        key: &str,
        apply: impl FnOnce(&mut UserStateData) -> Result<T, UserStateError>,
    ) -> Result<T, UserStateError> {
        let entry = self.entry_for_active(key)?;
        entry.touch_access();
        self.ensure_loaded(&entry, key).await?;
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::BeforeDataLock).await;
        let result = {
            let mut data = lock(&entry.data);
            if entry.retired.load(Ordering::SeqCst) || !entry.loaded.load(Ordering::SeqCst) || !self.is_configured(key)
            {
                Err(UserStateError::Retired)
            } else {
                let result = apply(&mut data);
                if result.is_ok() {
                    commit_version(&mut data, &entry);
                }
                result
            }
        };
        if result.is_ok() {
            self.schedule_flush(&entry, key);
        }
        result
    }

    /// Commits one read-modify-write only when the incarnation epoch
    /// of the user still equals `epoch`. The epoch check runs inside
    /// the same critical section as the commit, so work captured
    /// before a delete cannot land on a recreated user.
    pub async fn update_if_epoch<T>(
        &self,
        key: &str,
        epoch: u64,
        apply: impl FnOnce(&mut UserStateData) -> Result<T, UserStateError>,
    ) -> Result<T, UserStateError> {
        let entry = self.entry_for_active(key)?;
        entry.touch_access();
        self.ensure_loaded(&entry, key).await?;
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::BeforeCommit).await;
        let result = {
            let mut data = lock(&entry.data);
            if entry.retired.load(Ordering::SeqCst)
                || !entry.loaded.load(Ordering::SeqCst)
                || !self.is_configured(key)
                || self.epoch(key) != epoch
            {
                Err(UserStateError::Stale)
            } else {
                let result = apply(&mut data);
                if result.is_ok() {
                    commit_version(&mut data, &entry);
                }
                result
            }
        };
        if result.is_ok() {
            self.schedule_flush(&entry, key);
        }
        result
    }

    /// Test only clone of the state of one key, empty when nothing
    /// is stored. Production reads project only the answer they need.
    #[cfg(test)]
    pub async fn snapshot(&self, key: &str) -> Result<UserStateData, UserStateError> {
        self.read(key, Clone::clone).await
    }
}
