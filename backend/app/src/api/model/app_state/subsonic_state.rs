//! Per-user Subsonic state: stars, ratings, play stats, playlists, the
//! play queue and bookmarks, plus the in-memory now playing list.
//!
//! One JSON file per account under `<storage_dir>/subsonic/users/`,
//! named by the hex blake3 hash of the account state key
//! `music:<music_id>` and written through the atomic file store. An
//! account without a music id has no key and no music state access.
//! The watch progress store follows
//! the same one-file-per-user pattern, but it reloads the file on
//! every operation; this store keeps the state in memory instead,
//! because browsing reads annotations on every request and scrobble
//! bursts must not rewrite a file each time.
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
use tuliprox_core::utils::atomic_json_store::write_file_atomic_owner_only;

pub const MAX_PLAYLISTS: usize = 1000;
pub const MAX_PLAYLIST_ENTRIES: usize = 10000;
pub const MAX_PLAY_QUEUE_ENTRIES: usize = 5000;
pub const MAX_BOOKMARKS: usize = 1000;
pub const MAX_NOW_PLAYING_PER_USER: usize = 100;
pub const MAX_NOW_PLAYING_TOTAL: usize = 1000;
pub const MAX_NAME_CHARS: usize = 256;
pub const MAX_COMMENT_CHARS: usize = 1024;
pub const MAX_RECENT_PLAYS: usize = 1500;
/// How many queue clients keep their last accepted sequence. The
/// least recently written client leaves first.
pub const MAX_QUEUE_CLIENT_SEQS: usize = 8;
const FLUSH_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// How long one disk listing stays reusable. Writes in this process
/// land in loaded memory first, so a short listing cache only delays
/// files that appear on disk from outside.
const DISK_LISTING_TTL: std::time::Duration = std::time::Duration::from_secs(1);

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

/// The saved play queue of one user. The client sequences at the
/// end order the writes of each Web UI player mount: every mount
/// counts its own accepted saves, so a late save stays stale even
/// after another mount saved in between. Appended last and never
/// skipped when serializing, so older files decode with a missing
/// map and the field order stays stable.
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
    /// Last accepted sequence per queue client, least recently
    /// written first. Bounded by `MAX_QUEUE_CLIENT_SEQS`.
    #[serde(default)]
    pub client_seqs: Vec<(String, u64)>,
}

/// The last accepted sequence of one queue client, if it is still
/// remembered.
pub fn queue_client_seq(client_seqs: &[(String, u64)], client_id: &str) -> Option<u64> {
    client_seqs.iter().rev().find(|(id, _)| id == client_id).map(|(_, seq)| *seq)
}

/// Whether a stamped queue write may land over the stored queue.
/// Only a write whose sequence does not advance past the last
/// accepted save of the same client is stale; unstamped writes
/// and writes of other clients keep the plain last-write behavior.
pub fn queue_write_accepted(client_seqs: &[(String, u64)], client_id: Option<&str>, seq: Option<u64>) -> bool {
    match (client_id, seq) {
        (Some(client_id), Some(seq)) => queue_client_seq(client_seqs, client_id).is_none_or(|stored| seq > stored),
        _ => true,
    }
}

/// Remembers the accepted sequence of one queue client as the most
/// recent entry. The map stays bounded: the least recently written
/// client leaves first and starts its sequence over later.
pub fn record_queue_client_seq(client_seqs: &mut Vec<(String, u64)>, client_id: &str, seq: u64) {
    client_seqs.retain(|(id, _)| id != client_id);
    client_seqs.push((client_id.to_string(), seq));
    let excess = client_seqs.len().saturating_sub(MAX_QUEUE_CLIENT_SEQS);
    if excess > 0 {
        client_seqs.drain(0..excess);
    }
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
    /// Counter of started `Last.fm` authorizations. A callback commits
    /// only when the attempt it was bound to still equals this value.
    #[serde(default)]
    pub lastfm_auth_attempt: u64,
    /// Counted plays, oldest first, capped at `MAX_RECENT_PLAYS`.
    /// Each entry serializes as a compact `[track_id, played_at_ms]`
    /// array.
    #[serde(default)]
    pub recent_plays: Vec<(String, i64)>,
}

impl UserStateData {
    /// Append one counted play, keep the history ordered by play
    /// time, and drop the oldest entries past the cap.
    pub fn record_recent_play(&mut self, track_id: &str, played_at_ms: i64) {
        self.recent_plays.push((track_id.to_string(), played_at_ms));
        self.recent_plays.sort_by_key(|(_, played_at_ms)| *played_at_ms);
        if self.recent_plays.len() > MAX_RECENT_PLAYS {
            let excess = self.recent_plays.len() - MAX_RECENT_PLAYS;
            self.recent_plays.drain(..excess);
        }
    }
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
            .field("lastfm_auth_attempt", &self.lastfm_auth_attempt)
            .field("recent_plays", &self.recent_plays)
            .finish()
    }
}

/// One pending `Last.fm` authorization. In memory only, keyed by the
/// token `Last.fm` redirects back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLastFmAuth {
    pub key: String,
    pub username: String,
    pub expires_at_ms: i64,
    pub attempt: u64,
    pub epoch: u64,
}

/// One scrobble, handed to the registered hook after the state commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrobbleEvent {
    pub key: String,
    pub username: String,
    pub track_id: String,
    pub played_at_ms: i64,
    pub submission: bool,
    pub epoch: u64,
}

/// Receives scrobbles for forwarding to external services. The handler
/// calls it synchronously after the commit, so it must stay quick.
pub trait ScrobbleHook: Send + Sync {
    fn on_scrobble(&self, event: &ScrobbleEvent);
}

/// One now playing entry. In memory only, never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlayingEntry {
    pub key: String,
    pub username: String,
    pub track_id: String,
    pub client: String,
    pub player_id: i64,
    pub started_ms: i64,
    /// Moment after which this entry counts as expired and the next
    /// update prunes it.
    pub expires_at_ms: i64,
    /// Incarnation epoch of the account when the entry was accepted.
    /// Entries of an older incarnation never show as now playing.
    pub epoch: u64,
}

/// A limit or IO failure while working on the user state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserStateError {
    Limit(String),
    Io(String),
    NotFound,
    /// A `Last.fm` callback whose authorization attempt a later
    /// connect or disconnect superseded.
    Stale,
    /// The state key belongs to no configured account. State work
    /// for such a key fails closed.
    Retired,
    /// A stamped queue write whose sequence a newer save of the
    /// same client already passed. The stored queue stays as the
    /// newer save left it.
    Superseded,
}

impl UserStateError {
    pub fn limit(message: impl Into<String>) -> Self { Self::Limit(message.into()) }
}

impl fmt::Display for UserStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Limit(message) | Self::Io(message) => write!(f, "{message}"),
            Self::NotFound => write!(f, "not found"),
            Self::Stale => write!(f, "stale authorization attempt"),
            Self::Retired => write!(f, "user state key is not configured"),
            Self::Superseded => write!(f, "queue save superseded by a newer save"),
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
    /// The (rollover generation, version) pair last written to disk.
    /// A version counts as persisted only in its own generation.
    persisted: Mutex<(u64, u64)>,
    /// Bumped when the version wraps past `u64::MAX`. A flush snapshot
    /// from before the wrap must never mark the new version persisted.
    rollover_generation: AtomicU64,
    flush_generation: AtomicU64,
    /// Set when the key left the configured accounts. A delayed
    /// flush of such an entry must never recreate its file.
    retired: AtomicBool,
    /// The write gate of the entry key. The store keeps one gate per
    /// key across retire and reactivation, so a reactivated entry
    /// waits for a retired writer of the same key.
    write_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    test_flush_hold: Mutex<Option<Arc<TestLoadHold>>>,
}

impl UserEntry {
    fn new(write_lock: Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            data: Mutex::new(UserStateData::default()),
            loaded: AtomicBool::new(false),
            persisted: Mutex::new((0, 0)),
            rollover_generation: AtomicU64::new(0),
            flush_generation: AtomicU64::new(0),
            retired: AtomicBool::new(false),
            write_lock,
            #[cfg(test)]
            test_flush_hold: Mutex::new(None),
        }
    }

    fn persisted_marker(&self) -> (u64, u64) { *lock(&self.persisted) }

    fn mark_persisted(&self, generation: u64, version: u64) { *lock(&self.persisted) = (generation, version); }

    fn capture(&self) -> FlushSnapshot {
        let data = lock(&self.data);
        FlushSnapshot {
            generation: self.rollover_generation.load(Ordering::SeqCst),
            version: data.version,
            data: data.clone(),
        }
    }
}

/// One captured state to write to disk. The rollover generation is
/// part of the capture, so a snapshot taken before a version rollover
/// cannot claim the restarted version as persisted afterwards.
struct FlushSnapshot {
    generation: u64,
    version: u64,
    data: UserStateData,
}

/// One parsed disk file kept for reuse while its mtime and length
/// stay unchanged.
type DiskListingCache = Mutex<Option<(tokio::time::Instant, Vec<(String, UserStateData)>)>>;

struct CachedDiskSnapshot {
    modified: SystemTime,
    len: u64,
    data: UserStateData,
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
struct MusicAccounts {
    loaded: bool,
    by_key: HashMap<String, String>,
    by_username: HashMap<String, String>,
    by_handle: HashMap<String, String>,
    blocked: HashMap<String, Vec<String>>,
}

/// One point where a test parks one account key call until it
/// releases the hold. Test builds only.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TestGatePoint {
    /// Inside the first state load of one key.
    Load,
    /// In `read` and `update`, after loading and before the data lock.
    BeforeDataLock,
    /// In the flush write, after the retired check and before the
    /// atomic file write, with the entry write lock held.
    BeforeAtomicWrite,
}

/// A test hold on one key at one gate point. The call that reaches
/// the gate counts itself in `entered` and waits for `release`.
#[cfg(test)]
pub struct TestLoadHold {
    key: String,
    point: TestGatePoint,
    entered: AtomicU64,
    released: tokio::sync::watch::Sender<bool>,
}

#[cfg(test)]
impl TestLoadHold {
    /// How many calls reached the gate so far.
    pub fn entered_count(&self) -> u64 { self.entered.load(Ordering::SeqCst) }

    /// Lets every parked call continue.
    pub fn release(&self) { let _ = self.released.send(true); }
}

/// The per-user state store behind `AppState`. The store is bound to
/// the storage directory it was created with: every load and write
/// stays in that directory, even when a reload points the config at a
/// new one. Cached state moving to the new directory needs a restart.
pub struct SubsonicUserState {
    storage_dir: PathBuf,
    /// State entries by effective state key.
    users: Mutex<HashMap<String, Arc<UserEntry>>>,
    /// Entries of the keys the latest sync removed, kept until an
    /// explicit account delete consumed them, so the delete can wait
    /// for their write lock before it unlinks the state files.
    retired_entries: Mutex<HashMap<String, Arc<UserEntry>>>,
    /// One write gate per key for the life of the store. Entries
    /// come and go across retire and reactivation; the gate stays,
    /// so a load of a reactivated key waits for a writer admitted
    /// under the retired entry, exactly like the delete does. A
    /// different key has its own gate and loads independently.
    write_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The configured accounts, synced from the published api-proxy
    /// config at startup and after every accounts reload or change.
    accounts: Mutex<MusicAccounts>,
    now_playing: Mutex<Vec<NowPlayingEntry>>,
    scrobble_hook: Mutex<Option<Arc<dyn ScrobbleHook>>>,
    lastfm_pending: Mutex<HashMap<String, PendingLastFmAuth>>,
    shutdown: Option<CancellationToken>,
    disk_cache: Mutex<HashMap<PathBuf, CachedDiskSnapshot>>,
    disk_listing_cache: DiskListingCache,
    disk_listing_generation: AtomicU64,
    disk_reads: AtomicU64,
    /// Incarnation id per effective key. Ids come from one store-wide
    /// counter, so a recreated account never reuses an older id, not
    /// even under a different key.
    epochs: Mutex<HashMap<String, u64>>,
    incarnations: AtomicU64,
    lastfm_attempts: AtomicU64,
    #[cfg(test)]
    test_load_hold: Mutex<Option<Arc<TestLoadHold>>>,
    #[cfg(test)]
    test_disk_listing: Mutex<Option<Vec<(String, UserStateData)>>>,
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
        let store = Self::open(app_config.resolve_storage_dir(), shutdown);
        store.sync_from_config(app_config);
        Arc::new(store)
    }

    fn open(storage_dir: PathBuf, shutdown: Option<CancellationToken>) -> Self {
        Self {
            storage_dir,
            users: Mutex::new(HashMap::new()),
            retired_entries: Mutex::new(HashMap::new()),
            write_locks: Mutex::new(HashMap::new()),
            accounts: Mutex::new(MusicAccounts::default()),
            now_playing: Mutex::new(Vec::new()),
            scrobble_hook: Mutex::new(None),
            lastfm_pending: Mutex::new(HashMap::new()),
            shutdown,
            disk_cache: Mutex::new(HashMap::new()),
            disk_listing_cache: Mutex::new(None),
            disk_listing_generation: AtomicU64::new(0),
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

    /// Syncs the configured accounts from the published api-proxy
    /// config of `app_config`. Without a published config the account
    /// list stays unloaded and nothing is treated as configured.
    pub fn sync_from_config(&self, app_config: &crate::model::AppConfig) {
        if let Some(proxy) = app_config.api_proxy.load().as_ref() {
            self.sync_accounts(proxy);
        }
    }

    /// Replaces the configured accounts with the accounts of `proxy`.
    /// A key that leaves the set loses its in-memory entry, pending
    /// authorizations and now playing entries, and its incarnation:
    /// later work for that key fails closed, and a later account
    /// under a new key can never see its state. A kept key under a
    /// new username keeps its state; only the displayed name moves.
    /// Accounts without a music id have no key and no music state
    /// access. Nothing is ever deleted or moved here: state files
    /// stay on disk, and only an explicit account delete removes them.
    pub fn sync_accounts(&self, proxy: &crate::model::ApiProxyConfig) {
        let mut by_key: HashMap<String, String> = HashMap::new();
        let mut by_username: HashMap<String, String> = HashMap::new();
        let mut blocked: HashMap<String, Vec<String>> = HashMap::new();
        for target_user in &proxy.user {
            for user in &target_user.credentials {
                let Some(key) = user.music_state_key() else { continue };
                by_username.insert(user.username.clone(), key.clone());
                match by_key.entry(key) {
                    std::collections::hash_map::Entry::Occupied(existing) => {
                        blocked
                            .entry(existing.key().clone())
                            .or_insert_with(|| vec![existing.get().clone()])
                            .push(user.username.clone());
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(user.username.clone());
                    }
                }
            }
        }
        let by_handle: HashMap<String, String> =
            by_key.keys().map(|key| (tuliprox_core::model::music_state_subject_handle(key), key.clone())).collect();
        self.apply_accounts(by_key, by_username, by_handle, blocked);
    }

    fn apply_accounts(
        &self,
        by_key: HashMap<String, String>,
        by_username: HashMap<String, String>,
        by_handle: HashMap<String, String>,
        blocked: HashMap<String, Vec<String>>,
    ) {
        let (was_loaded, removed, renamed, added, blocked_changed) = {
            let accounts = lock(&self.accounts);
            let mut removed = Vec::new();
            let mut renamed = Vec::new();
            let mut added = Vec::new();
            if accounts.loaded {
                for (key, old_name) in &accounts.by_key {
                    match by_key.get(key) {
                        None => removed.push(key.clone()),
                        Some(new_name) if new_name != old_name => renamed.push((key.clone(), new_name.clone())),
                        Some(_) => {}
                    }
                }
                for key in by_key.keys() {
                    if !accounts.by_key.contains_key(key) {
                        added.push(key.clone());
                    }
                }
            }
            let blocked_changed = accounts.loaded && accounts.blocked != blocked;
            (accounts.loaded, removed, renamed, added, blocked_changed)
        };
        {
            let mut accounts = lock(&self.accounts);
            *accounts = MusicAccounts { loaded: true, by_key, by_username, by_handle, blocked };
        }
        lock(&self.retired_entries).clear();
        for key in &removed {
            lock(&self.epochs).remove(key);
            let entry = lock(&self.users).remove(key);
            if let Some(entry) = entry {
                entry.retired.store(true, Ordering::SeqCst);
                entry.flush_generation.fetch_add(1, Ordering::SeqCst);
                lock(&self.retired_entries).insert(key.clone(), Arc::clone(&entry));
            }
            lock(&self.disk_cache).remove(&self.user_path(key));
            lock(&self.lastfm_pending).retain(|_, pending| &pending.key != key);
            lock(&self.now_playing).retain(|entry| &entry.key != key);
        }
        for (key, name) in &renamed {
            if let Some(entry) = lock(&self.users).get(key).cloned() {
                lock(&entry.data).username.clone_from(name);
            }
        }
        if !was_loaded || !removed.is_empty() || !renamed.is_empty() || !added.is_empty() || blocked_changed {
            self.invalidate_disk_listing();
        }
    }

    /// Whether `key` belongs to one configured account that may use
    /// music state. A blocked key of colliding accounts serves none.
    pub fn is_configured(&self, key: &str) -> bool {
        let accounts = lock(&self.accounts);
        accounts.loaded && accounts.by_key.contains_key(key) && !accounts.blocked.contains_key(key)
    }

    /// The usernames behind `key` when more than one account maps
    /// to it. Their music access stays disabled until the collision
    /// is fixed.
    pub fn blocked_usernames_for_key(&self, key: &str) -> Option<Vec<String>> {
        let accounts = lock(&self.accounts);
        accounts.loaded.then(|| accounts.blocked.get(key).cloned()).flatten()
    }

    /// The current username of the account behind `key`, when one
    /// account alone maps to it.
    pub fn username_for_key(&self, key: &str) -> Option<String> {
        let accounts = lock(&self.accounts);
        if !accounts.loaded || accounts.blocked.contains_key(key) {
            return None;
        }
        accounts.by_key.get(key).cloned()
    }

    /// The effective state key of the configured account `username`.
    pub fn key_for_username(&self, username: &str) -> Option<String> {
        let accounts = lock(&self.accounts);
        accounts.loaded.then(|| accounts.by_username.get(username).cloned()).flatten()
    }

    /// The account behind one public subject handle: its state key
    /// and current username, read under one lock so the pair never
    /// disagrees. A blocked key still resolves; the checks after
    /// the lookup stay in charge of its denial.
    pub fn account_for_handle(&self, handle: &str) -> Option<(String, String)> {
        let accounts = lock(&self.accounts);
        if !accounts.loaded {
            return None;
        }
        let key = accounts.by_handle.get(handle)?;
        let username = accounts.by_key.get(key)?;
        Some((key.clone(), username.clone()))
    }

    /// Deletes the state file of one key plus its sidecars. This is
    /// the only file deletion in the store, and the account delete
    /// endpoint is its only caller. The entry stays reachable while
    /// this waits for its write lock, so a flush that already passed
    /// the retired check lands its write first and the unlink below
    /// still removes it; afterwards the retired flag drops every
    /// later write, so nothing recreates the file. Best effort:
    /// every failure only logs.
    pub async fn delete_state_for_key(&self, key: &str) {
        let entry = lock(&self.users).get(key).cloned().or_else(|| lock(&self.retired_entries).remove(key));
        let guard = match &entry {
            Some(entry) => Some(entry.write_lock.lock().await),
            None => None,
        };
        if let Some(entry) = &entry {
            entry.retired.store(true, Ordering::SeqCst);
            entry.flush_generation.fetch_add(1, Ordering::SeqCst);
        }
        let stem = state_stem(key);
        let main_name = format!("{stem}.json");
        let dir = self.storage_dir.join("subsonic").join("users");
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { return };
        let mut paths: Vec<PathBuf> = Vec::new();
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => paths.push(entry.path()),
                Ok(None) => break,
                Err(err) => {
                    log::warn!("could not list user state dir {}: {err}", dir.display());
                    break;
                }
            }
        }
        let mut deleted_any = false;
        for path in paths {
            let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned()) else { continue };
            // The main file and every sidecar of it (`.corrupt-`,
            // `.pending-cleanup` suffixes) belong to this key;
            // nothing else in the directory is touched.
            if name != main_name && !name.starts_with(&format!("{main_name}.")) {
                continue;
            }
            match tokio::fs::metadata(&path).await {
                Ok(metadata) if metadata.is_file() => match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        deleted_any = true;
                        lock(&self.disk_cache).remove(&path);
                    }
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        log::warn!("could not delete music state {}: {err}", path.display());
                    }
                    Err(_) => {}
                },
                Ok(metadata) if metadata.is_dir() => match tokio::fs::remove_dir(&path).await {
                    Ok(()) => {
                        deleted_any = true;
                        lock(&self.disk_cache).remove(&path);
                    }
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        log::warn!("could not delete music state dir {}: {err}", path.display());
                    }
                    Err(_) => {}
                },
                Ok(_) => log::warn!("music state {} is not a file or directory; leaving it", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => log::warn!("could not stat music state {}: {err}", path.display()),
            }
        }
        if let Some(entry) = &entry {
            self.drop_deleted_entry(key, Some(entry));
        }
        lock(&self.retired_entries).remove(key);
        drop(guard);
        if deleted_any {
            self.invalidate_disk_listing();
        }
    }

    /// Test helper: syncs the given (username, music id) accounts in
    /// memory, like a startup above a published config that holds them.
    #[cfg(test)]
    pub fn seed_accounts_for_test(&self, accounts: &[(&str, Option<&str>)]) {
        let mut by_key: HashMap<String, String> = HashMap::new();
        let mut by_username: HashMap<String, String> = HashMap::new();
        let mut blocked: HashMap<String, Vec<String>> = HashMap::new();
        for (username, music_id) in accounts {
            let Some(key) = tuliprox_core::model::music_state_key_for(*music_id) else { continue };
            by_username.insert((*username).to_string(), key.clone());
            match by_key.entry(key) {
                std::collections::hash_map::Entry::Occupied(existing) => {
                    blocked
                        .entry(existing.key().clone())
                        .or_insert_with(|| vec![existing.get().clone()])
                        .push((*username).to_string());
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert((*username).to_string());
                }
            }
        }
        let by_handle: HashMap<String, String> =
            by_key.keys().map(|key| (tuliprox_core::model::music_state_subject_handle(key), key.clone())).collect();
        self.apply_accounts(by_key, by_username, by_handle, blocked);
    }

    /// Registers the scrobble hook. There is at most one hook; registering
    /// again replaces it.
    pub fn set_scrobble_hook(&self, hook: Option<Arc<dyn ScrobbleHook>>) { *lock(&self.scrobble_hook) = hook; }

    /// Hands one scrobble to the registered hook, if any. The event
    /// carries the epoch captured when the play was accepted, so work
    /// queued before a delete is dropped after a recreation.
    pub fn fire_scrobble(&self, event: &ScrobbleEvent) {
        let hook = lock(&self.scrobble_hook).clone();
        if let Some(hook) = hook {
            hook.on_scrobble(event);
        }
    }

    /// The incarnation epoch of one state key. The first sight of a
    /// key assigns the next store-wide incarnation id; a key that
    /// leaves the configured accounts loses its id in
    /// `apply_accounts`, so a recreated account never matches an
    /// older captured epoch, not even under a different key.
    pub fn epoch(&self, key: &str) -> u64 {
        let mut epochs = lock(&self.epochs);
        if let Some(epoch) = epochs.get(key) {
            return *epoch;
        }
        let epoch = self.next_incarnation();
        epochs.insert(key.to_string(), epoch);
        epoch
    }

    fn next_incarnation(&self) -> u64 {
        loop {
            let incarnation = self.incarnations.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if incarnation != 0 {
                return incarnation;
            }
        }
    }

    /// Drops the mapped entry when it is still the entry a removal
    /// ran on. A successor entry stays untouched.
    fn drop_deleted_entry(&self, key: &str, entry: Option<&Arc<UserEntry>>) {
        let Some(entry) = entry else { return };
        let mut users = lock(&self.users);
        if users.get(key).is_some_and(|current| Arc::ptr_eq(current, entry)) {
            users.remove(key);
        }
    }

    /// Clears the cached disk listing and fences every scan that
    /// started before the clear. The generation bump and the clear
    /// share the cache lock with the store of a finished scan, so a
    /// stale scan never lands in the cache.
    fn invalidate_disk_listing(&self) {
        let mut cache = lock(&self.disk_listing_cache);
        *cache = None;
        self.disk_listing_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// The next `Last.fm` authorization attempt number. One store-wide
    /// counter seeded from the wall clock serves every user, so a
    /// recreated user never reuses an attempt number.
    pub fn next_lastfm_attempt(&self) -> u64 {
        loop {
            let attempt = self.lastfm_attempts.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if attempt != 0 {
                return attempt;
            }
        }
    }

    /// Arms one test hold: from now on, calls of `key` park at
    /// `point` until the returned hold releases them. Test builds only.
    #[cfg(test)]
    pub fn arm_test_hold(&self, key: &str, point: TestGatePoint) -> Arc<TestLoadHold> {
        let (released, _) = tokio::sync::watch::channel(false);
        let hold = Arc::new(TestLoadHold { key: key.to_string(), point, entered: AtomicU64::new(0), released });
        *lock(&self.test_load_hold) = Some(Arc::clone(&hold));
        if point == TestGatePoint::BeforeAtomicWrite {
            if let Some(entry) = lock(&self.users).get(key).cloned() {
                *lock(&entry.test_flush_hold) = Some(Arc::clone(&hold));
            }
        }
        hold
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

    /// Starts a new `Last.fm` authorization attempt of one key and
    /// returns its number. Any token bound to an older attempt stops
    /// committing from here on.
    pub async fn begin_lastfm_auth(&self, key: &str) -> Result<(u64, u64), UserStateError> {
        // The epoch captured here fences the commit: a removal and
        // recreation in between answers Stale instead of binding the
        // attempt to the new incarnation.
        let epoch = self.epoch(key);
        let attempt = self
            .update_if_epoch(key, epoch, |data| {
                let attempt = self.next_lastfm_attempt();
                data.lastfm_auth_attempt = attempt;
                Ok(attempt)
            })
            .await?;
        Ok((attempt, epoch))
    }

    /// Stores one pending `Last.fm` authorization under its token,
    /// bound to the attempt that started it, and drops the entries
    /// that already expired.
    pub fn store_lastfm_pending(
        &self,
        token: String,
        key: String,
        username: String,
        expires_at_ms: i64,
        attempt: u64,
        epoch: u64,
    ) {
        let now_ms = now_ms();
        let mut pending = lock(&self.lastfm_pending);
        pending.retain(|_, entry| entry.expires_at_ms > now_ms);
        pending.insert(token, PendingLastFmAuth { key, username, expires_at_ms, attempt, epoch });
    }

    /// Removes and returns the pending authorization of `token`, if any.
    /// Removing on take keeps every token single-use, also after a
    /// failed session exchange.
    pub fn take_lastfm_pending(&self, token: &str) -> Option<PendingLastFmAuth> {
        lock(&self.lastfm_pending).remove(token)
    }

    /// The write gate of one key, created on first sight and kept
    /// across retire and reactivation.
    fn write_lock_for(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.write_locks).entry(key.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
    }

    fn entry_for(&self, key: &str) -> Arc<UserEntry> {
        let write_lock = self.write_lock_for(key);
        let mut users = lock(&self.users);
        let entry =
            users.entry(key.to_string()).or_insert_with(|| Arc::new(UserEntry::new(Arc::clone(&write_lock)))).clone();
        #[cfg(test)]
        {
            let armed = lock(&self.test_load_hold);
            if armed.as_ref().is_some_and(|hold| hold.key == key && hold.point == TestGatePoint::BeforeAtomicWrite) {
                *lock(&entry.test_flush_hold) = armed.clone();
            }
        }
        entry
    }

    /// The entry of one key, unless the key belongs to no configured
    /// account. The configured check runs before the entry lookup,
    /// so querying an unconfigured key never inserts an unloaded
    /// entry that no later sync removes again.
    fn entry_for_active(&self, key: &str) -> Result<Arc<UserEntry>, UserStateError> {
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

    fn user_path(&self, key: &str) -> PathBuf {
        self.storage_dir.join("subsonic").join("users").join(format!("{}.json", state_stem(key)))
    }

    /// Loads the state file of one user once. A missing file loads as
    /// empty. A file with bad JSON moves aside first, so the next
    /// flush cannot overwrite it with an empty state. Any other read
    /// error keeps the entry not loaded and fails the caller instead,
    /// so nothing overwrites the file either.
    async fn ensure_loaded(&self, entry: &Arc<UserEntry>, key: &str) -> Result<(), UserStateError> {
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
        match tokio::fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<UserStateData>(&bytes) {
                Ok(mut data) => {
                    let generation = entry.rollover_generation.load(Ordering::SeqCst);
                    entry.mark_persisted(generation, data.version);
                    if let Some(username) = self.username_for_key(key) {
                        data.username = username;
                    }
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
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(UserStateError::Io(format!("could not read user state {}: {err}", path.display())));
            }
        }
        entry.loaded.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Reads the state of one key through a synchronous closure. The
    /// closure runs under the per-key lock and must not await.
    pub async fn read<T>(&self, key: &str, apply: impl FnOnce(&UserStateData) -> T) -> Result<T, UserStateError> {
        let entry = self.entry_for_active(key)?;
        self.ensure_loaded(&entry, key).await?;
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::BeforeDataLock).await;
        let data = lock(&entry.data);
        if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) {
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
        self.ensure_loaded(&entry, key).await?;
        let data = lock(&entry.data);
        if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) || self.epoch(key) != epoch {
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
        self.ensure_loaded(&entry, key).await?;
        #[cfg(test)]
        self.test_gate(key, TestGatePoint::BeforeDataLock).await;
        let result = {
            let mut data = lock(&entry.data);
            if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) {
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
        self.ensure_loaded(&entry, key).await?;
        let result = {
            let mut data = lock(&entry.data);
            if entry.retired.load(Ordering::SeqCst) || !self.is_configured(key) || self.epoch(key) != epoch {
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

    /// A clone of the state of one key, empty when nothing is stored.
    pub async fn snapshot(&self, key: &str) -> Result<UserStateData, UserStateError> {
        self.read(key, Clone::clone).await
    }

    /// Writes the current state of one user to its file at once,
    /// skipping the write when the persisted version is not older.
    /// A snapshot that goes stale from a rollover while waiting for
    /// the write lock is recaptured and retried, up to three
    /// attempts, unless a newer snapshot is already persisted.
    pub async fn flush_user(&self, key: &str) -> Result<(), UserStateError> {
        let entry = self.entry_for_active(key)?;
        for _ in 0..3 {
            if !self.is_configured(key) {
                return Err(UserStateError::Retired);
            }
            self.ensure_loaded(&entry, key).await?;
            if entry.retired.load(Ordering::SeqCst) {
                return Err(UserStateError::Retired);
            }
            let username = self.username_for_key(key).ok_or(UserStateError::Retired)?;
            let snapshot = entry.capture();
            match persist_snapshot(&self.storage_dir, &entry, key, &username, &snapshot).await? {
                PersistOutcome::Written | PersistOutcome::AlreadyPersisted => return Ok(()),
                PersistOutcome::Retired => return Err(UserStateError::Retired),
                PersistOutcome::Stale => {}
            }
            // The snapshot went stale. A newer snapshot may already
            // be persisted; the next attempt then completes at once.
            let current = entry.capture();
            if entry.persisted_marker() == (current.generation, current.version) {
                return Ok(());
            }
        }
        Err(UserStateError::Io(format!("could not persist user state of {key}: snapshot stayed stale")))
    }

    /// Writes every configured key whose committed version is not
    /// persisted yet. A key that fails to load or flush logs a warning
    /// and stays dirty, so one bad file cannot block the others on
    /// shutdown.
    pub async fn flush_all(&self) {
        let keys: Vec<String> = lock(&self.users).keys().filter(|key| self.is_configured(key)).cloned().collect();
        for key in keys {
            if let Err(err) = self.flush_user(&key).await {
                let username = self.username_for_key(&key).unwrap_or_else(|| key.clone());
                log::warn!("Subsonic user state flush for {username} failed: {err}");
            }
        }
    }

    fn schedule_flush(&self, entry: &Arc<UserEntry>, key: &str) {
        let generation = entry.flush_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let Some(username) = self.username_for_key(key) else { return };
        let storage_dir = self.storage_dir.clone();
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
            if entry.flush_generation.load(Ordering::SeqCst) != generation || entry.retired.load(Ordering::SeqCst) {
                return;
            }
            let snapshot = entry.capture();
            if let Err(err) = persist_snapshot(&storage_dir, &entry, &key, &username, &snapshot).await {
                log::warn!("Subsonic user state flush for {username} failed: {err}");
            }
        });
    }

    /// Prunes the expired now playing entries, replaces the entry of
    /// the same key and client, then appends the new one. This keeps
    /// the list bounded when clients use unique names forever.
    pub fn set_now_playing(&self, entry: NowPlayingEntry) {
        let now = now_ms();
        let mut entries = lock(&self.now_playing);
        // The epoch and configured check runs under the same lock the
        // account sync clears entries with, so an update authenticated
        // before a removal cannot land on the recreated account.
        if entry.epoch != self.epoch(&entry.key) || !self.is_configured(&entry.key) {
            return;
        }
        entries.retain(|existing| existing.expires_at_ms > now);
        entries.retain(|existing| !(existing.key == entry.key && existing.client == entry.client));
        let key = entry.key.clone();
        entries.push(entry);
        while entries.iter().filter(|existing| existing.key == key).count() > MAX_NOW_PLAYING_PER_USER {
            let Some(index) = entries.iter().position(|existing| existing.key == key) else { break };
            entries.remove(index);
        }
        while entries.len() > MAX_NOW_PLAYING_TOTAL {
            entries.remove(0);
        }
    }

    /// A clone of the current now playing entries, oldest first.
    pub fn now_playing_entries(&self) -> Vec<NowPlayingEntry> { lock(&self.now_playing).clone() }

    /// How many user state files this store read from disk.
    pub fn disk_read_count(&self) -> u64 { self.disk_reads.load(Ordering::SeqCst) }

    /// The states found on disk, by the current username of the
    /// configured account behind each file key. Accounts that never
    /// touched this process still show up here, so public playlists
    /// survive a restart. Files whose key belongs to no configured
    /// account (or to a blocked colliding key) stay out, and while
    /// the account list has not loaded nothing shows up at all.
    /// Users already loaded in memory skip the disk pass, and other
    /// files reuse their cached parse while mtime and length stay
    /// unchanged.
    pub async fn disk_snapshots(&self) -> Vec<(String, UserStateData)> {
        let usernames_by_stem: HashMap<String, String> = {
            let accounts = lock(&self.accounts);
            if !accounts.loaded {
                return Vec::new();
            }
            accounts
                .by_key
                .iter()
                .filter(|(key, _)| !accounts.blocked.contains_key(*key))
                .map(|(key, username)| (state_stem(key), username.clone()))
                .collect()
        };
        let loaded_paths: std::collections::HashSet<PathBuf> = {
            let users = lock(&self.users);
            users
                .iter()
                .filter(|(_, entry)| entry.loaded.load(Ordering::SeqCst))
                .map(|(key, _)| self.user_path(key))
                .collect()
        };
        let dir = self.storage_dir.join("subsonic").join("users");
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { return Vec::new() };
        let mut result = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    log::warn!("could not list user state dir {}: {err}", dir.display());
                    break;
                }
            };
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") || loaded_paths.contains(&path) {
                continue;
            }
            let Some(stem) = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()) else { continue };
            let Some(username) = usernames_by_stem.get(&stem) else { continue };
            let Ok(metadata) = entry.metadata().await else { continue };
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let len = metadata.len();
            let cached_hit = {
                let cache = lock(&self.disk_cache);
                cache
                    .get(&path)
                    .filter(|cached| cached.modified == modified && cached.len == len)
                    .map(|cached| cached.data.clone())
            };
            if let Some(mut data) = cached_hit {
                seen_paths.insert(path.clone());
                data.username.clone_from(username);
                result.push((username.clone(), data));
                continue;
            }
            self.disk_reads.fetch_add(1, Ordering::SeqCst);
            let Ok(bytes) = tokio::fs::read(&path).await else { continue };
            match serde_json::from_slice::<UserStateData>(&bytes) {
                Ok(mut data) if !data.username.is_empty() => {
                    seen_paths.insert(path.clone());
                    data.username.clone_from(username);
                    lock(&self.disk_cache).insert(path, CachedDiskSnapshot { modified, len, data: data.clone() });
                    result.push((username.clone(), data));
                }
                Ok(_) => log::warn!("Subsonic user state {} has no username. Skipping.", path.display()),
                Err(err) => log::warn!("Subsonic user state {} is unreadable: {err}. Skipping.", path.display()),
            }
        }
        lock(&self.disk_cache).retain(|path, _| seen_paths.contains(path));
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    /// The disk listing, reused while it is younger than the listing
    /// TTL. A lookup for an unknown playlist id must not rescan the
    /// state directory on every request. An accounts sync during a
    /// scan fences the scan result: it neither lands in the cache nor
    /// goes back to this caller; the call scans again.
    pub async fn disk_snapshots_cached(&self) -> Vec<(String, UserStateData)> {
        loop {
            #[cfg(test)]
            if let Some(listing) = lock(&self.test_disk_listing).clone() {
                return listing;
            }
            {
                let cache = lock(&self.disk_listing_cache);
                if let Some((cached_at, listing)) = cache.as_ref() {
                    if cached_at.elapsed() < DISK_LISTING_TTL {
                        return listing.clone();
                    }
                }
            }
            let generation = self.disk_listing_generation.load(Ordering::SeqCst);
            let listing = self.disk_snapshots().await;
            // The generation check and the store share the cache
            // lock with the clear in `invalidate_disk_listing`, so
            // a scan from before an accounts sync can never slip
            // its stale listing into the cache.
            let mut cache = lock(&self.disk_listing_cache);
            if self.disk_listing_generation.load(Ordering::SeqCst) == generation {
                *cache = Some((tokio::time::Instant::now(), listing.clone()));
                return listing;
            }
        }
    }

    /// Test helper: installs a listing that every cached read
    /// returns until the test ends, so a handler reads a snapshot
    /// taken before an owner loaded. The listing never expires on
    /// the TTL clock, so no rescan can mask the use-time filter.
    #[cfg(test)]
    pub(crate) fn inject_disk_listing_for_test(&self, listing: Vec<(String, UserStateData)>) {
        *lock(&self.test_disk_listing) = Some(listing);
    }

    /// The owner and playlist of one id, searched in the loaded
    /// states only. Only the matching playlist is cloned.
    pub fn find_playlist_owner(&self, playlist_id: &str) -> Option<(String, PlaylistData)> {
        let entries: Vec<(String, Arc<UserEntry>)> = {
            let users = lock(&self.users);
            users.iter().map(|(key, entry)| (key.clone(), Arc::clone(entry))).collect()
        };
        for (key, entry) in entries {
            if !entry.loaded.load(Ordering::SeqCst) || entry.retired.load(Ordering::SeqCst) {
                continue;
            }
            let Some(username) = self.username_for_key(&key) else { continue };
            let data = lock(&entry.data);
            if let Some(playlist) = data.playlists.iter().find(|playlist| playlist.id == playlist_id) {
                return Some((username, playlist.clone()));
            }
        }
        None
    }
}

/// Bumps the version of one commit. On overflow the version restarts
/// at 1 in a new rollover generation and the persisted marker resets
/// in the same commit, so the next write is never mistaken for a
/// stale one and a pre-rollover snapshot never counts as persisted.
fn commit_version(data: &mut UserStateData, entry: &UserEntry) {
    if let Some(version) = data.version.checked_add(1) {
        data.version = version;
    } else {
        data.version = 1;
        let generation = entry.rollover_generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        entry.mark_persisted(generation, 0);
    }
}

/// The outcome of one snapshot write attempt. Only `Written` and
/// `AlreadyPersisted` tell an explicit flush that its version is
/// on disk; `Stale` asks it to recapture, and the debounced flush
/// discards the snapshot instead.
enum PersistOutcome {
    Written,
    AlreadyPersisted,
    Stale,
    Retired,
}

/// The file stem of one music state key: the hex blake3 hash of
/// the complete key.
fn state_stem(key: &str) -> String { tuliprox_core::model::music_state_stem(key) }

/// Writes one snapshot unless a newer or equal version is already on
/// disk. The write lock serializes the writers of one user, and the
/// generation and version check under that lock drops snapshots that
/// went stale while waiting for the lock. A snapshot captured before
/// a version rollover writes nothing. A retired entry writes nothing.
/// Failures come back as errors; callers that flush in the background
/// log them at their task boundary.
async fn persist_snapshot(
    storage_dir: &std::path::Path,
    entry: &Arc<UserEntry>,
    key: &str,
    username: &str,
    snapshot: &FlushSnapshot,
) -> Result<PersistOutcome, UserStateError> {
    let _guard = entry.write_lock.lock().await;
    if entry.retired.load(Ordering::SeqCst) {
        return Ok(PersistOutcome::Retired);
    }
    if snapshot.generation != entry.rollover_generation.load(Ordering::SeqCst) {
        return Ok(PersistOutcome::Stale);
    }
    let (persisted_generation, persisted_version) = entry.persisted_marker();
    if snapshot.generation == persisted_generation && snapshot.version <= persisted_version {
        return Ok(PersistOutcome::AlreadyPersisted);
    }
    let version = snapshot.version;
    let mut encoded = serde_json::to_value(&snapshot.data)
        .map_err(|err| UserStateError::Io(format!("could not encode user state: {err}")))?;
    if let Some(fields) = encoded.as_object_mut() {
        fields.insert("version".to_string(), serde_json::Value::from(version));
        fields.insert("username".to_string(), serde_json::Value::String(username.to_string()));
    }
    let bytes = serde_json::to_vec(&encoded)
        .map_err(|err| UserStateError::Io(format!("could not encode user state: {err}")))?;
    let path = storage_dir.join("subsonic").join("users").join(format!("{}.json", state_stem(key)));
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| UserStateError::Io(format!("could not create {}: {err}", parent.display())))?;
    }
    #[cfg(test)]
    {
        let hold = lock(&entry.test_flush_hold).clone();
        if let Some(hold) = hold.filter(|hold| hold.key == key && hold.point == TestGatePoint::BeforeAtomicWrite) {
            hold.entered.fetch_add(1, Ordering::SeqCst);
            let mut released = hold.released.subscribe();
            let _ = released.wait_for(|value| *value).await;
        }
    }
    write_file_atomic_owner_only(&path, &bytes)
        .await
        .map_err(|err| UserStateError::Io(format!("could not write user state {}: {err}", path.display())))?;
    entry.mark_persisted(snapshot.generation, version);
    Ok(PersistOutcome::Written)
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_bookmark_room, ensure_comment_len, ensure_name_len, ensure_playlist_entries, ensure_playlist_room,
        ensure_queue_entries, persist_snapshot, queue_client_seq, queue_write_accepted, record_queue_client_seq,
        FlushSnapshot, NowPlayingEntry, ScrobbleEvent, ScrobbleHook, SubsonicUserState, UserStateData, UserStateError,
        MAX_QUEUE_CLIENT_SEQS,
    };
    use std::{path::PathBuf, sync::Arc};
    use tempfile::TempDir;

    fn test_store(root: &std::path::Path) -> SubsonicUserState { test_store_with_config_users(root, &["alice", "bob"]) }

    fn test_store_with_config_users(root: &std::path::Path, config_users: &[&str]) -> SubsonicUserState {
        let store = SubsonicUserState::open(root.to_path_buf(), None);
        let accounts: Vec<(&str, Option<&str>)> = config_users.iter().map(|name| (*name, Some(*name))).collect();
        store.seed_accounts_for_test(&accounts);
        store
    }

    fn user_file(root: &std::path::Path, username: &str) -> PathBuf { user_file_for_key(root, username) }

    fn user_file_for_key(root: &std::path::Path, key: &str) -> PathBuf {
        root.join("subsonic").join("users").join(format!("{}.json", super::state_stem(key)))
    }

    #[tokio::test]
    async fn closure_commit_bumps_version_and_stale_write_is_skipped() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("flush");
        let entry = store.entry_for("music:alice");
        let stale = FlushSnapshot {
            generation: entry.rollover_generation.load(std::sync::atomic::Ordering::SeqCst),
            version: 1,
            data: UserStateData { version: 1, ..UserStateData::default() },
        };
        persist_snapshot(&store.storage_dir, &entry, "music:alice", "alice", &stale)
            .await
            .expect("stale write stays ok");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "music:alice")).expect("state file"))
                .expect("state json");
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        // A closure that validates before it mutates leaves the state
        // unchanged when it answers an error.
        let failed = store
            .update("music:alice", |data| {
                if data.starred.contains_key("song-1") {
                    return Err(UserStateError::limit("no room"));
                }
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await;
        assert!(failed.is_err());
        let after = store.snapshot("music:alice").await.expect("snapshot");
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
                .update("music:alice", move |data| {
                    data.starred.insert(id, 100);
                    Ok(())
                })
                .await
                .expect("commit");
        }
        assert!(!user_file(dir.path(), "music:alice").exists(), "flush waits for the delay");
        // Sleep on the paused clock until the flush has written. The
        // clock auto-advances only while the runtime is idle, and the
        // blocking file write inhibits that, so a slow disk under load
        // cannot outrun the loop.
        let entry = store.entry_for("music:alice");
        let mut flushed = false;
        for _ in 0..400 {
            if entry.persisted_marker() == (0, 3) {
                flushed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(flushed, "flush runs after the delay");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "music:alice")).expect("state file"))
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
            .update("music:bob", |data| {
                data.ratings.insert("album-1".to_string(), 4);
                data.plays.insert("song-1".to_string(), super::PlayStat { count: 2, last_ms: 500 });
                Ok(())
            })
            .await
            .expect("commit");
        first.flush_user("music:bob").await.expect("flush");
        let second = test_store(&root);
        let loaded = second.snapshot("music:bob").await.expect("snapshot");
        assert_eq!(loaded.ratings.get("album-1"), Some(&4));
        assert_eq!(loaded.plays.get("song-1").map(|stat| stat.count), Some(2));
        assert_eq!(loaded.version, 1);
    }

    #[tokio::test]
    async fn corrupt_state_file_moves_aside_and_starts_empty() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(&path, b"not json").expect("corrupt file");
        let store = test_store(dir.path());
        let loaded = store.snapshot("music:alice").await.expect("corrupt file loads empty");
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
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit after corrupt file");
        store.flush_user("music:alice").await.expect("flush after corrupt file");
        assert!(path.exists(), "fresh state file written");
    }

    #[tokio::test]
    async fn unreadable_state_file_fails_the_caller_without_overwriting() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(&path).expect("blocking directory");
        let store = test_store(dir.path());
        let read_err = store.snapshot("music:alice").await.expect_err("read must fail");
        assert!(matches!(read_err, UserStateError::Io(_)), "read error is Io: {read_err}");
        let update_err = store
            .update("music:alice", |data| {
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
        let loaded = store.snapshot("music:alice").await.expect("fixed file loads");
        assert_eq!(loaded.version, 7);
        assert_eq!(loaded.starred.get("song-9"), Some(&900));
    }

    #[tokio::test]
    async fn flush_all_writes_every_dirty_user() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
            store
                .update(key, |data| {
                    data.starred.insert(song.to_string(), 100);
                    Ok(())
                })
                .await
                .expect("commit");
        }
        assert!(!user_file(dir.path(), "music:alice").exists());
        assert!(!user_file(dir.path(), "music:bob").exists());
        store.flush_all().await;
        for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
            let on_disk: UserStateData =
                serde_json::from_slice(&std::fs::read(user_file(dir.path(), key)).expect("state file"))
                    .expect("state json");
            assert_eq!(on_disk.version, 1);
            assert_eq!(on_disk.starred.get(song), Some(&100));
        }
    }

    #[tokio::test]
    async fn disk_snapshots_cache_unchanged_files_and_skip_loaded_users() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "music:bob");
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

        store.snapshot("music:bob").await.expect("bob loads in memory");
        let after_load = store.disk_snapshots().await;
        assert_eq!(after_load.len(), 0);
        assert_eq!(store.disk_read_count(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn user_state_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.listenbrainz_token = Some("lb-secret".to_string());
                data.lastfm = Some(super::LastFmSessionData {
                    session_key: "lf-secret".to_string(),
                    username: "lfuser".to_string(),
                });
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let mode = std::fs::metadata(user_file(dir.path(), "music:alice")).expect("state file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn store_stays_bound_to_its_start_dir_after_provider_switch() {
        let dir_a = TempDir::new().expect("temp dir a");
        let dir_b = TempDir::new().expect("temp dir b");
        let current = Arc::new(std::sync::Mutex::new(dir_a.path().to_path_buf()));
        let provider = Arc::clone(&current);
        let store = SubsonicUserState::new(move || provider.lock().expect("provider lock").clone());
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        // A reload that changes storage_dir: the provider now answers
        // the new directory, but this store keeps the old one.
        *current.lock().expect("provider lock") = dir_b.path().to_path_buf();
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        assert!(user_file(dir_a.path(), "music:alice").exists(), "state writes to the start directory");
        assert!(!user_file(dir_b.path(), "music:alice").exists(), "state must not write into the new directory");
    }

    #[tokio::test]
    async fn corrupt_file_that_cannot_move_aside_fails_and_stays_unloaded() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(&path, b"not json").expect("corrupt file");
        // Block the quarantine target names with directories, so the
        // rename of the corrupt file onto one fails for every user.
        // The names carry the current second; cover the next ones too.
        let secs =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |duration| duration.as_secs());
        let mut blockers = Vec::new();
        for offset in 0..3 {
            let mut name = path.clone().into_os_string();
            name.push(format!(".corrupt-{}", secs + offset));
            let blocker = PathBuf::from(name);
            std::fs::create_dir(&blocker).expect("blocking directory");
            blockers.push(blocker);
        }
        let store = test_store(dir.path());
        let result = store.snapshot("music:alice").await;
        for blocker in &blockers {
            std::fs::remove_dir(blocker).expect("remove blocking directory");
        }
        assert!(matches!(result, Err(UserStateError::Io(_))), "rename failure is Io: {result:?}");
        let loaded = store.snapshot("music:alice").await.expect("entry stayed unloaded, retry loads");
        assert_eq!(loaded.version, 0);
        assert!(!path.exists(), "corrupt file moved aside on retry");
    }

    #[tokio::test]
    async fn flush_user_propagates_a_persist_failure() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        let users_dir = user_file(dir.path(), "music:alice").parent().expect("parent").to_path_buf();
        std::fs::remove_dir_all(&users_dir).expect("remove users dir");
        std::fs::write(&users_dir, b"blocked").expect("blocking file");
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let result = store.flush_user("music:alice").await;
        assert!(matches!(result, Err(UserStateError::Io(_))), "persist failure propagates: {result:?}");
        assert_eq!(store.entry_for("music:alice").persisted_marker(), (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn removed_key_file_is_not_recreated_by_a_delayed_flush() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                data.listenbrainz_token = Some("lb-secret".to_string());
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        store.store_lastfm_pending(
            "tok-1".to_string(),
            "music:alice".to_string(),
            "alice".to_string(),
            i64::MAX / 4,
            1,
            store.epoch("music:alice"),
        );
        // A second commit schedules a debounced flush; removing the
        // account before it fires must cancel that write for good.
        // The file from the first flush stays on disk unchanged: a
        // sync never deletes or moves state files.
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        let kept_path = user_file(dir.path(), "music:alice");
        let kept: UserStateData =
            serde_json::from_slice(&std::fs::read(&kept_path).expect("kept state file")).expect("state json");
        assert_eq!(kept.version, 1, "the removed account file stays on disk at the first flush version");
        assert_eq!(kept.starred.get("song-1"), Some(&100));
        assert!(!kept.starred.contains_key("song-2"), "the delayed flush wrote nothing after the removal");
        assert!(!store.usernames().iter().any(|name| name == "alice"), "cached entry dropped");
        assert!(store.take_lastfm_pending("tok-1").is_none(), "pending authorizations invalidated");
        for _ in 0..40 {
            tokio::time::advance(std::time::Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
        }
        let after: UserStateData =
            serde_json::from_slice(&std::fs::read(&kept_path).expect("kept state file")).expect("state json");
        assert_eq!(after.version, 1, "delayed flush did not touch the kept file");
        assert!(store.snapshot("music:alice").await.is_err(), "removed key loads nothing");
        store.seed_accounts_for_test(&[("alice", Some("fresh-id")), ("bob", Some("bob"))]);
        let fresh = store.snapshot("music:fresh-id").await.expect("recreated user loads");
        assert!(fresh.starred.is_empty(), "recreated user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None);
    }

    /// One startup-like pass over a temp config: the api-proxy file
    /// carries the file user alice with the user DB active, and the
    /// storage dir holds the state files of alice and of the DB user
    /// bob. With `readable_db` the DB loads and holds alice only, so
    /// the startup migration assigns her an id; without it the DB
    /// file is garbage, the startup read keeps the file users only
    /// and skips the migration. The username-keyed files stay on
    /// disk either way. Returns `(bob file survives, alice
    /// username-keyed file survives, alice id-keyed file survives,
    /// alice music id, published usernames)`.
    #[allow(clippy::too_many_lines)]
    async fn startup_scenario(readable_db: bool) -> (bool, bool, bool, Option<String>, Vec<String>) {
        use arc_swap::{ArcSwap, ArcSwapAny};
        use std::sync::Arc as StdArc;
        use tuliprox_core::{
            model::{AppConfig, Config, MediaToolCapabilities, SourcesConfig},
            utils::FileLockManager,
        };

        let dir = TempDir::new().expect("temp dir");
        let config_dir = dir.path().join("config");
        let storage_dir = dir.path().join("storage");
        let users_dir = storage_dir.join("subsonic").join("users");
        tokio::fs::create_dir_all(&users_dir).await.expect("users dir");
        tokio::fs::create_dir_all(&config_dir).await.expect("config dir");
        let alice_file = user_file_for_key(&storage_dir, "alice");
        let bob_file = user_file_for_key(&storage_dir, "bob");
        tokio::fs::write(&alice_file, "{}").await.expect("alice state file");
        tokio::fs::write(&bob_file, "{}").await.expect("bob state file");

        let proxy_path = config_dir.join("api-proxy.yml");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuse_user_db: true\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n";
        tokio::fs::write(&proxy_path, yaml).await.expect("write api-proxy.yml");
        tokio::fs::write(config_dir.join("source.yml"), "inputs: []\nsources: []\n").await.expect("write source.yml");

        let paths = shared::model::ConfigPaths {
            home_path: String::new(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: storage_dir.to_string_lossy().into_owned(),
            config_file_path: config_dir.join("config.yml").to_string_lossy().into_owned(),
            sources_file_path: config_dir.join("source.yml").to_string_lossy().into_owned(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: proxy_path.to_string_lossy().into_owned(),
            custom_stream_response_path: None,
        };
        let app_config = StdArc::new(AppConfig {
            config: StdArc::new(ArcSwap::from_pointee(Config {
                backup_dir: Some(config_dir.join("backup").to_string_lossy().into_owned()),
                ..Config::default()
            })),
            sources: StdArc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: StdArc::new(ArcSwapAny::default()),
            plugins: StdArc::default(),
            api_proxy: StdArc::new(ArcSwapAny::default()),
            paths: StdArc::new(ArcSwap::from_pointee(paths)),
            file_locks: StdArc::new(FileLockManager::default()),
            custom_stream_response: StdArc::new(ArcSwapAny::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: StdArc::new(MediaToolCapabilities::new()),
            failover: StdArc::default(),
        });

        if readable_db {
            let alice_dto = shared::model::ProxyUserCredentialsDto {
                username: "alice".to_string(),
                password: "alicepass".to_string(),
                ..Default::default()
            };
            let db_users = vec![crate::model::TargetUser {
                target: "default".to_string(),
                credentials: vec![StdArc::new(crate::model::ProxyUserCredentials::from(&alice_dto))],
            }];
            crate::repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
        } else {
            let db_path = crate::repository::get_api_user_db_path(&app_config);
            tokio::fs::write(&db_path, b"garbage bytes that are not a user database".repeat(64))
                .await
                .expect("write corrupt user db");
        }

        let proxy = crate::config_loader::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read stays tolerant")
            .expect("api proxy found");
        app_config.set_api_proxy_at_startup(proxy).expect("startup publish");
        let usernames: Vec<String> = app_config
            .api_proxy
            .load()
            .as_ref()
            .map(|live| {
                live.user
                    .iter()
                    .flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone()))
                    .collect()
            })
            .unwrap_or_default();

        let music_id = app_config
            .api_proxy
            .load()
            .as_ref()
            .and_then(|live| {
                live.user.iter().flat_map(|target| target.credentials.iter()).find(|cred| cred.username == "alice")
            })
            .and_then(|cred| cred.music_id.clone());
        let alice_id_file =
            music_id.as_ref().is_some_and(|id| user_file_for_key(&storage_dir, &format!("music:{id}")).exists());

        let store = SubsonicUserState::open(storage_dir.clone(), None);
        store.sync_from_config(&app_config);
        (bob_file.exists(), alice_file.exists(), alice_id_file, music_id, usernames)
    }

    #[tokio::test]
    async fn startup_with_unreadable_user_db_keeps_every_state_file() {
        let (bob_survives, alice_survives, alice_id_survives, music_id, usernames) = startup_scenario(false).await;
        assert_eq!(usernames, vec!["alice".to_string()], "the file accounts stay published");
        assert_eq!(music_id, None, "an incomplete startup list assigns no ids");
        assert!(alice_survives, "the configured account keeps its username-keyed state file");
        assert!(!alice_id_survives, "no id-keyed file appears without migration");
        assert!(bob_survives, "a DB user state file survives while the user DB could not be read");
    }

    #[tokio::test]
    async fn startup_with_readable_user_db_assigns_id_and_keeps_every_state_file() {
        let (bob_survives, alice_survives, alice_id_survives, music_id, usernames) = startup_scenario(true).await;
        assert_eq!(usernames, vec!["alice".to_string()], "the merged accounts stay published");
        let music_id = music_id.expect("a complete startup list assigns the id");
        assert_eq!(music_id.len(), 32);
        assert!(alice_survives, "the username-keyed alice file is not moved by the migration");
        assert!(!alice_id_survives, "no id-keyed alice file appears from the migration");
        assert!(bob_survives, "an unreferenced state file stays on disk: nothing is swept at startup");
    }

    #[tokio::test]
    async fn duplicate_music_ids_block_music_access_for_colliding_accounts_only() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        // Files for the colliding shared key and for bob sit on disk.
        for key in ["music:shared", "music:bob"] {
            let path = user_file_for_key(dir.path(), key);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
            let data = UserStateData { username: "owner".to_string(), version: 1, ..UserStateData::default() };
            std::fs::write(&path, serde_json::to_vec(&data).expect("state json")).expect("state file");
        }
        // The account named `music:shared` carries no music id, so it
        // has no key and cannot collide with the shared id behind it.
        store.seed_accounts_for_test(&[
            ("alice", Some("shared")),
            ("mallory", Some("shared")),
            ("music:shared", None),
            ("carol", Some("legacy")),
            ("bob", Some("bob")),
        ]);

        assert_eq!(
            store.blocked_usernames_for_key("music:shared"),
            Some(vec!["alice".to_string(), "mallory".to_string()]),
            "both accounts behind the shared id are named"
        );
        assert_eq!(
            store.blocked_usernames_for_key("music:legacy"),
            None,
            "carol alone carries that id, so nothing is blocked"
        );
        assert!(!store.is_configured("music:shared"), "the shared id key serves nobody");
        assert!(store.is_configured("music:legacy"), "carol keeps her access under her own id key");
        assert!(store.is_configured("music:bob"), "an unrelated account keeps its access");
        assert_eq!(store.key_for_username("music:shared"), None, "the id-less account has no music state key");
        assert!(
            matches!(store.snapshot("music:shared").await, Err(UserStateError::Retired)),
            "shared snapshot fails closed"
        );
        assert!(
            matches!(
                store
                    .update("music:shared", |data| {
                        data.starred.insert("song-1".to_string(), 100);
                        Ok(())
                    })
                    .await,
                Err(UserStateError::Retired)
            ),
            "shared update fails closed"
        );
        // The disk listing runs before bob loads in memory: loaded
        // accounts skip the disk pass by design.
        let listing = store.disk_snapshots().await;
        assert_eq!(listing.len(), 1, "blocked files stay out of the disk listing: {listing:?}");
        assert_eq!(listing[0].0, "bob");
        let bob = store.snapshot("music:bob").await.expect("bob still loads");
        assert_eq!(bob.version, 1);
        assert_eq!(store.usernames(), vec!["bob".to_string()], "only bob lists as a loaded account");
    }

    #[test]
    fn subject_handle_maps_to_its_own_account_only() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        let alice_handle = tuliprox_core::model::music_state_subject_handle("music:alice-id");
        assert_eq!(alice_handle.len(), 32);
        assert_eq!(store.account_for_handle(&alice_handle), None, "an unloaded store resolves nothing");
        store.seed_accounts_for_test(&[("alice", Some("alice-id")), ("bob", Some("bob-id"))]);
        assert_eq!(
            store.account_for_handle(&alice_handle),
            Some(("music:alice-id".to_string(), "alice".to_string())),
            "the handle of one key maps to that key's account"
        );
        let bob_handle = tuliprox_core::model::music_state_subject_handle("music:bob-id");
        assert_eq!(
            store.account_for_handle(&bob_handle),
            Some(("music:bob-id".to_string(), "bob".to_string())),
            "the other account keeps its own handle"
        );
        assert_eq!(
            store.account_for_handle(&tuliprox_core::model::music_state_subject_handle("music:unknown-id")),
            None,
            "an unknown handle resolves nothing"
        );
        assert_eq!(store.account_for_handle(&"0".repeat(32)), None, "a zero handle resolves nothing");
        // A recreated account carries a new key and a new handle, so
        // the old handle stops resolving in the same sync.
        store.seed_accounts_for_test(&[("alice", Some("alice-id2")), ("bob", Some("bob-id"))]);
        assert_eq!(store.account_for_handle(&alice_handle), None, "the recreated account's old handle is gone");
        let new_handle = tuliprox_core::model::music_state_subject_handle("music:alice-id2");
        assert_eq!(
            store.account_for_handle(&new_handle),
            Some(("music:alice-id2".to_string(), "alice".to_string())),
            "the recreated account resolves under its new handle"
        );
    }

    #[test]
    fn now_playing_update_prunes_expired_entries() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let entry = |client: &str, expires_at_ms: i64| NowPlayingEntry {
            key: "music:alice".to_string(),
            username: "alice".to_string(),
            track_id: "song-1".to_string(),
            client: client.to_string(),
            player_id: 0,
            started_ms: 1000,
            expires_at_ms,
            epoch: store.epoch("music:alice"),
        };
        store.set_now_playing(entry("phone", 1));
        store.set_now_playing(entry("desktop", 4_000_000_000_000));
        let entries = store.now_playing_entries();
        assert_eq!(entries.len(), 1, "expired entry pruned on update");
        assert_eq!(entries[0].client, "desktop");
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

    #[test]
    fn queue_write_acceptance_only_rejects_stale_same_client_sequences() {
        let mut seqs: Vec<(String, u64)> = Vec::new();
        assert!(queue_write_accepted(&seqs, Some("mount-a"), Some(1)), "the first stamped save lands");
        record_queue_client_seq(&mut seqs, "mount-a", 2);
        assert!(queue_write_accepted(&seqs, Some("mount-a"), Some(3)), "an advancing save lands");
        assert!(!queue_write_accepted(&seqs, Some("mount-a"), Some(2)), "an equal save is stale");
        assert!(!queue_write_accepted(&seqs, Some("mount-a"), Some(1)), "an older save is stale");
        assert!(queue_write_accepted(&seqs, Some("mount-b"), Some(1)), "another client starts over");
        assert!(queue_write_accepted(&seqs, None, None), "an unstamped save keeps last-write");
        assert!(queue_write_accepted(&seqs, Some("mount-a"), None), "a half stamp keeps last-write");
        assert!(queue_write_accepted(&seqs, None, Some(1)), "a sequence alone keeps last-write");
        assert_eq!(queue_client_seq(&seqs, "mount-a"), Some(2));
        assert_eq!(queue_client_seq(&seqs, "mount-b"), None);
    }

    #[test]
    fn queue_client_sequences_survive_other_clients_and_evict_least_recent() {
        let mut seqs: Vec<(String, u64)> = Vec::new();
        record_queue_client_seq(&mut seqs, "mount-a", 2);
        record_queue_client_seq(&mut seqs, "mount-b", 1);
        assert_eq!(seqs, vec![("mount-a".to_string(), 2), ("mount-b".to_string(), 1)]);
        assert!(!queue_write_accepted(&seqs, Some("mount-a"), Some(1)), "a late mount-a save stays stale");
        record_queue_client_seq(&mut seqs, "mount-a", 3);
        assert_eq!(
            seqs,
            vec![("mount-b".to_string(), 1), ("mount-a".to_string(), 3)],
            "a rewrite moves its client to the most recent end"
        );
        assert!(!queue_write_accepted(&seqs, Some("mount-b"), Some(1)), "mount-b keeps its own sequence");

        for index in 0..7 {
            record_queue_client_seq(&mut seqs, &format!("mount-c{index}"), 1);
        }
        assert_eq!(seqs.len(), MAX_QUEUE_CLIENT_SEQS, "the ninth client evicts the least recently written");
        assert_eq!(seqs.first().map(|(id, _)| id.as_str()), Some("mount-a"), "mount-b left first");
        assert_eq!(queue_client_seq(&seqs, "mount-b"), None);
        assert!(queue_write_accepted(&seqs, Some("mount-b"), Some(1)), "an evicted client starts over");
        assert!(!queue_write_accepted(&seqs, Some("mount-a"), Some(3)), "mount-a is still remembered");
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
            key: "music:alice".to_string(),
            username: "alice".to_string(),
            track_id: track.to_string(),
            client: client.to_string(),
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch: store.epoch("music:alice"),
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
            key: "music:alice".to_string(),
            username: "alice".to_string(),
            track_id: "song-2".to_string(),
            played_at_ms: 42,
            submission: true,
            epoch: 0,
        });
        let recorded = events.lock().expect("hook lock").clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].played_at_ms, 42);
        assert!(recorded[0].submission);
    }

    #[test]
    fn fire_scrobble_keeps_the_captured_epoch() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        store.set_scrobble_hook(Some(Arc::new(RecordingHook { events: Arc::clone(&events) })));
        store.fire_scrobble(&ScrobbleEvent {
            key: "music:alice".to_string(),
            username: "alice".to_string(),
            track_id: "song-2".to_string(),
            played_at_ms: 42,
            submission: true,
            epoch: 7,
        });
        let recorded = events.lock().expect("hook lock").clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].epoch, 7, "the hook receives the epoch captured at acceptance");
    }

    #[tokio::test(start_paused = true)]
    async fn disk_listing_cache_reuses_the_scan_until_the_ttl_passes() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "music:bob");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let bob = UserStateData { username: "bob".to_string(), version: 1, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&bob).expect("bob json")).expect("bob file");

        let first = store.disk_snapshots_cached().await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.version, 1);
        assert_eq!(store.disk_read_count(), 1);

        let mut changed = UserStateData { username: "bob".to_string(), version: 2, ..UserStateData::default() };
        changed.starred.insert("song-1".to_string(), 100);
        std::fs::write(&path, serde_json::to_vec(&changed).expect("changed json")).expect("changed file");

        let second = store.disk_snapshots_cached().await;
        assert_eq!(second[0].1.version, 1);
        assert_eq!(store.disk_read_count(), 1);

        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        let third = store.disk_snapshots_cached().await;
        assert_eq!(third[0].1.version, 2);
        assert_eq!(store.disk_read_count(), 2);
    }

    #[tokio::test]
    async fn unconfigured_key_calls_leave_no_entry_behind() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        let has_entry = |store: &SubsonicUserState| store.users.lock().expect("users lock").contains_key("music:alice");
        assert!(!has_entry(&store), "removal drops the entry");
        assert!(matches!(store.snapshot("music:alice").await, Err(UserStateError::Retired)), "snapshot retired");
        assert!(!has_entry(&store), "snapshot leaves no zombie entry");
        assert!(matches!(store.read("music:alice", |_| ()).await, Err(UserStateError::Retired)), "read retired");
        assert!(!has_entry(&store), "read leaves no zombie entry");
        assert!(
            matches!(store.update("music:alice", |_| Ok(())).await, Err(UserStateError::Retired)),
            "update retired"
        );
        assert!(!has_entry(&store), "update leaves no zombie entry");
        assert!(matches!(store.flush_user("music:alice").await, Err(UserStateError::Retired)), "flush retired");
        assert!(!has_entry(&store), "flush leaves no zombie entry");
        assert!(
            matches!(store.read_if_epoch("music:alice", 0, |_| ()).await, Err(UserStateError::Retired)),
            "read_if_epoch retired"
        );
        assert!(!has_entry(&store), "read_if_epoch leaves no zombie entry");
        assert!(
            matches!(store.update_if_epoch("music:alice", 0, |_| Ok(())).await, Err(UserStateError::Retired)),
            "update_if_epoch retired"
        );
        assert!(!has_entry(&store), "update_if_epoch leaves no zombie entry");
    }

    #[tokio::test]
    async fn update_that_races_removal_is_rejected() {
        use std::future::Future as _;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeDataLock);
        let mut pending = std::pin::pin!(store.update("music:alice", |data| {
            data.starred.insert("song-2".to_string(), 200);
            Ok(())
        }));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            let _ = pending.as_mut().poll(&mut context);
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "update parks before the data lock");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        hold.release();
        let mut result = None;
        for _ in 0..5000 {
            if let std::task::Poll::Ready(outcome) = pending.as_mut().poll(&mut context) {
                result = Some(outcome);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let result = result.expect("update finishes");
        assert!(matches!(result, Err(UserStateError::Retired)), "racing update is rejected: {result:?}");
    }

    #[tokio::test]
    async fn read_that_races_removal_is_rejected() {
        use std::future::Future as _;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeDataLock);
        let mut pending = std::pin::pin!(store.read("music:alice", |data| data.starred.clone()));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            let _ = pending.as_mut().poll(&mut context);
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "read parks before the data lock");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        hold.release();
        let mut result = None;
        for _ in 0..5000 {
            if let std::task::Poll::Ready(outcome) = pending.as_mut().poll(&mut context) {
                result = Some(outcome);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let result = result.expect("read finishes");
        assert!(matches!(result, Err(UserStateError::Retired)), "racing read is rejected: {result:?}");
    }

    #[tokio::test]
    async fn find_playlist_owner_uses_loaded_state_without_a_disk_scan() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.playlists.push(super::PlaylistData {
                    id: "pl-1".to_string(),
                    name: "Mix".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 2,
                    entries: vec!["song-1".to_string()],
                    source_url: None,
                });
                Ok(())
            })
            .await
            .expect("commit");
        let found = store.find_playlist_owner("pl-1").expect("owner found");
        assert_eq!(found.0, "alice");
        assert_eq!(found.1.name, "Mix");
        assert!(store.find_playlist_owner("pl-nope").is_none());
        assert_eq!(store.disk_read_count(), 0);
    }

    #[tokio::test]
    async fn removed_key_state_fails_closed() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        assert!(store.snapshot("music:alice").await.is_err(), "unconfigured snapshot must fail");
        assert!(
            store
                .update("music:alice", |data| {
                    data.starred.insert("song-2".to_string(), 200);
                    Ok(())
                })
                .await
                .is_err(),
            "unconfigured update must fail"
        );
        assert!(store.flush_user("music:alice").await.is_err(), "unconfigured flush must fail");
        let kept: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "music:alice")).expect("kept state file"))
                .expect("state json");
        assert_eq!(kept.version, 1, "the kept file was not rewritten after the removal");
        assert!(!kept.starred.contains_key("song-2"));
    }

    #[tokio::test]
    async fn unconfigured_never_loaded_key_fails_closed() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        assert!(store.snapshot("music:ghost").await.is_err(), "unconfigured ghost snapshot must fail");
        assert!(
            store
                .update("music:ghost", |data| {
                    data.starred.insert("song-1".to_string(), 100);
                    Ok(())
                })
                .await
                .is_err(),
            "unconfigured ghost update must fail"
        );
    }

    #[tokio::test]
    async fn version_overflow_resets_and_persists() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let store = test_store(dir.path());
        let loaded = store.snapshot("music:alice").await.expect("snapshot at max version");
        assert_eq!(loaded.version, u64::MAX);
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit past max version");
        let after = store.snapshot("music:alice").await.expect("snapshot after overflow");
        assert_eq!(after.version, 1, "overflow resets version to 1");
        store.flush_user("music:alice").await.expect("flush after overflow");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 1, "reset version reaches disk");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let after = store.snapshot("music:alice").await.expect("snapshot after second commit");
        assert_eq!(after.version, 2);
        store.flush_user("music:alice").await.expect("second flush");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 2);
    }

    #[tokio::test]
    async fn stale_flush_snapshot_does_not_mark_the_rollover_version_persisted() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let store = test_store(dir.path());
        let loaded = store.snapshot("music:alice").await.expect("snapshot at max version");
        assert_eq!(loaded.version, u64::MAX);
        // A flush snapshot captured before the rollover, like a
        // debounced flush captures it.
        let entry = store.entry_for("music:alice");
        let stale = FlushSnapshot { generation: 0, version: u64::MAX, data: loaded.clone() };
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        persist_snapshot(&store.storage_dir, &entry, "music:alice", "alice", &stale).await.expect("stale persist");
        assert_eq!(entry.persisted_marker(), (1, 0), "pre-rollover snapshot must not mark the new version persisted");
        store.flush_user("music:alice").await.expect("flush current state");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 2);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        assert_eq!(on_disk.starred.get("song-2"), Some(&200));
    }

    #[tokio::test]
    async fn explicit_flush_across_a_rollover_persists_the_latest_version() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let store = Arc::new(test_store(dir.path()));
        assert_eq!(store.snapshot("music:alice").await.expect("snapshot").version, u64::MAX);
        let entry = store.entry_for("music:alice");
        let guard = entry.write_lock.lock().await;
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        drop(guard);
        flush.await.expect("flush task").expect("explicit flush persists");
        let memory = store.snapshot("music:alice").await.expect("snapshot after flush");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, memory.version, "disk holds the in-memory version");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    }

    #[test]
    fn now_playing_caps_per_user_and_total() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let extra_users: Vec<String> = (0..10).map(|index| format!("user-{index}")).collect();
        let mut accounts: Vec<(&str, Option<&str>)> = vec![("alice", Some("alice")), ("bob", Some("bob"))];
        accounts.extend(extra_users.iter().map(|name| (name.as_str(), Some(name.as_str()))));
        store.seed_accounts_for_test(&accounts);
        let entry = |username: &str, client: &str| {
            let key = format!("music:{username}");
            NowPlayingEntry {
                key: key.clone(),
                username: username.to_string(),
                track_id: "song-1".to_string(),
                client: client.to_string(),
                player_id: 0,
                started_ms: 1000,
                expires_at_ms: 4_000_000_000_000,
                epoch: store.epoch(&key),
            }
        };
        for index in 0..150 {
            store.set_now_playing(entry("alice", &format!("client-{index}")));
        }
        let entries = store.now_playing_entries();
        assert_eq!(entries.iter().filter(|item| item.username == "alice").count(), 100, "per-user cap");
        for user_index in 0..9 {
            for index in 0..100 {
                store.set_now_playing(entry(&format!("user-{user_index}"), &format!("client-{index}")));
            }
        }
        let entries = store.now_playing_entries();
        assert_eq!(entries.len(), 1000, "total cap");
        store.set_now_playing(entry("user-9", "client-0"));
        let entries = store.now_playing_entries();
        assert_eq!(entries.len(), 1000, "total cap holds on insert past it");
        assert_eq!(entries.iter().filter(|item| item.username == "user-9").count(), 1);
        assert!(
            !entries.iter().any(|item| item.username == "alice" && item.client == "client-50"),
            "oldest entry evicted first"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_token_flushes_without_the_delay() {
        let dir = TempDir::new().expect("temp dir");
        let token = tokio_util::sync::CancellationToken::new();
        let store = SubsonicUserState {
            storage_dir: dir.path().to_path_buf(),
            users: std::sync::Mutex::new(std::collections::HashMap::new()),
            retired_entries: std::sync::Mutex::new(std::collections::HashMap::new()),
            write_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            accounts: std::sync::Mutex::new(super::MusicAccounts::default()),
            now_playing: std::sync::Mutex::new(Vec::new()),
            scrobble_hook: std::sync::Mutex::new(None),
            lastfm_pending: std::sync::Mutex::new(std::collections::HashMap::new()),
            shutdown: Some(token.clone()),
            disk_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            disk_listing_cache: std::sync::Mutex::new(None),
            disk_listing_generation: std::sync::atomic::AtomicU64::new(0),
            disk_reads: std::sync::atomic::AtomicU64::new(0),
            epochs: std::sync::Mutex::new(std::collections::HashMap::new()),
            incarnations: std::sync::atomic::AtomicU64::new(0),
            lastfm_attempts: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            test_load_hold: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_disk_listing: std::sync::Mutex::new(None),
        };
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        assert!(!user_file(dir.path(), "music:alice").exists(), "flush waits behind the delay");
        token.cancel();
        let mut flushed = false;
        for _ in 0..2000 {
            if user_file(dir.path(), "music:alice").exists() {
                flushed = true;
                break;
            }
            tokio::time::advance(std::time::Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        assert!(flushed, "token cancel wakes the debounced flush");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "music:alice")).expect("state file"))
                .expect("state json");
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn epoch_changes_on_removal_and_stale_commits_are_rejected() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let first_epoch = store.epoch("music:alice");
        store
            .update_if_epoch("music:alice", first_epoch, |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit at current epoch");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        let second_epoch = store.epoch("music:alice");
        assert_ne!(second_epoch, first_epoch, "removal and re-add assigns a fresh incarnation");
        assert!(second_epoch > first_epoch, "incarnation ids only grow");
        let stale = store
            .update_if_epoch("music:alice", first_epoch, |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await;
        assert!(matches!(stale, Err(UserStateError::Stale)), "old epoch commit rejected: {stale:?}");
        store
            .update_if_epoch("music:alice", second_epoch, |data| {
                data.starred.insert("song-3".to_string(), 300);
                Ok(())
            })
            .await
            .expect("commit at recreated epoch");
        let fresh = store.snapshot("music:alice").await.expect("snapshot");
        assert!(!fresh.starred.contains_key("song-2"), "stale commit stored nothing");
        assert_eq!(fresh.starred.get("song-3"), Some(&300));
        assert!(!fresh.starred.contains_key("song-1"), "recreated user inherits no stars");
    }

    #[tokio::test]
    async fn now_playing_insert_with_a_stale_epoch_is_dropped() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let entry = |epoch: u64| NowPlayingEntry {
            key: "music:alice".to_string(),
            username: "alice".to_string(),
            track_id: "song-1".to_string(),
            client: "phone".to_string(),
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch,
        };
        let predecessor_epoch = store.epoch("music:alice");
        store.set_now_playing(entry(predecessor_epoch));
        assert_eq!(store.now_playing_entries().len(), 1, "entry of the current epoch lands");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        assert!(store.now_playing_entries().is_empty(), "removal drops the entries");
        assert_ne!(store.epoch("music:alice"), predecessor_epoch, "recreation assigns a fresh incarnation");
        store.set_now_playing(entry(predecessor_epoch));
        assert!(store.now_playing_entries().is_empty(), "insert of the old incarnation is dropped");
        store.set_now_playing(entry(store.epoch("music:alice")));
        assert_eq!(store.now_playing_entries().len(), 1, "entry of the new epoch lands");
    }

    #[tokio::test]
    async fn lastfm_attempts_never_repeat_across_recreation() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let (first_attempt, first_epoch) = store.begin_lastfm_auth("music:alice").await.expect("first begin");
        let (bob_attempt, _) = store.begin_lastfm_auth("music:bob").await.expect("bob begin");
        assert_eq!(bob_attempt, first_attempt + 1, "attempts come from one store-wide counter");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        let (second_attempt, second_epoch) = store.begin_lastfm_auth("music:alice").await.expect("second begin");
        assert_eq!(second_attempt, bob_attempt + 1, "recreated user never reuses an attempt number");
        assert_ne!(second_epoch, first_epoch);
        let pending_epoch = store.epoch("music:alice");
        assert_eq!(pending_epoch, second_epoch);
    }

    #[tokio::test]
    async fn account_without_music_id_has_no_music_state_access() {
        let dir = TempDir::new().expect("temp dir");
        // A username-keyed file sits on disk for alice, who carries
        // no music id in this store.
        let username_path = user_file_for_key(dir.path(), "alice");
        std::fs::create_dir_all(username_path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData {
            username: "alice".to_string(),
            version: 3,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            ..UserStateData::default()
        };
        let stored_bytes = serde_json::to_vec(&stored).expect("stored json");
        std::fs::write(&username_path, &stored_bytes).expect("state file");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", None), ("bob", Some("bob"))]);

        assert_eq!(store.key_for_username("alice"), None, "an account without a music id has no state key");
        assert!(
            matches!(store.snapshot("alice").await, Err(UserStateError::Retired)),
            "no state loads through the username"
        );
        assert!(
            matches!(store.snapshot("music:alice").await, Err(UserStateError::Retired)),
            "no state loads through a key the account does not carry"
        );
        let listing = store.disk_snapshots().await;
        assert!(listing.is_empty(), "the username-keyed file stays out of the listing: {listing:?}");
        assert_eq!(
            std::fs::read(&username_path).expect("username-keyed file stays"),
            stored_bytes,
            "the username-keyed file is untouched"
        );
        let bob = store.snapshot("music:bob").await.expect("bob loads");
        assert_eq!(bob.version, 0, "an account with a music id starts empty beside the stale file");
    }

    #[tokio::test]
    async fn music_id_rename_keeps_state_and_shows_current_name() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("id-1")), ("bob", Some("bob"))]);
        store
            .update("music:id-1", |data| {
                data.starred.insert("song-1".to_string(), 100);
                data.listenbrainz_token = Some("lb-secret".to_string());
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:id-1").await.expect("flush");
        let music_path = user_file_for_key(dir.path(), "music:id-1");
        assert!(music_path.exists(), "music id account writes its own file");
        assert!(!user_file(dir.path(), "alice").exists(), "no username-keyed file for a music id account");

        store.seed_accounts_for_test(&[("alice2", Some("id-1")), ("bob", Some("bob"))]);
        let renamed = store.snapshot("music:id-1").await.expect("renamed account loads");
        assert_eq!(renamed.username, "alice2");
        assert_eq!(renamed.starred.get("song-1"), Some(&100), "rename keeps the stars");
        assert_eq!(renamed.listenbrainz_token.as_deref(), Some("lb-secret"), "rename keeps scrobbling");
        assert_eq!(store.usernames(), vec!["alice2".to_string()], "listing shows only the new name");

        let fresh = SubsonicUserState::open(dir.path().to_path_buf(), None);
        fresh.seed_accounts_for_test(&[("alice2", Some("id-1")), ("bob", Some("bob"))]);
        let listing = fresh.disk_snapshots().await;
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].0, "alice2", "disk listing shows the current username");
        assert_eq!(listing[0].1.username, "alice2");
    }

    #[tokio::test]
    async fn recreated_music_id_starts_empty_and_old_file_stays_on_disk() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("id-1")), ("bob", Some("bob"))]);
        store
            .update("music:id-1", |data| {
                data.starred.insert("song-1".to_string(), 100);
                data.listenbrainz_token = Some("lb-secret".to_string());
                data.lastfm = Some(super::LastFmSessionData {
                    session_key: "lf-secret".to_string(),
                    username: "lfalice".to_string(),
                });
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:id-1").await.expect("flush");
        let old_path = user_file_for_key(dir.path(), "music:id-1");
        assert!(old_path.exists());

        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        assert!(matches!(store.snapshot("music:id-1").await, Err(UserStateError::Retired)), "old key fails closed");
        assert!(old_path.exists(), "a removed id-keyed file stays on disk, unreachable behind its random id");

        store.seed_accounts_for_test(&[("alice", Some("id-2")), ("bob", Some("bob"))]);
        let fresh = store.snapshot("music:id-2").await.expect("recreated account loads");
        assert!(fresh.starred.is_empty(), "recreated account inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None, "recreated account inherits no ListenBrainz token");
        assert!(fresh.lastfm.is_none(), "recreated account inherits no Last.fm session");
    }

    #[tokio::test]
    async fn sync_never_deletes_or_moves_files() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("carol", Some("id-1"))]);
        for key in ["music:alice", "music:id-1", "ghost"] {
            let path = user_file_for_key(dir.path(), key);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
            std::fs::write(&path, b"{}").expect("state file");
        }
        // A username-keyed file for alice sits beside her id-keyed
        // file. It belongs to no key and must never be read or moved.
        let username_path = user_file_for_key(dir.path(), "alice");
        let stale = UserStateData {
            username: "alice".to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            ..UserStateData::default()
        };
        let stale_bytes = serde_json::to_vec(&stale).expect("stale json");
        std::fs::write(&username_path, &stale_bytes).expect("username-keyed file");
        let alice_sidecar = {
            let mut name = user_file(dir.path(), "music:alice").into_os_string();
            name.push(".corrupt-1");
            PathBuf::from(name)
        };
        std::fs::write(&alice_sidecar, b"evidence").expect("alice sidecar");
        let ghost_path = user_file_for_key(dir.path(), "ghost");

        // Removing every account deletes and moves nothing: the
        // id-keyed files, the sidecar, the username-keyed file and
        // the never-configured ghost file all stay put.
        store.seed_accounts_for_test(&[]);
        assert!(user_file(dir.path(), "music:alice").exists(), "the removed id-keyed file stays on disk");
        assert!(alice_sidecar.exists(), "the sidecar stays put");
        assert_eq!(
            std::fs::read(&username_path).expect("username-keyed file stays"),
            stale_bytes,
            "the username-keyed file is untouched"
        );
        assert!(user_file_for_key(dir.path(), "music:id-1").exists(), "the removed carol file stays on disk");
        assert!(ghost_path.exists(), "an unconfigured file stays on disk");

        // A re-added account under the same id loads its id-keyed
        // file again; the username-keyed file beside it is ignored.
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let fresh = store.snapshot("music:alice").await.expect("re-added account loads");
        assert_eq!(fresh.version, 0);
        assert!(fresh.starred.is_empty(), "the username-keyed file is never read");
    }

    #[tokio::test]
    async fn delete_state_waits_for_an_in_flight_flush_and_removes_the_file() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let path = user_file(dir.path(), "music:alice");
        assert!(path.exists(), "the first flush wrote the file");

        // Hold the entry write lock like a flush writing right now,
        // queue a second flush behind it, then run the delete the
        // way the endpoint does: sync the account away, delete its
        // state. The delete must wait for both writers and still
        // leave no file behind.
        let entry = store.entry_for("music:alice");
        let guard = entry.write_lock.lock().await;
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        let delete_store = Arc::clone(&store);
        let delete = tokio::spawn(async move { delete_store.delete_state_for_key("music:alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!delete.is_finished(), "the delete waits for the in-flight flush");
        // The flush queued first writes its version, then the
        // delete acquires the lock, retires the entry, and unlinks.
        drop(guard);
        let _ = flush.await.expect("flush task");
        delete.await.expect("delete task");
        assert!(!path.exists(), "no state file survives the delete, admitted flush included");
        assert!(store.snapshot("music:alice").await.is_err(), "the deleted key stays unconfigured");
        let leftovers: Vec<PathBuf> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("users dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|candidate| {
                let name = candidate.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                name.starts_with(&format!("{}.json", super::state_stem("music:alice")))
            })
            .collect();
        // The delete removes the main file and every sidecar of
        // the key, including anything a racing flush published.
        assert!(leftovers.is_empty(), "no alice state or sidecar remains: {leftovers:?}");
    }

    #[tokio::test]
    async fn admitted_flush_publishes_before_the_delete_unlinks() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let path = user_file(dir.path(), "music:alice");
        assert!(path.exists(), "the first flush wrote the file");

        // Park an admitted flush after its retired check, with the
        // write lock held and the atomic write still pending. The
        // delete the endpoint runs after the sync must wait for the
        // lock, then unlink the file the flush publishes.
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks before the atomic write");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        let delete_store = Arc::clone(&store);
        let delete = tokio::spawn(async move { delete_store.delete_state_for_key("music:alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!delete.is_finished(), "the delete waits for the admitted flush");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 1, "the parked flush has not published yet");
        hold.release();
        flush.await.expect("flush task").expect("admitted flush writes");
        delete.await.expect("delete task");
        assert!(!path.exists(), "the delete unlinks the file the admitted flush published");
        assert!(store.snapshot("music:alice").await.is_err(), "the deleted key stays unconfigured");
        let leftovers: Vec<PathBuf> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("users dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|candidate| {
                let name = candidate.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                name.starts_with(&format!("{}.json", super::state_stem("music:alice")))
            })
            .collect();
        assert!(leftovers.is_empty(), "no alice state or sidecar remains: {leftovers:?}");
    }

    #[tokio::test]
    async fn reactivated_key_loads_only_after_the_retired_writer_flushes() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");

        // Park an admitted flush after its retired check, then run
        // two reloads: the first removes the key, the second adds
        // the same music id back. The load of the reactivated key
        // must wait for the retired writer like the delete does.
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks before the atomic write");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let load_store = Arc::clone(&store);
        let load = tokio::spawn(async move { load_store.snapshot("music:alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!load.is_finished(), "the reactivated key waits for the retired writer");
        hold.release();
        flush.await.expect("flush task").expect("admitted flush writes");
        let loaded = load.await.expect("load task").expect("reactivated key loads");
        assert_eq!(loaded.version, 2, "the load sees the flushed version");
        assert_eq!(loaded.starred.get("song-2"), Some(&200), "the load sees the flushed star");
    }

    #[tokio::test]
    async fn disk_listing_cache_invalidates_when_a_key_is_added() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        for (key, username) in [("music:alice", "alice"), ("music:bob", "bob")] {
            let path = user_file(dir.path(), key);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
            let data = UserStateData { username: username.to_string(), version: 1, ..UserStateData::default() };
            std::fs::write(&path, serde_json::to_vec(&data).expect("state json")).expect("state file");
        }
        let first = store.disk_snapshots_cached().await;
        let first_names: Vec<&str> = first.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(first_names, vec!["alice"], "bob is not configured yet");

        // Bob joins without any removal or rename. The cached
        // listing must not hide his existing file until the TTL.
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        let second = store.disk_snapshots_cached().await;
        let second_names: Vec<&str> = second.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(second_names, vec!["alice", "bob"], "adding a key invalidates the cached listing");
    }

    #[tokio::test]
    async fn disk_listing_shows_only_configured_accounts() {
        let dir = TempDir::new().expect("temp dir");
        let write_file = |key: &str, username: &str| {
            let path = user_file(dir.path(), key);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
            let data = UserStateData {
                username: username.to_string(),
                version: 1,
                playlists: vec![super::PlaylistData {
                    id: format!("pl-{username}"),
                    name: "Mix".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 2,
                    entries: Vec::new(),
                    source_url: None,
                }],
                ..UserStateData::default()
            };
            std::fs::write(&path, serde_json::to_vec(&data).expect("state json")).expect("state file");
            path
        };
        write_file("music:alice", "alice");
        let ghost_path = write_file("ghost", "ghost");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let listing = store.disk_snapshots().await;
        assert_eq!(listing.len(), 1, "only the configured account lists");
        assert_eq!(listing[0].0, "alice");
        assert_eq!(listing[0].1.playlists[0].id, "pl-alice");
        assert!(ghost_path.exists(), "listing alone deletes nothing");
    }

    #[test]
    fn recent_plays_serialize_as_compact_arrays() {
        let mut data = UserStateData { username: "alice".to_string(), ..UserStateData::default() };
        data.record_recent_play("song-1", 1000);
        let encoded = serde_json::to_string(&data).expect("state json");
        assert!(encoded.contains("\"recent_plays\":[[\"song-1\",1000]]"), "compact arrays: {encoded}");
    }

    #[test]
    fn backdated_plays_sort_by_time_before_trimming() {
        let mut data = UserStateData::default();
        data.record_recent_play("b", 2000);
        data.record_recent_play("a", 1000);
        assert_eq!(data.recent_plays, [("a".to_string(), 1000), ("b".to_string(), 2000)]);
        let mut capped = UserStateData::default();
        for index in 0..1500_i64 {
            capped.record_recent_play(&format!("track-{index}"), index + 1000);
        }
        capped.record_recent_play("backdated", 1);
        assert_eq!(capped.recent_plays.len(), 1500);
        assert_eq!(capped.recent_plays.first(), Some(&("track-0".to_string(), 1000)));
        assert_eq!(capped.recent_plays.last(), Some(&("track-1499".to_string(), 2499)));
        assert!(!capped.recent_plays.iter().any(|(id, _)| id == "backdated"));
    }

    #[test]
    fn recent_plays_cap_keeps_the_newest_in_order() {
        let mut data = UserStateData::default();
        for index in 0..1505_i64 {
            data.record_recent_play(&format!("track-{index}"), index);
        }
        assert_eq!(data.recent_plays.len(), 1500);
        assert_eq!(data.recent_plays.first(), Some(&("track-5".to_string(), 5)));
        assert_eq!(data.recent_plays.last(), Some(&("track-1504".to_string(), 1504)));
    }

    #[tokio::test]
    async fn state_file_without_recent_plays_loads_with_an_empty_list() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(&path, br#"{"username":"alice","version":3,"starred":{"song-9":900}}"#).expect("state file");
        let loaded = store.snapshot("music:alice").await.expect("old file loads");
        assert_eq!(loaded.version, 3);
        assert_eq!(loaded.starred.get("song-9"), Some(&900));
        assert!(loaded.recent_plays.is_empty(), "missing field loads empty: {:?}", loaded.recent_plays);
    }
}
