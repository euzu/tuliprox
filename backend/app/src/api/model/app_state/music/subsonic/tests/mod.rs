mod accounts;
mod db;
mod disk_listing;
mod flush;
mod playback;
mod queue;
mod records;
mod store;
mod user_data;

pub(super) use super::{
    db::{load_user_db, publish_db_staging, write_user_diff, write_user_diff_inner},
    disk_listing::{CachedDiskSnapshot, DiskHeaderCache, MAX_DISK_LISTING_FILES},
    ensure_bookmark_room, ensure_comment_len, ensure_name_len, ensure_play_room, ensure_playlist_entries,
    ensure_playlist_room, ensure_queue_entries, ensure_rating_room, ensure_scrobble_batch, ensure_starred_room,
    flush::{persist_snapshot, FlushSnapshot, PendingDirSyncs, PersistOutcome},
    lock,
    records::{
        diff_records, playlist_entry_key, queue_entry_key, reset_state_records_calls_for_test, state_records,
        state_records_calls_for_test, StateKey, StateRecord, KIND_META, KIND_PLAYLIST, KIND_PLAYLIST_ENTRY,
        KIND_QUEUE_ENTRY, KIND_RECENT_PLAY, KIND_STAR,
    },
    state_stem,
    store::{MusicAccounts, UserEntry},
    BookmarkData, LastFmSessionData, NowPlayingEntry, PlayStat, PlaylistData, QueueData, QueueEntryData, ScrobbleEvent,
    ScrobbleHook, SubsonicUserState, TestGatePoint, TestLoadHold, UserStateData, UserStateError, WebPlayAdmission,
    MAX_PLAYBACK_ID_CHARS, MAX_WEB_PLAYBACKS_PER_USER, MAX_WEB_REPORTS_PER_MINUTE, QUEUE_ORDER_STEP,
};
use std::{path::PathBuf, sync::Arc};
use tempfile::TempDir;

pub(super) fn test_store(root: &std::path::Path) -> SubsonicUserState {
    test_store_with_config_users(root, &["alice", "bob"])
}

pub(super) fn test_store_with_config_users(root: &std::path::Path, config_users: &[&str]) -> SubsonicUserState {
    let store = SubsonicUserState::open(root.to_path_buf(), None);
    let accounts: Vec<(&str, Option<&str>)> = config_users.iter().map(|name| (*name, Some(*name))).collect();
    store.seed_accounts_for_test(&accounts);
    store
}

pub(super) fn user_file(root: &std::path::Path, username: &str) -> PathBuf { user_file_for_key(root, username) }

pub(super) fn user_file_for_key(root: &std::path::Path, key: &str) -> PathBuf {
    root.join("subsonic").join("users").join(format!("{}.db", state_stem(key)))
}

/// Writes one state as a complete database file, the way a
/// first flush of a fresh store leaves it on disk.
pub(super) fn write_state_db(path: &std::path::Path, data: &UserStateData) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("users dir");
    }
    let mut tree = tuliprox_repository::BPlusTree::<StateKey, StateRecord>::new();
    for (key, value) in state_records(data) {
        tree.insert(key, value);
    }
    tree.store(path).expect("state db");
}

pub(super) fn read_state_db(path: &std::path::Path) -> UserStateData {
    load_user_db(path).expect("state db loads").expect("state db exists")
}

/// The storage directory and every prefix of `path` below
/// it, storage first and the path itself last: the exact
/// bounded creation sync chain.
pub(super) fn bounded_sync_chain(path: &std::path::Path, storage: &std::path::Path) -> Vec<PathBuf> {
    let mut chain = vec![storage.to_path_buf()];
    let mut current = storage.to_path_buf();
    for component in path.strip_prefix(storage).expect("database below the storage dir").components() {
        current.push(component.as_os_str());
        chain.push(current.clone());
    }
    chain
}

/// Releases its hold on drop, so a panicking assertion can
/// never leave a parked blocking write waiting forever.
pub(super) struct HoldReleaseGuard(pub(super) Arc<TestLoadHold>);

impl Drop for HoldReleaseGuard {
    fn drop(&mut self) { self.0.release(); }
}

/// Moves the mtime past a cached copy, so a rewritten database
/// of the same length still misses the listing cache.
pub(super) fn bump_mtime(path: &std::path::Path) {
    let file = std::fs::OpenOptions::new().write(true).open(path).expect("state db opens");
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)).expect("mtime set");
}

pub(super) struct RecordingHook {
    pub(super) events: Arc<std::sync::Mutex<Vec<ScrobbleEvent>>>,
}

impl ScrobbleHook for RecordingHook {
    fn on_scrobble(&self, event: &ScrobbleEvent) { self.events.lock().expect("hook lock").push(event.clone()); }
}

/// Backdates the last access of one entry so the idle sweep
/// reads it as idle without waiting out the bound.
pub(super) fn backdate_access(entry: &UserEntry, idle_secs: u64) {
    let mut access = lock(&entry.last_access);
    *access -= std::time::Duration::from_secs(idle_secs);
}

/// Counts the records of one kind in a diff batch.
pub(super) fn count_kind(records: &[(StateKey, StateRecord)], kind: u8) -> usize {
    records.iter().filter(|((record_kind, _), _)| *record_kind == kind).count()
}

/// Counts the deletes of one kind in a diff batch.
pub(super) fn count_delete_kind(deletes: &[StateKey], kind: u8) -> usize {
    deletes.iter().filter(|(record_kind, _)| *record_kind == kind).count()
}

/// Flushes the captured entry state through the internal
/// persist seam and returns its outcome.
pub(super) async fn persist_current(store: &SubsonicUserState, key: &str, username: &str) -> PersistOutcome {
    let entry = store.entry_for(key);
    let snapshot = entry.capture(username);
    persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, key, username, snapshot)
        .await
        .expect("persist")
}

pub(super) fn dir_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("users dir reads")
        .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub(super) fn complete_records(data: &UserStateData) -> Vec<(StateKey, StateRecord)> {
    state_records(data).into_iter().collect()
}
