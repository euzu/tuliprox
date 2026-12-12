//! Per-user Subsonic state: stars, ratings, play stats, playlists, the
//! play queue and bookmarks, plus the in-memory now playing list.
//!
//! One JSON file per user under `<storage_dir>/subsonic/users/`, named by
//! the hex blake3 hash of the username and written through the atomic
//! file store. The watch progress store follows the same one-file-per
//! user pattern, but it reloads the file on every operation; this store
//! keeps the state in memory instead, because browsing reads annotations
//! on every request and scrobble bursts must not rewrite a file each time.
//!
//! Invariant: every read-modify-write runs as one synchronous closure
//! under the per-user lock, so no std lock is held across an await.
//! Persisting happens after the commit: a per-user version guards each
//! write, an async mutex serializes the file writes, a write of an older
//! version never overwrites a newer one, and commits debounce behind a
//! short flush delay (or flush at once on shutdown).

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// How long a pending `Last.fm` authorization stays valid, in milliseconds.
pub const LASTFM_PENDING_TTL_MS: i64 = 10 * 60 * 1000;
use tokio_util::sync::CancellationToken;
use tuliprox_core::utils::atomic_json_store::write_file_atomic;

pub const MAX_PLAYLISTS: usize = 1000;
pub const MAX_PLAYLIST_ENTRIES: usize = 10000;
pub const MAX_PLAY_QUEUE_ENTRIES: usize = 5000;
pub const MAX_BOOKMARKS: usize = 1000;
pub const MAX_NAME_CHARS: usize = 256;
pub const MAX_COMMENT_CHARS: usize = 1024;
const FLUSH_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

/// The current unix time in milliseconds.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

/// One play count for a track.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayStat {
    pub count: u64,
    pub last_ms: i64,
}

/// One saved playlist. Entries hold track ids in playlist order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistData {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default)]
    pub public: bool,
    pub created_ms: i64,
    pub changed_ms: i64,
    #[serde(default)]
    pub entries: Vec<String>,
}

/// The saved play queue of one user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueData {
    #[serde(default)]
    pub entries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_index: Option<usize>,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub changed_ms: i64,
    #[serde(default)]
    pub changed_by: String,
}

/// One bookmark on a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkData {
    pub position_ms: i64,
    #[serde(default)]
    pub comment: String,
    pub created_ms: i64,
    pub changed_ms: i64,
}

/// A connected `Last.fm` account of one user. The session key is a
/// secret: it stays out of log lines and API responses.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastFmSessionData {
    pub session_key: String,
    pub username: String,
}

impl fmt::Debug for LastFmSessionData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LastFmSessionData")
            .field("session_key", &"<redacted>")
            .field("username", &self.username)
            .finish()
    }
}

/// The persisted state of one user. `version` grows on every commit and
/// guards the file writes. The `ListenBrainz` token and the `Last.fm`
/// session key are secrets and never appear in debug output.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserStateData {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub starred: HashMap<String, i64>,
    #[serde(default)]
    pub ratings: HashMap<String, i64>,
    #[serde(default)]
    pub plays: HashMap<String, PlayStat>,
    #[serde(default)]
    pub playlists: Vec<PlaylistData>,
    #[serde(default)]
    pub play_queue: QueueData,
    #[serde(default)]
    pub bookmarks: HashMap<String, BookmarkData>,
    /// `ListenBrainz` user token. A secret: never logged, never returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listenbrainz_token: Option<String>,
    /// Connected `Last.fm` account, when the user authorized one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lastfm: Option<LastFmSessionData>,
}

impl fmt::Debug for UserStateData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserStateData")
            .field("username", &self.username)
            .field("version", &self.version)
            .field("starred", &self.starred)
            .field("ratings", &self.ratings)
            .field("plays", &self.plays)
            .field("playlists", &self.playlists)
            .field("play_queue", &self.play_queue)
            .field("bookmarks", &self.bookmarks)
            .field("listenbrainz_token", &self.listenbrainz_token.as_ref().map(|_| "<redacted>"))
            .field("lastfm", &self.lastfm)
            .finish()
    }
}

/// One pending `Last.fm` authorization. In memory only, keyed by the
/// token `Last.fm` redirects back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLastFmAuth {
    pub username: String,
    pub expires_at_ms: i64,
}

/// One scrobble, handed to the registered hook after the state commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrobbleEvent {
    pub username: String,
    pub track_id: String,
    pub played_at_ms: i64,
    pub submission: bool,
}

/// Receives scrobbles for forwarding to external services. The handler
/// calls it synchronously after the commit, so it must stay quick.
pub trait ScrobbleHook: Send + Sync {
    fn on_scrobble(&self, event: &ScrobbleEvent);
}

/// One now playing entry. In memory only, never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlayingEntry {
    pub username: String,
    pub track_id: String,
    pub client: String,
    pub player_id: i64,
    pub started_ms: i64,
}

/// A limit or IO failure while working on the user state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserStateError {
    Limit(String),
    Io(String),
    NotFound,
}

impl UserStateError {
    pub fn limit(message: impl Into<String>) -> Self { Self::Limit(message.into()) }
}

impl fmt::Display for UserStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(message) | Self::Io(message) => write!(f, "{message}"),
            Self::NotFound => write!(f, "not found"),
        }
    }
}

impl std::error::Error for UserStateError {}

/// Fails when `count` reaches the playlist limit.
pub fn ensure_playlist_room(count: usize) -> Result<(), UserStateError> {
    if count >= MAX_PLAYLISTS {
        return Err(UserStateError::limit(format!("playlist limit of {MAX_PLAYLISTS} reached")));
    }
    Ok(())
}

/// Fails when a playlist would hold more than the entry limit.
pub fn ensure_playlist_entries(count: usize) -> Result<(), UserStateError> {
    if count > MAX_PLAYLIST_ENTRIES {
        return Err(UserStateError::limit(format!("playlist entry limit of {MAX_PLAYLIST_ENTRIES} exceeded")));
    }
    Ok(())
}

/// Fails when the play queue would hold more than the entry limit.
pub fn ensure_queue_entries(count: usize) -> Result<(), UserStateError> {
    if count > MAX_PLAY_QUEUE_ENTRIES {
        return Err(UserStateError::limit(format!("play queue limit of {MAX_PLAY_QUEUE_ENTRIES} entries exceeded")));
    }
    Ok(())
}

/// Fails when `count` reaches the bookmark limit.
pub fn ensure_bookmark_room(count: usize) -> Result<(), UserStateError> {
    if count >= MAX_BOOKMARKS {
        return Err(UserStateError::limit(format!("bookmark limit of {MAX_BOOKMARKS} reached")));
    }
    Ok(())
}

/// Fails when a playlist or queue name runs over the name limit.
pub fn ensure_name_len(name: &str) -> Result<(), UserStateError> {
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(UserStateError::limit(format!("name exceeds {MAX_NAME_CHARS} characters")));
    }
    Ok(())
}

/// Fails when a comment runs over the comment limit.
pub fn ensure_comment_len(comment: &str) -> Result<(), UserStateError> {
    if comment.chars().count() > MAX_COMMENT_CHARS {
        return Err(UserStateError::limit(format!("comment exceeds {MAX_COMMENT_CHARS} characters")));
    }
    Ok(())
}

struct UserEntry {
    data: Mutex<UserStateData>,
    loaded: AtomicBool,
    persisted_version: AtomicU64,
    flush_generation: AtomicU64,
    write_lock: tokio::sync::Mutex<()>,
}

impl UserEntry {
    fn new() -> Self {
        Self {
            data: Mutex::new(UserStateData::default()),
            loaded: AtomicBool::new(false),
            persisted_version: AtomicU64::new(0),
            flush_generation: AtomicU64::new(0),
            write_lock: tokio::sync::Mutex::new(()),
        }
    }
}

type StorageDirProvider = Arc<dyn Fn() -> PathBuf + Send + Sync>;

/// One parsed disk file kept for reuse while its mtime and length
/// stay unchanged.
struct CachedDiskSnapshot {
    modified: SystemTime,
    len: u64,
    data: UserStateData,
}

/// The per-user state store behind `AppState`. The storage directory is
/// resolved through the provider on every access, so a config reload to
/// another storage directory takes effect without rebuilding the store.
pub struct SubsonicUserState {
    storage_dir: StorageDirProvider,
    users: Mutex<HashMap<String, Arc<UserEntry>>>,
    now_playing: Mutex<Vec<NowPlayingEntry>>,
    scrobble_hook: Mutex<Option<Arc<dyn ScrobbleHook>>>,
    lastfm_pending: Mutex<HashMap<String, PendingLastFmAuth>>,
    shutdown: Option<CancellationToken>,
    disk_cache: Mutex<HashMap<PathBuf, CachedDiskSnapshot>>,
    disk_reads: AtomicU64,
}

impl SubsonicUserState {
    /// A store over files below the directory the provider returns.
    pub fn new(storage_dir: impl Fn() -> PathBuf + Send + Sync + 'static) -> Self {
        Self {
            storage_dir: Arc::new(storage_dir),
            users: Mutex::new(HashMap::new()),
            now_playing: Mutex::new(Vec::new()),
            scrobble_hook: Mutex::new(None),
            lastfm_pending: Mutex::new(HashMap::new()),
            shutdown: None,
            disk_cache: Mutex::new(HashMap::new()),
            disk_reads: AtomicU64::new(0),
        }
    }

    /// A store that resolves the storage directory from the live config
    /// and flushes pending writes when `shutdown` cancels.
    pub fn for_app_config(app_config: &Arc<crate::model::AppConfig>, shutdown: Option<CancellationToken>) -> Arc<Self> {
        let app_config = Arc::clone(app_config);
        let store = Self {
            storage_dir: Arc::new(move || app_config.resolve_storage_dir()),
            users: Mutex::new(HashMap::new()),
            now_playing: Mutex::new(Vec::new()),
            scrobble_hook: Mutex::new(None),
            lastfm_pending: Mutex::new(HashMap::new()),
            shutdown,
            disk_cache: Mutex::new(HashMap::new()),
            disk_reads: AtomicU64::new(0),
        };
        Arc::new(store)
    }

    /// Registers the scrobble hook. There is at most one hook; registering
    /// again replaces it.
    pub fn set_scrobble_hook(&self, hook: Option<Arc<dyn ScrobbleHook>>) { *lock(&self.scrobble_hook) = hook; }

    /// Hands one scrobble to the registered hook, if any.
    pub fn fire_scrobble(&self, event: &ScrobbleEvent) {
        let hook = lock(&self.scrobble_hook).clone();
        if let Some(hook) = hook {
            hook.on_scrobble(event);
        }
    }

    /// Stores one pending `Last.fm` authorization under its token and
    /// drops the entries that already expired.
    pub fn store_lastfm_pending(&self, token: String, username: String, expires_at_ms: i64) {
        let now_ms = now_ms();
        let mut pending = lock(&self.lastfm_pending);
        pending.retain(|_, entry| entry.expires_at_ms > now_ms);
        pending.insert(token, PendingLastFmAuth { username, expires_at_ms });
    }

    /// Removes and returns the pending authorization of `token`, if any.
    /// Removing on take keeps every token single-use, also after a
    /// failed session exchange.
    pub fn take_lastfm_pending(&self, token: &str) -> Option<PendingLastFmAuth> {
        lock(&self.lastfm_pending).remove(token)
    }

    fn entry_for(&self, username: &str) -> Arc<UserEntry> {
        let mut users = lock(&self.users);
        users.entry(username.to_string()).or_insert_with(|| Arc::new(UserEntry::new())).clone()
    }

    /// The usernames with state loaded or created so far, sorted.
    pub fn usernames(&self) -> Vec<String> {
        let mut names: Vec<String> = lock(&self.users).keys().cloned().collect();
        names.sort();
        names
    }

    fn user_path(&self, username: &str) -> PathBuf {
        let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
        (self.storage_dir)().join("subsonic").join("users").join(format!("{stem}.json"))
    }

    /// Loads the state file of one user once. A missing file loads as
    /// empty. A file with bad JSON moves aside first, so the next
    /// flush cannot overwrite it with an empty state. Any other read
    /// error keeps the entry not loaded and fails the caller instead,
    /// so nothing overwrites the file either.
    async fn ensure_loaded(&self, entry: &Arc<UserEntry>, username: &str) -> Result<(), UserStateError> {
        if entry.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _guard = entry.write_lock.lock().await;
        if entry.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        let path = self.user_path(username);
        match tokio::fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<UserStateData>(&bytes) {
                Ok(data) => {
                    entry.persisted_version.store(data.version, Ordering::SeqCst);
                    *lock(&entry.data) = data;
                }
                Err(err) => {
                    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |duration| duration.as_secs());
                    let mut corrupt_name = path.clone().into_os_string();
                    corrupt_name.push(format!(".corrupt-{secs}"));
                    let corrupt = PathBuf::from(corrupt_name);
                    match tokio::fs::rename(&path, &corrupt).await {
                        Ok(()) => log::warn!(
                            "Subsonic user state {} is unreadable: {err}. Moved to {}. Starting empty.",
                            path.display(),
                            corrupt.display()
                        ),
                        Err(rename_err) => log::warn!(
                            "Subsonic user state {} is unreadable: {err}. Could not move it aside: {rename_err}. Starting empty.",
                            path.display()
                        ),
                    }
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(UserStateError::Io(format!("could not read user state {}: {err}", path.display())));
            }
        }
        entry.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Reads the state of one user through a synchronous closure. The
    /// closure runs under the per-user lock and must not await.
    pub async fn read<T>(&self, username: &str, apply: impl FnOnce(&UserStateData) -> T) -> Result<T, UserStateError> {
        let entry = self.entry_for(username);
        self.ensure_loaded(&entry, username).await?;
        let data = lock(&entry.data);
        Ok(apply(&data))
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
        username: &str,
        apply: impl FnOnce(&mut UserStateData) -> Result<T, UserStateError>,
    ) -> Result<T, UserStateError> {
        let entry = self.entry_for(username);
        self.ensure_loaded(&entry, username).await?;
        let result = {
            let mut data = lock(&entry.data);
            let result = apply(&mut data);
            if result.is_ok() {
                data.version = data.version.wrapping_add(1).max(1);
            }
            result
        };
        if result.is_ok() {
            self.schedule_flush(&entry);
        }
        result
    }

    /// A clone of the state of one user, empty when nothing is stored.
    pub async fn snapshot(&self, username: &str) -> Result<UserStateData, UserStateError> {
        self.read(username, Clone::clone).await
    }

    /// Writes the current state of one user to its file at once,
    /// skipping the write when the persisted version is not older.
    pub async fn flush_user(&self, username: &str) -> Result<(), UserStateError> {
        let entry = self.entry_for(username);
        self.ensure_loaded(&entry, username).await?;
        let (version, data) = {
            let data = lock(&entry.data);
            (data.version, data.clone())
        };
        persist_snapshot(&self.storage_dir, &entry, username, version, &data).await;
        Ok(())
    }

    /// Writes every user whose committed version is not persisted yet.
    /// A user that fails to load or flush logs a warning and stays
    /// dirty, so one bad file cannot block the others on shutdown.
    pub async fn flush_all(&self) {
        for username in self.usernames() {
            if let Err(err) = self.flush_user(&username).await {
                log::warn!("Subsonic user state flush for {username} failed: {err}");
            }
        }
    }

    fn schedule_flush(&self, entry: &Arc<UserEntry>) {
        let generation = entry.flush_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let provider = Arc::clone(&self.storage_dir);
        let entry = Arc::clone(entry);
        let username = self.username_of(&entry);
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
            if entry.flush_generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let (version, data) = {
                let data = lock(&entry.data);
                (data.version, data.clone())
            };
            persist_snapshot(&provider, &entry, &username, version, &data).await;
        });
    }

    fn username_of(&self, target: &Arc<UserEntry>) -> String {
        let users = lock(&self.users);
        users
            .iter()
            .find(|(_, entry)| Arc::ptr_eq(entry, target))
            .map_or_else(String::new, |(username, _)| username.clone())
    }

    /// Replaces the now playing entry of the same user and client, then
    /// appends the new one.
    pub fn set_now_playing(&self, entry: NowPlayingEntry) {
        let mut entries = lock(&self.now_playing);
        entries.retain(|existing| !(existing.username == entry.username && existing.client == entry.client));
        entries.push(entry);
    }

    /// A clone of the current now playing entries, oldest first.
    pub fn now_playing_entries(&self) -> Vec<NowPlayingEntry> { lock(&self.now_playing).clone() }

    /// How many user state files this store read from disk.
    pub fn disk_read_count(&self) -> u64 { self.disk_reads.load(Ordering::SeqCst) }

    /// The states found on disk, by the username stored in each file.
    /// Users that never touched this process still show up here, so
    /// public playlists survive a restart. Users already loaded in
    /// memory skip the disk pass, and other files reuse their cached
    /// parse while mtime and length stay unchanged.
    pub async fn disk_snapshots(&self) -> Vec<(String, UserStateData)> {
        let loaded_paths: std::collections::HashSet<PathBuf> = {
            let users = lock(&self.users);
            users
                .iter()
                .filter(|(_, entry)| entry.loaded.load(Ordering::SeqCst))
                .map(|(name, _)| self.user_path(name))
                .collect()
        };
        let dir = (self.storage_dir)().join("subsonic").join("users");
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { return Vec::new() };
        let mut result = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") || loaded_paths.contains(&path) {
                continue;
            }
            let Ok(metadata) = entry.metadata().await else { continue };
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let len = metadata.len();
            if let Some(cached) = lock(&self.disk_cache).get(&path) {
                if cached.modified == modified && cached.len == len {
                    seen_paths.insert(path.clone());
                    result.push((cached.data.username.clone(), cached.data.clone()));
                    continue;
                }
            }
            self.disk_reads.fetch_add(1, Ordering::SeqCst);
            let Ok(bytes) = tokio::fs::read(&path).await else { continue };
            match serde_json::from_slice::<UserStateData>(&bytes) {
                Ok(data) if !data.username.is_empty() => {
                    seen_paths.insert(path.clone());
                    lock(&self.disk_cache).insert(path, CachedDiskSnapshot { modified, len, data: data.clone() });
                    result.push((data.username.clone(), data));
                }
                Ok(_) => log::warn!("Subsonic user state {} has no username. Skipping.", path.display()),
                Err(err) => log::warn!("Subsonic user state {} is unreadable: {err}. Skipping.", path.display()),
            }
        }
        lock(&self.disk_cache).retain(|path, _| seen_paths.contains(path));
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }
}

/// Writes one snapshot unless a newer or equal version is already on
/// disk. The write lock serializes the writers of one user, and the
/// version check under that lock drops snapshots that went stale while
/// waiting for the lock.
async fn persist_snapshot(
    provider: &StorageDirProvider,
    entry: &Arc<UserEntry>,
    username: &str,
    version: u64,
    data: &UserStateData,
) {
    let _guard = entry.write_lock.lock().await;
    if version <= entry.persisted_version.load(Ordering::SeqCst) {
        return;
    }
    let Ok(mut snapshot) = serde_json::to_value(data) else { return };
    if let Some(fields) = snapshot.as_object_mut() {
        fields.insert("version".to_string(), serde_json::Value::from(version));
        fields.insert("username".to_string(), serde_json::Value::String(username.to_string()));
    }
    let Ok(bytes) = serde_json::to_vec(&snapshot) else { return };
    let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
    let path = provider().join("subsonic").join("users").join(format!("{stem}.json"));
    if let Some(parent) = path.parent() {
        if let Err(err) = tokio::fs::create_dir_all(parent).await {
            log::warn!("Subsonic user state flush to {} failed: {err}", path.display());
            return;
        }
    }
    match write_file_atomic(&path, &bytes).await {
        Ok(()) => entry.persisted_version.store(version, Ordering::SeqCst),
        Err(err) => log::warn!("Subsonic user state flush to {} failed: {err}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_bookmark_room, ensure_comment_len, ensure_name_len, ensure_playlist_entries, ensure_playlist_room,
        ensure_queue_entries, persist_snapshot, NowPlayingEntry, ScrobbleEvent, ScrobbleHook, SubsonicUserState,
        UserStateData, UserStateError,
    };
    use std::{path::PathBuf, sync::Arc};
    use tempfile::TempDir;

    fn test_store(root: &std::path::Path) -> SubsonicUserState {
        let root = root.to_path_buf();
        SubsonicUserState::new(move || root.clone())
    }

    fn user_file(root: &std::path::Path, username: &str) -> PathBuf {
        let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
        root.join("subsonic").join("users").join(format!("{stem}.json"))
    }

    #[tokio::test]
    async fn closure_commit_bumps_version_and_stale_write_is_skipped() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("alice").await.expect("flush");
        let entry = store.entry_for("alice");
        let stale = UserStateData { version: 1, ..UserStateData::default() };
        persist_snapshot(&store.storage_dir, &entry, "alice", 1, &stale).await;
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "alice")).expect("state file"))
                .expect("state json");
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        // A closure that validates before it mutates leaves the state
        // unchanged when it answers an error.
        let failed = store
            .update("alice", |data| {
                if data.starred.contains_key("song-1") {
                    return Err(UserStateError::limit("no room"));
                }
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await;
        assert!(failed.is_err());
        let after = store.snapshot("alice").await.expect("snapshot");
        assert_eq!(after.version, 1);
        assert!(!after.starred.contains_key("song-2"));
    }

    #[tokio::test(start_paused = true)]
    async fn burst_commits_flush_once_after_the_delay() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for index in 0..3 {
            let id = format!("song-{index}");
            store
                .update("alice", move |data| {
                    data.starred.insert(id, 100);
                    Ok(())
                })
                .await
                .expect("commit");
        }
        assert!(!user_file(dir.path(), "alice").exists(), "flush waits for the delay");
        // Sleep on the paused clock until the flush has written. The
        // clock auto-advances only while the runtime is idle, and the
        // blocking file write inhibits that, so a slow disk under load
        // cannot outrun the loop.
        let entry = store.entry_for("alice");
        let mut flushed = false;
        for _ in 0..400 {
            if entry.persisted_version.load(std::sync::atomic::Ordering::SeqCst) == 3 {
                flushed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(flushed, "flush runs after the delay");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "alice")).expect("state file"))
                .expect("state json");
        assert_eq!(on_disk.starred.len(), 3);
        assert_eq!(on_disk.version, 3);
    }

    #[tokio::test]
    async fn state_reloads_from_disk_in_a_new_store() {
        let dir = TempDir::new().expect("temp dir");
        let root = dir.path().to_path_buf();
        let first = test_store(&root);
        first
            .update("bob", |data| {
                data.ratings.insert("album-1".to_string(), 4);
                data.plays.insert("song-1".to_string(), super::PlayStat { count: 2, last_ms: 500 });
                Ok(())
            })
            .await
            .expect("commit");
        first.flush_user("bob").await.expect("flush");
        let second = test_store(&root);
        let loaded = second.snapshot("bob").await.expect("snapshot");
        assert_eq!(loaded.ratings.get("album-1"), Some(&4));
        assert_eq!(loaded.plays.get("song-1").map(|stat| stat.count), Some(2));
        assert_eq!(loaded.version, 1);
    }

    #[tokio::test]
    async fn corrupt_state_file_moves_aside_and_starts_empty() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(&path, b"not json").expect("corrupt file");
        let store = test_store(dir.path());
        let loaded = store.snapshot("alice").await.expect("corrupt file loads empty");
        assert_eq!(loaded.version, 0);
        assert!(loaded.starred.is_empty());
        assert!(!path.exists(), "corrupt file moved aside");
        let mut moved: Vec<PathBuf> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("read users dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|candidate| candidate.file_name().is_some_and(|name| name.to_string_lossy().contains(".corrupt-")))
            .collect();
        assert_eq!(moved.len(), 1);
        let aside = moved.pop().expect("moved file");
        assert_eq!(std::fs::read(&aside).expect("aside bytes"), b"not json");
        // The empty start owns a fresh file on the next commit.
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit after corrupt file");
        store.flush_user("alice").await.expect("flush after corrupt file");
        assert!(path.exists(), "fresh state file written");
    }

    #[tokio::test]
    async fn unreadable_state_file_fails_the_caller_without_overwriting() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(&path).expect("blocking directory");
        let store = test_store(dir.path());
        let read_err = store.snapshot("alice").await.expect_err("read must fail");
        assert!(matches!(read_err, UserStateError::Io(_)), "read error is Io: {read_err}");
        let update_err = store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect_err("update must fail");
        assert!(matches!(update_err, UserStateError::Io(_)), "update error is Io: {update_err}");
        assert!(path.is_dir(), "blocking directory untouched");
        // The entry stayed not loaded: fixing the file lets the same
        // store read the real state.
        std::fs::remove_dir(&path).expect("remove blocking directory");
        let stored = UserStateData {
            username: "alice".to_string(),
            version: 7,
            starred: std::collections::HashMap::from([("song-9".to_string(), 900)]),
            ..UserStateData::default()
        };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let loaded = store.snapshot("alice").await.expect("fixed file loads");
        assert_eq!(loaded.version, 7);
        assert_eq!(loaded.starred.get("song-9"), Some(&900));
    }

    #[tokio::test]
    async fn flush_all_writes_every_dirty_user() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for (username, song) in [("alice", "song-1"), ("bob", "song-2")] {
            store
                .update(username, |data| {
                    data.starred.insert(song.to_string(), 100);
                    Ok(())
                })
                .await
                .expect("commit");
        }
        assert!(!user_file(dir.path(), "alice").exists());
        assert!(!user_file(dir.path(), "bob").exists());
        store.flush_all().await;
        for (username, song) in [("alice", "song-1"), ("bob", "song-2")] {
            let on_disk: UserStateData =
                serde_json::from_slice(&std::fs::read(user_file(dir.path(), username)).expect("state file"))
                    .expect("state json");
            assert_eq!(on_disk.version, 1);
            assert_eq!(on_disk.starred.get(song), Some(&100));
        }
    }

    #[tokio::test]
    async fn disk_snapshots_cache_unchanged_files_and_skip_loaded_users() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "bob");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let bob = UserStateData { username: "bob".to_string(), version: 1, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&bob).expect("bob json")).expect("bob file");

        let first = store.disk_snapshots().await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, "bob");
        assert_eq!(store.disk_read_count(), 1);
        let second = store.disk_snapshots().await;
        assert_eq!(second.len(), 1);
        assert_eq!(store.disk_read_count(), 1);

        let mut changed = UserStateData { username: "bob".to_string(), version: 2, ..UserStateData::default() };
        changed.starred.insert("song-1".to_string(), 100);
        std::fs::write(&path, serde_json::to_vec(&changed).expect("changed json")).expect("changed file");
        let third = store.disk_snapshots().await;
        assert_eq!(store.disk_read_count(), 2);
        assert_eq!(third[0].1.version, 2);

        store.snapshot("bob").await.expect("bob loads in memory");
        let after_load = store.disk_snapshots().await;
        assert_eq!(after_load.len(), 0);
        assert_eq!(store.disk_read_count(), 2);
    }

    #[test]
    fn limit_helpers_accept_the_boundary_and_reject_past_it() {
        assert!(ensure_playlist_room(999).is_ok());
        assert!(ensure_playlist_room(1000).is_err());
        assert!(ensure_playlist_entries(10000).is_ok());
        assert!(ensure_playlist_entries(10001).is_err());
        assert!(ensure_queue_entries(5000).is_ok());
        assert!(ensure_queue_entries(5001).is_err());
        assert!(ensure_bookmark_room(999).is_ok());
        assert!(ensure_bookmark_room(1000).is_err());
        assert!(ensure_name_len(&"x".repeat(256)).is_ok());
        assert!(ensure_name_len(&"x".repeat(257)).is_err());
        assert!(ensure_comment_len(&"x".repeat(1024)).is_ok());
        assert!(ensure_comment_len(&"x".repeat(1025)).is_err());
    }

    struct RecordingHook {
        events: Arc<std::sync::Mutex<Vec<ScrobbleEvent>>>,
    }

    impl ScrobbleHook for RecordingHook {
        fn on_scrobble(&self, event: &ScrobbleEvent) { self.events.lock().expect("hook lock").push(event.clone()); }
    }

    #[test]
    fn now_playing_replaces_the_same_user_and_client_only() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let entry = |track: &str, client: &str| NowPlayingEntry {
            username: "alice".to_string(),
            track_id: track.to_string(),
            client: client.to_string(),
            player_id: 0,
            started_ms: 1000,
        };
        store.set_now_playing(entry("song-1", "phone"));
        store.set_now_playing(entry("song-2", "phone"));
        store.set_now_playing(entry("song-3", "desktop"));
        let entries = store.now_playing_entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].track_id, "song-2");
        assert_eq!(entries[1].track_id, "song-3");

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        store.set_scrobble_hook(Some(Arc::new(RecordingHook { events: Arc::clone(&events) })));
        store.fire_scrobble(&ScrobbleEvent {
            username: "alice".to_string(),
            track_id: "song-2".to_string(),
            played_at_ms: 42,
            submission: true,
        });
        let recorded = events.lock().expect("hook lock").clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].played_at_ms, 42);
        assert!(recorded[0].submission);
    }
}
