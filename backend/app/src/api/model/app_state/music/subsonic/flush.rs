#[cfg(not(test))]
use super::db::write_user_diff;
#[cfg(test)]
use super::db::write_user_diff_inner;
#[cfg(test)]
use super::TestGatePoint;
use super::{
    db::{creation_sync_targets, load_user_db},
    lock,
    records::{diff_records, StateKey, StateRecord, KIND_META},
    state_stem,
    store::UserEntry,
    SubsonicUserState, UserStateData, UserStateError, FLUSH_DELAY,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

/// Chain syncs a failed publication left unacknowledged, one
/// flag per database path at store level. The flag outlives a
/// user entry, so a reload that replaces the entry cannot drop
/// it. Each mark bumps the obligation generation of its path,
/// so a retry clears only the generation it started with and
/// never a newer publication's flag. The flag clears only
/// after the whole chain synced once, or when a delete
/// confirms the database is gone.
#[derive(Default)]
pub(super) struct PendingDirSyncs {
    /// Database paths whose chain sync is still pending, with
    /// the generation of their latest failed publication.
    pending: Mutex<BTreeMap<PathBuf, u64>>,
    /// Source of obligation generations, bumped on every mark.
    next_generation: AtomicU64,
    /// Whether the storage parent sync denial already warned.
    storage_parent_sync_warned: AtomicBool,
    /// Writers `persist_snapshot` admitted and has not finished,
    /// per state key. The shutdown flush waits only for writers
    /// of keys that stay configured.
    writers: Mutex<HashMap<String, u64>>,
    writers_changed: tokio::sync::Notify,
}

/// One admitted writer. Dropping the last clone decrements the
/// writer count of its key and wakes a waiting shutdown flush.
/// The blocking write holds a clone, so an aborted flush future
/// does not release the count while its write still runs.
pub(super) struct AdmittedWriter {
    pending: Arc<PendingDirSyncs>,
    key: String,
}

impl Drop for AdmittedWriter {
    fn drop(&mut self) {
        let mut writers = lock(&self.pending.writers);
        if let Some(count) = writers.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                writers.remove(&self.key);
            }
        }
        drop(writers);
        self.pending.writers_changed.notify_waiters();
    }
}

impl PendingDirSyncs {
    /// Marks the chain sync of one database as pending and
    /// answers the new obligation generation.
    pub(super) fn mark_pending(&self, database: &Path) -> u64 {
        let generation = loop {
            let generation = self.next_generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if generation != 0 {
                break generation;
            }
        };
        lock(&self.pending).insert(database.to_path_buf(), generation);
        generation
    }

    /// Whether the chain sync of one database is pending.
    pub(super) fn is_pending(&self, database: &Path) -> bool { lock(&self.pending).contains_key(database) }

    /// The current obligation generation of one database, or
    /// `None` when no chain sync is pending for it.
    pub(super) fn pending_generation(&self, database: &Path) -> Option<u64> {
        lock(&self.pending).get(database).copied()
    }

    /// Clears the pending flag of one database, but only when
    /// it still carries `generation`; a newer mark keeps its flag.
    pub(super) fn clear_pending_if_generation(&self, database: &Path, generation: Option<u64>) {
        let mut pending = lock(&self.pending);
        if pending.get(database).copied() == generation {
            pending.remove(database);
        }
    }

    /// Clears the pending flag of one database unconditionally.
    /// Only a delete that confirmed the database gone calls it.
    pub(super) fn forget(&self, database: &Path) { lock(&self.pending).remove(database); }

    /// Admits one writer for `key` until the returned token drops.
    pub(super) fn admit_writer(self: &Arc<Self>, key: &str) -> Arc<AdmittedWriter> {
        *lock(&self.writers).entry(key.to_string()).or_insert(0) += 1;
        Arc::new(AdmittedWriter { pending: Arc::clone(self), key: key.to_string() })
    }

    /// Admitted writers of the given keys.
    pub(super) fn writer_count_for(&self, keys: &[String]) -> u64 {
        let writers = lock(&self.writers);
        keys.iter().map(|key| writers.get(key).copied().unwrap_or(0)).sum()
    }

    /// Waits until no admitted writer of `keys` runs. The caller
    /// bounds the wait with the shutdown deadline.
    pub(super) async fn wait_for_no_writers_for(&self, keys: &[String]) {
        loop {
            let notified = self.writers_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.writer_count_for(keys) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Syncs the bounded chain of `database`, from the storage
    /// directory down. Any failure sets the pending flag under
    /// a new generation and returns the error; a complete pass
    /// clears the flag only when it still carries the
    /// generation this pass started with (`expected` when the
    /// caller captured one, else the generation at entry), so
    /// a retry always syncs the full bounded chain again and
    /// never clears a newer publication's flag. Syncing the
    /// storage directory's entry in its parent is best effort:
    /// a `PermissionDenied` there warns once and the pass
    /// continues, because the operator provisioned that parent.
    pub(super) fn sync_chain(
        &self,
        database: &Path,
        storage_dir: &Path,
        sync_dir: &dyn Fn(&Path) -> io::Result<()>,
        expected_generation: Option<u64>,
    ) -> io::Result<()> {
        let started_generation = expected_generation.or_else(|| self.pending_generation(database));
        for target in creation_sync_targets(database, storage_dir) {
            match sync_dir(&target) {
                Ok(()) => {}
                Err(error) if target.as_path() == storage_dir && error.kind() == io::ErrorKind::PermissionDenied => {
                    if !self.storage_parent_sync_warned.swap(true, Ordering::SeqCst) {
                        log::warn!(
                            "could not sync the parent directory of the storage directory {}: {error}; \
                             continuing without it",
                            storage_dir.display()
                        );
                    }
                }
                Err(error) => {
                    self.mark_pending(database);
                    return Err(error);
                }
            }
        }
        self.clear_pending_if_generation(database, started_generation);
        Ok(())
    }
}

/// One captured batch to write to disk. The rollover generation is
/// part of the capture, so a snapshot taken before a version rollover
/// cannot claim the restarted version as persisted afterwards. The
/// taken key sets go back into the live state when the write does
/// not land.
pub(super) struct FlushSnapshot {
    pub(super) generation: u64,
    pub(super) version: u64,
    pub(super) upserts: Vec<(StateKey, StateRecord)>,
    pub(super) deletes: Vec<StateKey>,
    pub(super) dirty_keys: BTreeSet<StateKey>,
    pub(super) removed_keys: BTreeSet<StateKey>,
}

impl SubsonicUserState {
    /// Writes the current state of one user to its file at once,
    /// skipping the write when the persisted version is not older.
    /// Pending directory syncs retry first, without loading the
    /// database, so an unreadable file cannot block them.
    /// A snapshot that goes stale from a rollover while waiting for
    /// the write lock is recaptured and retried, up to three
    /// attempts, unless a newer snapshot is already persisted.
    pub async fn flush_user(&self, key: &str) -> Result<(), UserStateError> {
        let entry = self.entry_for_active(key)?;
        self.flush_user_entry(&entry, key, None).await
    }

    /// Writes the current state of one user only when its
    /// incarnation epoch still equals `epoch`. A key removed
    /// and re-added under the same music id owns a new epoch,
    /// so a flush bound to the commit of its predecessor
    /// answers `Stale` instead of flushing and certifying the
    /// successor entry. Credential changes flush through here
    /// so their acknowledgment names the entry that committed.
    pub async fn flush_user_if_epoch(&self, key: &str, epoch: u64) -> Result<(), UserStateError> {
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::BeforeFlush).await;
        let entry = self.entry_for_active(key)?;
        if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) || self.epoch(key) != epoch {
            return Err(UserStateError::Stale);
        }
        self.flush_user_entry(&entry, key, Some(epoch)).await
    }

    /// The flush loop over one selected entry. With an expected
    /// epoch every attempt rechecks it, so a replacement that
    /// lands while the flush waits for the write gate answers
    /// `Stale` instead of writing the successor state.
    pub(super) async fn flush_user_entry(
        &self,
        entry: &Arc<UserEntry>,
        key: &str,
        expected_epoch: Option<u64>,
    ) -> Result<(), UserStateError> {
        let _capture_guard = entry.capture_lock.lock().await;
        for _ in 0..3 {
            if !self.is_configured(key) {
                return Err(UserStateError::Retired);
            }
            if let Some(epoch) = expected_epoch {
                if entry.retired.load(Ordering::SeqCst) || self.epoch(key) != epoch {
                    return Err(UserStateError::Stale);
                }
            }
            // A pending chain sync retries under the write gate
            // before the load, so a cold or unreadable database
            // cannot block it. A failed retry does not stop the
            // flush below: every acknowledging path there retries
            // the pending chain and surfaces the failure before
            // counting the state as written.
            let path = self.user_path(key);
            let mut pending_error: Option<UserStateError> = None;
            if self.pending_dir_syncs.is_pending(&path) {
                let _gate = entry.write_lock.lock().await;
                if let Err(err) = retry_dir_sync_pending(&self.pending_dir_syncs, entry, &path, &self.storage_dir).await
                {
                    log::warn!("pending directory sync retry for {key} failed before the load: {err}");
                    pending_error = Some(err);
                }
            }
            // Under the capture lock an entry the idle sweep
            // unloaded holds nothing dirty: skip the load instead
            // of reloading the dropped state. The unload reset
            // leaves the marker at its rollover generation, past
            // zero; a never-loaded entry keeps the zero marker
            // and still loads below, so its flush surfaces load
            // failures. The pending sync retry above already ran
            // without loading in both cases. A retry that left
            // the sync pending answers its error instead of
            // certifying a publication nobody confirmed.
            let rollover = entry.rollover_generation.load(Ordering::SeqCst);
            if !entry.loaded.load(Ordering::SeqCst) && rollover > 0 && entry.persisted_marker() == (rollover, 0) {
                if self.pending_dir_syncs.is_pending(&path) {
                    return Err(pending_error.unwrap_or_else(|| {
                        UserStateError::Io(format!("directory sync of user state {key} is still pending"))
                    }));
                }
                return Ok(());
            }
            self.ensure_loaded(entry, key).await?;
            if entry.retired.load(Ordering::SeqCst) {
                return Err(UserStateError::Retired);
            }
            let username = self.username_for_key(key).ok_or(UserStateError::Retired)?;
            let snapshot = entry.capture(&username);
            match persist_snapshot(&self.storage_dir, &self.pending_dir_syncs, entry, key, &username, snapshot).await? {
                PersistOutcome::Written { .. } => {
                    lock(&self.disk_cache).remove(&path);
                    self.invalidate_disk_listing();
                    return Ok(());
                }
                PersistOutcome::AlreadyPersisted => return Ok(()),
                PersistOutcome::Retired => return Err(UserStateError::Retired),
                PersistOutcome::Stale => {}
            }
            // The snapshot went stale. A newer snapshot may already
            // be persisted; the next attempt then completes at once.
            let (generation, version) = {
                let data = lock(&entry.data);
                (entry.rollover_generation.load(Ordering::SeqCst), data.version)
            };
            if entry.persisted_marker() == (generation, version)
                && !self.pending_dir_syncs.is_pending(&self.user_path(key))
            {
                return Ok(());
            }
        }
        Err(UserStateError::Io(format!("could not persist user state of {key}: snapshot stayed stale")))
    }

    /// The configured keys that are neither blocked nor retired.
    /// Empty while no account list was ever synced.
    fn configured_keys(&self) -> Vec<String> {
        let accounts = lock(&self.accounts);
        if accounts.loaded {
            accounts.by_key.keys().filter(|key| !accounts.blocked.contains_key(*key)).cloned().collect()
        } else {
            Vec::new()
        }
    }

    /// Writes every configured key whose committed version is not
    /// persisted yet. An unloaded entry without a pending sync
    /// holds nothing dirty and stays unloaded. A configured key
    /// with a pending chain sync
    /// joins the flush even without a loaded entry, so a restored
    /// account retries its sync at shutdown instead of
    /// acknowledging a publication nobody confirmed. Retired and
    /// blocked keys stay excluded. A key that fails to load or
    /// flush logs a warning and stays dirty, so one bad file
    /// cannot block the others on shutdown. After the configured
    /// flushes start, this waits only for admitted writers of
    /// configured keys within the caller's shutdown deadline and
    /// rescans those keys for a pending chain flag, so a writer
    /// of a retired key never delays a configured flush.
    pub async fn flush_all(&self) {
        let entry_keys: Vec<String> = lock(&self.users).keys().cloned().collect();
        let keys: Vec<String> = self
            .configured_keys()
            .into_iter()
            .filter(|key| entry_keys.contains(key) || self.pending_dir_syncs.is_pending(&self.user_path(key)))
            .collect();
        for key in keys {
            self.flush_one_for_shutdown(&key).await;
        }
        for _ in 0..2 {
            let configured = self.configured_keys();
            self.pending_dir_syncs.wait_for_no_writers_for(&configured).await;
            let flagged: Vec<String> = self
                .configured_keys()
                .into_iter()
                .filter(|key| self.pending_dir_syncs.is_pending(&self.user_path(key)))
                .collect();
            for key in flagged {
                self.flush_one_for_shutdown(&key).await;
            }
        }
        let configured = self.configured_keys();
        self.pending_dir_syncs.wait_for_no_writers_for(&configured).await;
    }

    /// Flushes one key at shutdown, logging a failure instead of
    /// stopping the flush of the remaining keys. A loaded entry
    /// flushes its state; an unloaded entry holds nothing dirty,
    /// so only its pending directory sync retries, without
    /// loading the database.
    async fn flush_one_for_shutdown(&self, key: &str) {
        let path = self.user_path(key);
        let entry = lock(&self.users).get(key).cloned();
        let loaded = entry
            .as_ref()
            .is_some_and(|entry| entry.loaded.load(Ordering::SeqCst) && !entry.retired.load(Ordering::SeqCst));
        let dirty = entry.as_ref().is_some_and(|entry| {
            let data = lock(&entry.data);
            !data.dirty_records.is_empty() || !data.removed_records.is_empty()
        });
        if loaded || dirty {
            if let Err(err) = self.flush_user(key).await {
                let username = self.username_for_key(key).unwrap_or_else(|| key.to_string());
                log::warn!("Subsonic user state flush for {username} failed: {err}");
            }
            return;
        }
        if self.pending_dir_syncs.is_pending(&path) {
            if let Ok(entry) = self.entry_for_active(key) {
                let _gate = entry.write_lock.lock().await;
                if entry.retired.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(err) =
                    retry_dir_sync_pending(&self.pending_dir_syncs, &entry, &path, &self.storage_dir).await
                {
                    let username = self.username_for_key(key).unwrap_or_else(|| key.to_string());
                    log::warn!("Subsonic user state flush for {username} failed: {err}");
                }
            }
        }
    }

    pub(super) fn schedule_flush(&self, entry: &Arc<UserEntry>, key: &str) {
        let generation = entry.flush_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let Some(username) = self.username_for_key(key) else { return };
        let storage_dir = self.storage_dir.clone();
        let pending_dir_syncs = Arc::clone(&self.pending_dir_syncs);
        let disk_cache = Arc::clone(&self.disk_cache);
        let disk_listing_cache = Arc::clone(&self.disk_listing_cache);
        let disk_listing_generation = Arc::clone(&self.disk_listing_generation);
        let entry = Arc::clone(entry);
        let key = key.to_string();
        let shutdown = self.shutdown.clone();
        handle.spawn(async move {
            if let Some(token) = &shutdown {
                tokio::select! {
                    () = tokio::time::sleep(FLUSH_DELAY) => {},
                    () = token.cancelled() => {},
                }
            } else {
                tokio::time::sleep(FLUSH_DELAY).await;
            }
            if entry.flush_generation.load(Ordering::SeqCst) != generation
                || entry.retired.load(Ordering::SeqCst)
                || !entry.loaded.load(Ordering::SeqCst)
            {
                // An unloaded entry flushed clean at its unload,
                // so nothing waits here; a reload plus a later
                // commit schedules its own flush.
                return;
            }
            let _capture_guard = entry.capture_lock.lock().await;
            // Recheck under the capture lock: an unload that
            // landed while this flush waited bumped the
            // generation and dropped the state, so capturing now
            // would flush an empty copy over the disk state. An
            // unloaded entry flushed clean at its unload, and a
            // reload plus a later commit schedules its own flush.
            if entry.flush_generation.load(Ordering::SeqCst) != generation
                || entry.retired.load(Ordering::SeqCst)
                || !entry.loaded.load(Ordering::SeqCst)
            {
                return;
            }
            let snapshot = entry.capture(&username);
            let path = storage_dir.join("subsonic").join("users").join(format!("{}.db", state_stem(&key)));
            match persist_snapshot(&storage_dir, &pending_dir_syncs, &entry, &key, &username, snapshot).await {
                Ok(PersistOutcome::Written { .. }) => {
                    lock(&disk_cache).remove(&path);
                    Self::clear_disk_listing(&disk_listing_cache, &disk_listing_generation);
                }
                Ok(_) => {}
                Err(err) => {
                    log::warn!("Subsonic user state flush for {username} failed: {err}");
                }
            }
        });
    }
}

/// Bumps the version of one commit. On overflow the version restarts
/// at 1 in a new rollover generation and the persisted marker resets
/// in the same commit, so the next write is never mistaken for a
/// stale one and a pre-rollover snapshot never counts as persisted.
pub(super) fn commit_version(data: &mut UserStateData, entry: &UserEntry) {
    if let Some(version) = data.version.checked_add(1) {
        data.version = version;
    } else {
        data.version = 1;
        let generation = entry.rollover_generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        entry.mark_persisted(generation, 0);
    }
    // The version lives in the meta record, so every commit
    // tracks it even when the edit touched nothing else.
    data.mark_dirty((KIND_META, String::new()));
}

/// The outcome of one snapshot write attempt. Only `Written` and
/// `AlreadyPersisted` tell an explicit flush that its version is
/// on disk; `Stale` asks it to recapture, and the debounced flush
/// discards the snapshot instead. `Written` counts the records the
/// flush upserted and deleted.
#[derive(Debug)]
pub(super) enum PersistOutcome {
    // The counts are the test seam for the diff size; production
    // flushes only act on the variant itself.
    #[allow(dead_code)]
    Written {
        upserts: usize,
        deletes: usize,
    },
    AlreadyPersisted,
    Stale,
    Retired,
}

/// The outcome of the baseline reconcile of one flush: the diff
/// to write at the live generation and version, a snapshot a
/// rollover made stale, or a live state already exactly stored.
/// A diff carries `complete` when it ran against a missing
/// database and so holds the whole state; a diff against an
/// existing database holds only the changed records and must
/// never create a fresh one.
pub(super) enum BaselineDiff {
    Diff {
        upserts: Vec<(StateKey, StateRecord)>,
        deletes: Vec<StateKey>,
        generation: u64,
        version: u64,
        complete: bool,
    },
    Stale,
    AlreadyPersisted,
}

/// Owns the record keys one write took out of the live state,
/// from the capture and from a recovery clone. Dropping it
/// while armed puts the keys back and marks the disk baseline
/// uncertain, so a caller that stops waiting (a cancelled
/// flush) can never lose the keys before the write result is
/// known. Success and the explicit settled paths disarm it.
pub(super) struct DirtyKeyGuard {
    entry: Arc<UserEntry>,
    dirty: BTreeSet<StateKey>,
    removed: BTreeSet<StateKey>,
    armed: bool,
}

impl DirtyKeyGuard {
    pub(super) fn new(entry: Arc<UserEntry>, dirty: BTreeSet<StateKey>, removed: BTreeSet<StateKey>) -> Self {
        Self { entry, dirty, removed, armed: true }
    }

    fn absorb(&mut self, dirty: BTreeSet<StateKey>, removed: BTreeSet<StateKey>) {
        self.dirty.extend(dirty);
        self.removed.extend(removed);
    }

    fn restore_now(&mut self) {
        if self.armed {
            self.entry.restore_dirty(&self.dirty, &self.removed);
            self.armed = false;
        }
    }

    fn restore_and_mark_unknown(&mut self) {
        if self.armed {
            self.entry.restore_dirty(&self.dirty, &self.removed);
            self.entry.mark_baseline_unknown();
            self.armed = false;
        }
    }

    fn disarm(&mut self) { self.armed = false; }
}

impl Drop for DirtyKeyGuard {
    fn drop(&mut self) {
        if self.armed {
            self.entry.restore_dirty(&self.dirty, &self.removed);
            self.entry.mark_baseline_unknown();
        }
    }
}

/// Writes one captured batch unless a newer or equal version is
/// already on disk. The write lock serializes the writers of one
/// user, and the generation and version check under that lock drops
/// snapshots that went stale while waiting for the lock. A snapshot
/// captured before a version rollover writes nothing. A retired
/// entry writes nothing. Failures come back as errors; callers that
/// flush in the background log them at their task boundary.
pub(super) async fn persist_snapshot(
    storage_dir: &std::path::Path,
    pending: &Arc<PendingDirSyncs>,
    entry: &Arc<UserEntry>,
    key: &str,
    username: &str,
    mut snapshot: FlushSnapshot,
) -> Result<PersistOutcome, UserStateError> {
    let writer = pending.admit_writer(key);
    let mut key_guard = DirtyKeyGuard::new(
        Arc::clone(entry),
        std::mem::take(&mut snapshot.dirty_keys),
        std::mem::take(&mut snapshot.removed_keys),
    );
    let write_guard = entry.write_lock.clone().lock_owned().await;
    if entry.retired.load(Ordering::SeqCst) {
        return Ok(PersistOutcome::Retired);
    }
    if snapshot.generation != entry.rollover_generation.load(Ordering::SeqCst) {
        key_guard.restore_now();
        return Ok(PersistOutcome::Stale);
    }
    let path = storage_dir.join("subsonic").join("users").join(format!("{}.db", state_stem(key)));
    // After an ambiguous commit error the batch may or may not be
    // durable, so the tracked keys no longer describe the disk.
    // The same holds when a previously persisted database is
    // missing entirely: an incremental batch into a fresh empty
    // database would lose every record it does not name. Re-read
    // the database (opening it replays any pending log first) and
    // diff the live state against what is really stored; a later
    // edit that reverts a record to its old value must still reach
    // the disk. Only this rare path compares whole states.
    let mut write_generation = snapshot.generation;
    let mut write_version = snapshot.version;
    let database_missing = tokio::fs::metadata(&path).await.is_err();
    let reconcile = entry.baseline_is_unknown() || (database_missing && entry.has_disk_file.load(Ordering::SeqCst));
    // The already persisted shortcut runs only against an intact
    // database: when the file vanished, the reconcile above turns
    // this flush into a complete rewrite instead. A new account
    // that never persisted and loaded nothing from disk holds no
    // database to lose, so its empty flush stays a no-op here
    // and creates no file.
    let (persisted_generation, persisted_version) = entry.persisted_marker();
    if !reconcile && snapshot.generation == persisted_generation && snapshot.version <= persisted_version {
        retry_dir_sync_pending(pending, entry, &path, storage_dir).await?;
        key_guard.restore_now();
        return Ok(PersistOutcome::AlreadyPersisted);
    }
    // An incremental batch opens the database in existing
    // required mode, so a file lost after the check above fails
    // the open instead of silently becoming an empty tree that
    // only the changed records land in. The baseline travels
    // with the write plan: only a batch that holds the complete
    // state may create the database. That is a diff against a
    // missing database, or the tracked batch of a genuinely new
    // state that never loaded one.
    let (upserts, deletes, allow_create) = if reconcile {
        match reconciled_diff(entry, username, &path, snapshot.generation, &mut key_guard).await? {
            BaselineDiff::Stale => return Ok(PersistOutcome::Stale),
            BaselineDiff::AlreadyPersisted => {
                entry.has_disk_file.store(true, Ordering::SeqCst);
                retry_dir_sync_pending(pending, entry, &path, storage_dir).await?;
                return Ok(PersistOutcome::AlreadyPersisted);
            }
            BaselineDiff::Diff { upserts, deletes, generation, version, complete } => {
                write_generation = generation;
                write_version = version;
                (upserts, deletes, complete)
            }
        }
    } else {
        let allow_create = !entry.has_disk_file.load(Ordering::SeqCst);
        (std::mem::take(&mut snapshot.upserts), std::mem::take(&mut snapshot.deletes), allow_create)
    };
    #[cfg(test)]
    {
        let hold = lock(&entry.test_flush_hold).clone();
        if let Some(hold) = hold.filter(|hold| hold.key == key && hold.point == TestGatePoint::BeforeAtomicWrite) {
            hold.entered.fetch_add(1, Ordering::SeqCst);
            let mut released = hold.released.subscribe();
            let _ = released.wait_for(|value| *value).await;
        }
    }
    let plan = WritePlan {
        upserts,
        deletes,
        allow_create,
        generation: write_generation,
        version: write_version,
        gate: Some(write_guard),
        key_guard,
    };
    let outcome =
        dispatch_write_plan(pending, &writer, entry, key, username, &path, storage_dir, snapshot.generation, plan)
            .await?;
    if matches!(outcome, PersistOutcome::Written { .. } | PersistOutcome::AlreadyPersisted) {
        entry.has_disk_file.store(true, Ordering::SeqCst);
        retry_dir_sync_pending(pending, entry, &path, storage_dir).await?;
    }
    Ok(outcome)
}

/// One planned batch write: the records to land, whether the
/// batch holds the complete state and may therefore create the
/// database, the generation and version it persists, the held
/// write gate, and the guard over the taken record keys.
struct WritePlan {
    upserts: Vec<(StateKey, StateRecord)>,
    deletes: Vec<StateKey>,
    allow_create: bool,
    generation: u64,
    version: u64,
    gate: Option<tokio::sync::OwnedMutexGuard<()>>,
    key_guard: DirtyKeyGuard,
}

/// Dispatches one write plan under the per-key write gate,
/// reconciling against disk whenever the database vanishes
/// after its baseline check. A reacquired gate rechecks
/// retirement before any further work, so a retry never writes
/// for an entry the delete already retired.
#[allow(clippy::too_many_arguments)]
async fn dispatch_write_plan(
    pending: &Arc<PendingDirSyncs>,
    writer: &Arc<AdmittedWriter>,
    entry: &Arc<UserEntry>,
    key: &str,
    username: &str,
    path: &std::path::Path,
    storage_dir: &std::path::Path,
    snapshot_generation: u64,
    mut plan: WritePlan,
) -> Result<PersistOutcome, UserStateError> {
    let mut upsert_count = plan.upserts.len();
    let mut delete_count = plan.deletes.len();
    let mut vanished_retries = 0_u32;
    loop {
        let gate = if let Some(gate) = plan.gate.take() {
            gate
        } else {
            let gate = entry.write_lock.clone().lock_owned().await;
            if entry.retired.load(Ordering::SeqCst) {
                plan.key_guard.restore_now();
                return Ok(PersistOutcome::Retired);
            }
            gate
        };
        let dispatched = dispatch_snapshot_write(
            pending,
            Arc::clone(writer),
            entry,
            key,
            path,
            storage_dir,
            gate,
            plan.upserts,
            plan.deletes,
            plan.allow_create,
        )
        .await;
        match dispatched {
            Ok(()) => {
                #[cfg(test)]
                if entry.test_fail_after_write.swap(false, Ordering::SeqCst) {
                    plan.key_guard.restore_and_mark_unknown();
                    return Err(UserStateError::Io(format!(
                        "could not write user state {}: injected commit error",
                        path.display()
                    )));
                }
                break;
            }
            Err(err)
                if (err.kind() == io::ErrorKind::NotFound && !plan.allow_create)
                    || (err.kind() == io::ErrorKind::AlreadyExists && plan.allow_create) =>
            {
                // The database vanished after the check above, or
                // a creation plan found one already present at
                // dispatch. The retry plan reacquires the gate, rechecks
                // retirement, and reconciles under the held gate,
                // so a finished delete never sees its file
                // recreated. A database that keeps vanishing
                // exhausts the retries and answers a retryable
                // error from the helper.
                let Some((gate, refreshed)) = vanished_retry_plan(
                    entry,
                    key,
                    username,
                    path,
                    snapshot_generation,
                    &mut vanished_retries,
                    &mut plan.key_guard,
                )
                .await?
                else {
                    return Ok(PersistOutcome::Retired);
                };
                match refreshed {
                    BaselineDiff::Stale => return Ok(PersistOutcome::Stale),
                    BaselineDiff::AlreadyPersisted => return Ok(PersistOutcome::AlreadyPersisted),
                    BaselineDiff::Diff {
                        upserts: full_upserts,
                        deletes: full_deletes,
                        generation,
                        version,
                        complete,
                    } => {
                        plan.gate = Some(gate);
                        plan.upserts = full_upserts;
                        plan.deletes = full_deletes;
                        plan.generation = generation;
                        plan.version = version;
                        upsert_count = plan.upserts.len();
                        delete_count = plan.deletes.len();
                        plan.allow_create = complete;
                    }
                }
            }
            Err(err) => {
                plan.key_guard.restore_and_mark_unknown();
                return Err(UserStateError::Io(format!("could not write user state {}: {err}", path.display())));
            }
        }
    }
    plan.key_guard.disarm();
    entry.mark_persisted(plan.generation, plan.version);
    Ok(PersistOutcome::Written { upserts: upsert_count, deletes: delete_count })
}

/// Builds the retry plan after a database vanished mid-write:
/// reacquires the write gate, rechecks retirement (a retired
/// entry answers `None` and the caller stops), then reconciles
/// against what is really on disk (a missing file diffs against
/// the empty state) under the held gate, so a delete that
/// finished meanwhile can never see its file recreated by this
/// retry. Only a diff against a missing database may create
/// one. A database that keeps vanishing exhausts three retries
/// and answers a retryable error with the keys restored.
#[cfg_attr(not(test), allow(unused_variables))]
#[allow(clippy::too_many_arguments)]
async fn vanished_retry_plan(
    entry: &Arc<UserEntry>,
    key: &str,
    username: &str,
    path: &std::path::Path,
    snapshot_generation: u64,
    vanished_retries: &mut u32,
    key_guard: &mut DirtyKeyGuard,
) -> Result<Option<(tokio::sync::OwnedMutexGuard<()>, BaselineDiff)>, UserStateError> {
    *vanished_retries += 1;
    if *vanished_retries > 3 {
        key_guard.restore_and_mark_unknown();
        return Err(UserStateError::Io(format!(
            "could not write user state {}: database kept vanishing",
            path.display()
        )));
    }
    let gate = entry.write_lock.clone().lock_owned().await;
    if entry.retired.load(Ordering::SeqCst) {
        key_guard.restore_now();
        return Ok(None);
    }
    #[cfg(test)]
    {
        let hold = lock(&entry.test_flush_hold).clone();
        if let Some(hold) = hold.filter(|hold| hold.key == key && hold.point == TestGatePoint::BeforeRetryReconcile) {
            hold.entered.fetch_add(1, Ordering::SeqCst);
            let mut released = hold.released.subscribe();
            let _ = released.wait_for(|value| *value).await;
        }
    }
    let refreshed = reconciled_diff(entry, username, path, snapshot_generation, key_guard).await?;
    Ok(Some((gate, refreshed)))
}

/// Runs one batch commit on the blocking pool instead of the
/// async executor. The owned write gate moves into the closure,
/// so it stays held until the blocking write returns even when
/// the awaiting future is dropped (a timed-out shutdown flush):
/// a retry then waits for that commit before it reads its
/// baseline instead of diffing against a stale file the old
/// write is about to overwrite.
#[cfg_attr(not(test), allow(unused_variables))]
#[allow(clippy::too_many_arguments)]
async fn dispatch_snapshot_write(
    pending: &Arc<PendingDirSyncs>,
    writer: Arc<AdmittedWriter>,
    entry: &Arc<UserEntry>,
    key: &str,
    path: &Path,
    storage_dir: &Path,
    gate: tokio::sync::OwnedMutexGuard<()>,
    upserts: Vec<(StateKey, StateRecord)>,
    deletes: Vec<StateKey>,
    create_if_missing: bool,
) -> io::Result<()> {
    #[cfg(test)]
    let write_hold = lock(&entry.test_flush_hold)
        .clone()
        .filter(|hold| hold.key == key && hold.point == TestGatePoint::DuringAtomicWrite);
    #[cfg(test)]
    let fail_dir_sync = entry.test_fail_dir_sync.load(Ordering::SeqCst);
    let pending_write = Arc::clone(pending);
    let write_path = path.to_path_buf();
    let write_storage_dir = storage_dir.to_path_buf();
    let dispatched = tokio::task::spawn_blocking(move || {
        let _writer = writer;
        let _gate = gate;
        #[cfg(test)]
        if let Some(hold) = &write_hold {
            hold.entered.fetch_add(1, Ordering::SeqCst);
            let released = hold.released.subscribe();
            while !*released.borrow() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        #[cfg(test)]
        let sync_dir = |path: &Path| -> io::Result<()> {
            if fail_dir_sync {
                return Err(io::Error::other("injected directory sync failure"));
            }
            tuliprox_repository::sync_parent_directory(path)
        };
        #[cfg(test)]
        let result = write_user_diff_inner(
            &write_path,
            &write_storage_dir,
            &upserts,
            &deletes,
            create_if_missing,
            &sync_dir,
            &|| Ok(()),
            &pending_write,
        );
        #[cfg(not(test))]
        let result =
            write_user_diff(&write_path, &write_storage_dir, &upserts, &deletes, create_if_missing, &pending_write);
        result
    })
    .await;
    match dispatched {
        Ok(result) => result,
        Err(err) => Err(io::Error::other(format!("blocking write failed: {err}"))),
    }
}

/// Retries the chain sync a failed publication left pending
/// for this database, on the blocking pool. The retry captures
/// the obligation generation it starts with and clears the
/// flag only when that generation is still current, so a
/// retry that outlives a newer publication never clears the
/// newer flag. The retry syncs the whole bounded chain, so a
/// failed or cancelled retry never acknowledges the flush it
/// gated. Callers hold the entry write gate across the retry.
#[cfg_attr(not(test), allow(unused_variables))]
async fn retry_dir_sync_pending(
    pending: &Arc<PendingDirSyncs>,
    entry: &Arc<UserEntry>,
    path: &Path,
    storage_dir: &Path,
) -> Result<(), UserStateError> {
    let Some(generation) = pending.pending_generation(path) else {
        return Ok(());
    };
    #[cfg(test)]
    let fail_dir_sync = entry.test_fail_dir_sync.load(Ordering::SeqCst);
    let pending_retry = Arc::clone(pending);
    let chain_path = path.to_path_buf();
    let chain_storage_dir = storage_dir.to_path_buf();
    let dispatched = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let sync_dir = |target: &Path| -> io::Result<()> {
            if fail_dir_sync {
                return Err(io::Error::other("injected directory sync failure"));
            }
            tuliprox_repository::sync_parent_directory(target)
        };
        #[cfg(not(test))]
        let sync_dir = |target: &Path| tuliprox_repository::sync_parent_directory(target);
        pending_retry.sync_chain(&chain_path, &chain_storage_dir, &sync_dir, Some(generation))
    })
    .await;
    match dispatched {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            Err(UserStateError::Io(format!("could not sync user state directory {}: {error}", path.display())))
        }
        Err(error) => Err(UserStateError::Io(format!(
            "could not sync user state directory {}: blocking directory sync failed: {error}",
            path.display()
        ))),
    }
}

/// Re-reads the database at `path` and diffs the live state
/// against what is really stored. Opening the database replays
/// any pending log first; a missing file diffs against the empty
/// state, which turns the write into a complete snapshot.
pub(super) async fn reconciled_diff(
    entry: &Arc<UserEntry>,
    username: &str,
    path: &std::path::Path,
    snapshot_generation: u64,
    key_guard: &mut DirtyKeyGuard,
) -> Result<BaselineDiff, UserStateError> {
    let load_path = path.to_path_buf();
    let stored = match tokio::task::spawn_blocking(move || load_user_db(&load_path)).await {
        Ok(Ok(stored)) => stored,
        Ok(Err(err)) => {
            key_guard.restore_and_mark_unknown();
            return Err(UserStateError::Io(format!("could not reload user state {}: {err}", path.display())));
        }
        Err(err) => {
            key_guard.restore_and_mark_unknown();
            return Err(UserStateError::Io(format!("could not reload user state {}: {err}", path.display())));
        }
    };
    // A missing database diffs against the empty state and so
    // holds the complete state; an existing one yields only the
    // changed records, which must never create a fresh database.
    let complete = stored.is_none();
    let (generation, version, diff, taken) = {
        let mut data = lock(&entry.data);
        let generation = entry.rollover_generation.load(Ordering::SeqCst);
        let taken = (std::mem::take(&mut data.dirty_records), std::mem::take(&mut data.removed_records));
        let mut effective = data.clone();
        effective.username = username.to_string();
        let stored = stored.unwrap_or_default();
        let diff = diff_records(&stored, &effective);
        (generation, effective.version, diff, taken)
    };
    key_guard.absorb(taken.0, taken.1);
    if generation != snapshot_generation {
        key_guard.restore_now();
        return Ok(BaselineDiff::Stale);
    }
    entry.clear_baseline_unknown();
    if diff.0.is_empty() && diff.1.is_empty() {
        key_guard.disarm();
        // Only an exact match counts as persisted: after a
        // version rollover the disk can still hold the old
        // generation at u64::MAX while this snapshot waits
        // at version 1 of the new one, and a version-only
        // comparison would mark that unwritten state done.
        entry.mark_persisted(generation, version);
        return Ok(BaselineDiff::AlreadyPersisted);
    }
    Ok(BaselineDiff::Diff { upserts: diff.0, deletes: diff.1, generation, version, complete })
}
