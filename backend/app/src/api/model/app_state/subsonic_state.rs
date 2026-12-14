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
    collections::{HashMap, HashSet},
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
    /// Counter of started `Last.fm` authorizations. A callback commits
    /// only when the attempt it was bound to still equals this value.
    #[serde(default)]
    pub lastfm_auth_attempt: u64,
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
            .finish()
    }
}

/// One pending `Last.fm` authorization. In memory only, keyed by the
/// token `Last.fm` redirects back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLastFmAuth {
    pub username: String,
    pub expires_at_ms: i64,
    pub attempt: u64,
    pub epoch: u64,
}

/// One scrobble, handed to the registered hook after the state commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrobbleEvent {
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
    pub username: String,
    pub track_id: String,
    pub client: String,
    pub player_id: i64,
    pub started_ms: i64,
    /// Moment after which this entry counts as expired and the next
    /// update prunes it.
    pub expires_at_ms: i64,
    /// Incarnation epoch of the user when the entry was accepted.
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
    /// The user was deleted. State work for a tombstoned name fails
    /// until the user is created again.
    Retired,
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
            Self::Retired => write!(f, "user state was retired"),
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
    /// Set when the user was deleted. A delayed flush of a retired
    /// entry must never recreate its file.
    retired: AtomicBool,
    write_lock: tokio::sync::Mutex<()>,
}

impl UserEntry {
    fn new() -> Self {
        Self {
            data: Mutex::new(UserStateData::default()),
            loaded: AtomicBool::new(false),
            persisted: Mutex::new((0, 0)),
            rollover_generation: AtomicU64::new(0),
            flush_generation: AtomicU64::new(0),
            retired: AtomicBool::new(false),
            write_lock: tokio::sync::Mutex::new(()),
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

/// One scheduled music state deletion. A deletion for a newly
/// added user lifts the tombstone again once it succeeds; a
/// deletion for a removed account keeps the tombstone.
struct PendingDelete {
    lift_tombstone: bool,
    generation: u64,
}

/// One point where a test parks one user's call until it releases
/// the hold. Test builds only.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TestGatePoint {
    /// Inside the first state load of one user.
    Load,
    /// In `read` and `update`, after loading and before the data lock.
    BeforeDataLock,
    /// In the pending-delete retry, after the files went away and
    /// before the delete finishes.
    BeforeRetryFinish,
    /// In the api-proxy reload, after the added users are prepared
    /// and before the new config is published.
    BeforePublish,
}

/// A test hold on one user at one gate point. The call that reaches
/// the gate counts itself in `entered` and waits for `release`.
#[cfg(test)]
pub struct TestLoadHold {
    username: String,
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
    users: Mutex<HashMap<String, Arc<UserEntry>>>,
    now_playing: Mutex<Vec<NowPlayingEntry>>,
    scrobble_hook: Mutex<Option<Arc<dyn ScrobbleHook>>>,
    lastfm_pending: Mutex<HashMap<String, PendingLastFmAuth>>,
    shutdown: Option<CancellationToken>,
    disk_cache: Mutex<HashMap<PathBuf, CachedDiskSnapshot>>,
    disk_listing_cache: DiskListingCache,
    disk_listing_generation: AtomicU64,
    disk_reads: AtomicU64,
    epochs: Mutex<HashMap<String, u64>>,
    tombstones: Mutex<HashSet<String>>,
    pending_deletes: Mutex<HashMap<String, PendingDelete>>,
    pending_delete_generation: AtomicU64,
    lastfm_attempts: AtomicU64,
    accepted_users: Mutex<Option<HashSet<String>>>,
    accepted_write_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    test_load_hold: Mutex<Option<Arc<TestLoadHold>>>,
    #[cfg(test)]
    test_disk_listing: Mutex<Option<Vec<(String, UserStateData)>>>,
}

impl SubsonicUserState {
    /// A store over files below the directory the provider returns at
    /// creation time. Later answers of the provider do not move it.
    pub fn new(storage_dir: impl Fn() -> PathBuf + Send + Sync + 'static) -> Self {
        Self::open(storage_dir(), None, HashSet::new())
    }

    /// A store bound to the storage directory of the config at
    /// creation time. It flushes pending writes when `shutdown` cancels.
    pub fn for_app_config(app_config: &Arc<crate::model::AppConfig>, shutdown: Option<CancellationToken>) -> Arc<Self> {
        let config_users: HashSet<String> = app_config.api_proxy.load().as_ref().map_or_else(HashSet::new, |proxy| {
            proxy.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.clone())).collect()
        });
        Arc::new(Self::open(app_config.resolve_storage_dir(), shutdown, config_users))
    }

    fn open(storage_dir: PathBuf, shutdown: Option<CancellationToken>, config_users: HashSet<String>) -> Self {
        let accepted_users = load_accepted_registry(&storage_dir, config_users);
        Self {
            storage_dir,
            users: Mutex::new(HashMap::new()),
            now_playing: Mutex::new(Vec::new()),
            scrobble_hook: Mutex::new(None),
            lastfm_pending: Mutex::new(HashMap::new()),
            shutdown,
            disk_cache: Mutex::new(HashMap::new()),
            disk_listing_cache: Mutex::new(None),
            disk_listing_generation: AtomicU64::new(0),
            disk_reads: AtomicU64::new(0),
            epochs: Mutex::new(HashMap::new()),
            tombstones: Mutex::new(HashSet::new()),
            pending_deletes: Mutex::new(HashMap::new()),
            pending_delete_generation: AtomicU64::new(0),
            lastfm_attempts: AtomicU64::new(u64::try_from(now_ms()).unwrap_or(0)),
            accepted_users: Mutex::new(accepted_users),
            accepted_write_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_load_hold: Mutex::new(None),
            #[cfg(test)]
            test_disk_listing: Mutex::new(None),
        }
    }

    /// The path of the accepted-users registry of this store.
    fn accepted_path(&self) -> PathBuf { accepted_registry_path(&self.storage_dir) }

    /// Whether the incarnation of `username` was accepted for state
    /// access. An unaccepted name answers like a tombstone. An
    /// install without a registry file starts with exactly the
    /// configured users accepted; state files of other names stay
    /// unaccepted until they are prepared as new users.
    pub fn is_accepted_user(&self, username: &str) -> bool {
        match &*lock(&self.accepted_users) {
            Some(users) => users.contains(username),
            None => false,
        }
    }

    /// Rewrites the accepted-users registry from the current set
    /// with `apply` applied, then swaps the in-memory set. The
    /// in-memory set changes only after the write succeeded, so a
    /// failed write keeps the previous acceptance decision.
    async fn update_accepted_users(&self, apply: impl FnOnce(&mut HashSet<String>)) -> Result<(), UserStateError> {
        let _guard = self.accepted_write_lock.lock().await;
        let mut next = lock(&self.accepted_users).clone().unwrap_or_default();
        apply(&mut next);
        let mut sorted: Vec<String> = next.iter().cloned().collect();
        sorted.sort();
        let body = serde_json::to_vec(&AcceptedUsersFile { users: sorted })
            .map_err(|err| UserStateError::Io(format!("could not encode music user registry: {err}")))?;
        let path = self.accepted_path();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| UserStateError::Io(format!("could not create {}: {err}", parent.display())))?;
        }
        write_file_atomic_owner_only(&path, &body).await.map_err(|err| {
            UserStateError::Io(format!("could not write music user registry {}: {err}", path.display()))
        })?;
        *lock(&self.accepted_users) = Some(next);
        Ok(())
    }

    /// Test helper: marks the given names accepted in memory, like
    /// a startup above a registry that holds them, so later
    /// registry writes build on this set.
    #[cfg(test)]
    pub fn seed_accepted_for_test(&self, names: &[&str]) {
        let mut accepted = lock(&self.accepted_users).clone().unwrap_or_default();
        accepted.extend(names.iter().copied().map(str::to_string));
        *lock(&self.accepted_users) = Some(accepted);
    }

    /// Drops every accepted name that is not a candidate and accepts
    /// the candidates. Callers run this after every candidate was
    /// prepared, so a failed preparation never reaches this point.
    pub async fn retain_accepted_users(&self, candidates: &[String]) -> Result<(), UserStateError> {
        let keep: HashSet<String> = candidates.iter().cloned().collect();
        self.update_accepted_users(|users| {
            users.retain(|name| keep.contains(name));
            users.extend(keep);
        })
        .await
    }

    /// Brings the acceptance of the startup candidates in line with
    /// the published config: an unaccepted candidate gets its stale
    /// state cleared and accepted, a failure keeps that name blocked
    /// and logs, and accepted names outside the candidates leave the
    /// registry. Other candidates start normally either way.
    pub async fn reconcile_startup_users(&self, candidates: &[String]) {
        let mut names: Vec<String> = candidates.to_vec();
        names.sort();
        names.dedup();
        let mut accepted_now: HashSet<String> =
            names.iter().filter(|name| self.is_accepted_user(name)).cloned().collect();
        for name in &names {
            if accepted_now.contains(name) {
                continue;
            }
            match self.prepare_new_user(name).await {
                Ok(()) => {
                    accepted_now.insert(name.clone());
                }
                Err(err) => log::error!(
                    "music state of startup user {name} stays blocked until its stale state can be cleared: {err}"
                ),
            }
        }
        let keep: HashSet<String> = names.iter().cloned().collect();
        if let Err(err) = self
            .update_accepted_users(|users| {
                users.retain(|name| keep.contains(name));
                users.extend(accepted_now.iter().cloned());
            })
            .await
        {
            log::error!("music user registry could not be updated at startup: {err}");
        }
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

    /// The incarnation epoch of one user. Retiring a user increments
    /// it; recreation never resets it.
    pub fn epoch(&self, username: &str) -> u64 {
        let mut epochs = lock(&self.epochs);
        *epochs.entry(username.to_string()).or_insert(0)
    }

    fn is_tombstoned(&self, username: &str) -> bool { lock(&self.tombstones).contains(username) }

    fn is_pending_delete(&self, username: &str) -> bool { lock(&self.pending_deletes).contains_key(username) }

    /// Whether the user is tombstoned or has a delete pending. Disk
    /// listings check this at use time, because a listing can land in
    /// the cache after the owner retired.
    pub fn is_tombstoned_or_pending(&self, username: &str) -> bool {
        self.is_tombstoned(username) || self.is_pending_delete(username)
    }

    /// Drops the mapped entry when it is still the entry a delete
    /// ran on. A successor entry stays untouched.
    fn drop_deleted_entry(&self, username: &str, entry: Option<&Arc<UserEntry>>) {
        let Some(entry) = entry else { return };
        let mut users = lock(&self.users);
        if users.get(username).is_some_and(|current| Arc::ptr_eq(current, entry)) {
            users.remove(username);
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

    /// Finishes one successful delete: the entry and the pending
    /// marker go, the caches clear, and a new user's tombstone
    /// lifts. A removed account keeps its tombstone. Only the
    /// delete that owns the current marker finishes it; a newer
    /// pending delete from a later retirement or creation stays
    /// untouched for its own finish.
    fn finish_pending_delete(
        &self,
        username: &str,
        lift_tombstone: bool,
        entry: Option<&Arc<UserEntry>>,
        generation: u64,
    ) {
        {
            let mut pending = lock(&self.pending_deletes);
            if pending.get(username).is_none_or(|delete| delete.generation != generation) {
                return;
            }
            pending.remove(username);
        }
        self.drop_deleted_entry(username, entry);
        if lift_tombstone {
            lock(&self.tombstones).remove(username);
        }
        lock(&self.disk_cache).remove(&self.user_path(username));
        self.invalidate_disk_listing();
    }

    /// Deletes the state files of one user. No std lock is held
    /// across the await; an existing entry serializes the delete
    /// against its writes through the write lock.
    async fn delete_state_files(&self, username: &str, entry: Option<&Arc<UserEntry>>) -> Result<(), UserStateError> {
        let path = self.user_path(username);
        let _guard = match entry {
            Some(entry) => Some(entry.write_lock.lock().await),
            None => None,
        };
        delete_user_state_files(&path).await
    }

    /// Retries every pending delete once, in name order. A creation
    /// retry accepts the name in the registry after its files are
    /// gone; a removal retry drops the name from the registry before
    /// it deletes. A failure logs a warning and keeps the pending
    /// marker for the next scan.
    async fn retry_pending_deletes(&self) {
        let pending: Vec<(String, bool, u64)> = {
            let pending = lock(&self.pending_deletes);
            let mut pending: Vec<(String, bool, u64)> =
                pending.iter().map(|(name, delete)| (name.clone(), delete.lift_tombstone, delete.generation)).collect();
            pending.sort();
            pending
        };
        for (username, lift_tombstone, generation) in pending {
            let entry = lock(&self.users).get(&username).cloned();
            let result = if lift_tombstone {
                match self.delete_state_files(&username, entry.as_ref()).await {
                    Ok(()) => {
                        self.update_accepted_users(|users| {
                            users.insert(username.clone());
                        })
                        .await
                    }
                    Err(err) => Err(err),
                }
            } else {
                match self
                    .update_accepted_users(|users| {
                        users.remove(&username);
                    })
                    .await
                {
                    Ok(()) => self.delete_state_files(&username, entry.as_ref()).await,
                    Err(err) => Err(err),
                }
            };
            match result {
                Ok(()) => {
                    #[cfg(test)]
                    self.test_gate(&username, TestGatePoint::BeforeRetryFinish).await;
                    // The finish rechecks the generation under the
                    // marker lock. A later prepare or retire owns a
                    // newer marker and completes its own delete.
                    self.finish_pending_delete(&username, lift_tombstone, entry.as_ref(), generation);
                }
                Err(err) => log::warn!("music state cleanup of user {username} is still blocked: {err}"),
            }
        }
    }

    /// Starts one user with empty music state. Any state files of an
    /// earlier account with the same name go first; only then does
    /// the registry accept the name and do the pending delete and
    /// the tombstone clear. A failure at any step keeps the name
    /// unaccepted and blocked across a restart as well; the pending
    /// delete retries on the next disk scan.
    pub async fn prepare_new_user(&self, username: &str) -> Result<(), UserStateError> {
        lock(&self.tombstones).insert(username.to_string());
        let generation = self.next_pending_generation();
        lock(&self.pending_deletes).insert(username.to_string(), PendingDelete { lift_tombstone: true, generation });
        let entry = lock(&self.users).get(username).cloned();
        if let Some(entry) = &entry {
            entry.retired.store(true, Ordering::SeqCst);
            entry.flush_generation.fetch_add(1, Ordering::SeqCst);
        }
        let path = self.user_path(username);
        lock(&self.disk_cache).remove(&path);
        self.invalidate_disk_listing();
        self.delete_state_files(username, entry.as_ref()).await?;
        self.update_accepted_users(|users| {
            users.insert(username.to_string());
        })
        .await?;
        self.finish_pending_delete(username, true, entry.as_ref(), generation);
        Ok(())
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

    /// The generation of one new pending delete. A finish may only
    /// complete the delete whose generation it captured, never a
    /// newer delete of a later retirement or creation.
    fn next_pending_generation(&self) -> u64 {
        loop {
            let generation = self.pending_delete_generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if generation != 0 {
                return generation;
            }
        }
    }

    /// Arms one test hold: from now on, calls of `username` park at
    /// `point` until the returned hold releases them. Test builds only.
    #[cfg(test)]
    pub fn arm_test_hold(&self, username: &str, point: TestGatePoint) -> Arc<TestLoadHold> {
        let (released, _) = tokio::sync::watch::channel(false);
        let hold =
            Arc::new(TestLoadHold { username: username.to_string(), point, entered: AtomicU64::new(0), released });
        *lock(&self.test_load_hold) = Some(Arc::clone(&hold));
        hold
    }

    /// Parks the caller at an armed test gate for this user and
    /// point. Without an armed hold this returns at once.
    #[cfg(test)]
    pub(crate) async fn test_gate(&self, username: &str, point: TestGatePoint) {
        let hold = {
            let armed = lock(&self.test_load_hold);
            armed.as_ref().filter(|hold| hold.username == username && hold.point == point).map(Arc::clone)
        };
        let Some(hold) = hold else { return };
        hold.entered.fetch_add(1, Ordering::SeqCst);
        let mut released = hold.released.subscribe();
        let _ = released.wait_for(|value| *value).await;
    }

    /// Starts a new `Last.fm` authorization attempt of one user and
    /// returns its number. Any token bound to an older attempt stops
    /// committing from here on.
    pub async fn begin_lastfm_auth(&self, username: &str) -> Result<(u64, u64), UserStateError> {
        // The epoch captured here fences the commit: a retirement
        // and recreation in between answers Stale instead of
        // binding the attempt to the new incarnation.
        let epoch = self.epoch(username);
        let attempt = self
            .update_if_epoch(username, epoch, |data| {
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
    pub fn store_lastfm_pending(&self, token: String, username: String, expires_at_ms: i64, attempt: u64, epoch: u64) {
        let now_ms = now_ms();
        let mut pending = lock(&self.lastfm_pending);
        pending.retain(|_, entry| entry.expires_at_ms > now_ms);
        pending.insert(token, PendingLastFmAuth { username, expires_at_ms, attempt, epoch });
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

    /// The entry of one user, unless the user is retired. The
    /// tombstone check runs before the entry lookup, so querying a
    /// retired name never inserts an unloaded entry that no later
    /// retirement removes again.
    fn entry_for_active(&self, username: &str) -> Result<Arc<UserEntry>, UserStateError> {
        if self.is_tombstoned(username) || !self.is_accepted_user(username) {
            return Err(UserStateError::Retired);
        }
        let entry = self.entry_for(username);
        if self.is_tombstoned(username) {
            // Retired while the entry was looked up. Drop a fresh
            // entry that never loaded; a loaded or retired entry
            // stays for the pending delete that owns it.
            if !entry.loaded.load(Ordering::SeqCst) && !entry.retired.load(Ordering::SeqCst) {
                self.drop_deleted_entry(username, Some(&entry));
            }
            return Err(UserStateError::Retired);
        }
        Ok(entry)
    }

    /// The usernames with state loaded or created so far, sorted.
    pub fn usernames(&self) -> Vec<String> {
        let tombstones = lock(&self.tombstones);
        let mut names: Vec<String> = lock(&self.users)
            .keys()
            .filter(|name| !tombstones.contains(*name) && self.is_accepted_user(name))
            .cloned()
            .collect();
        names.sort();
        names
    }

    fn user_path(&self, username: &str) -> PathBuf {
        let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
        self.storage_dir.join("subsonic").join("users").join(format!("{stem}.json"))
    }

    /// Deletes the music state of one removed user. The epoch
    /// increment, the tombstone, the dropped pending authorizations
    /// and now-playing entries, and the pending delete land before
    /// the first await, so late work fails closed from here on and
    /// no pending write recreates the state file. The registry drops
    /// the name before the state cleanup starts, so a crash in
    /// between leaves the name unaccepted. Then the state file and
    /// its sidecars go away under the write lock, which waits for
    /// in-flight writes. A failure keeps the tombstone, the entry
    /// and the pending delete for the next disk scan.
    pub async fn retire_user(&self, username: &str) -> Result<(), UserStateError> {
        {
            let mut epochs = lock(&self.epochs);
            let epoch = epochs.entry(username.to_string()).or_insert(0);
            *epoch = epoch.checked_add(1).unwrap_or(1);
        }
        lock(&self.tombstones).insert(username.to_string());
        lock(&self.lastfm_pending).retain(|_, pending| pending.username != username);
        lock(&self.now_playing).retain(|entry| entry.username != username);
        let path = self.user_path(username);
        lock(&self.disk_cache).remove(&path);
        self.invalidate_disk_listing();
        let generation = self.next_pending_generation();
        lock(&self.pending_deletes).insert(username.to_string(), PendingDelete { lift_tombstone: false, generation });
        let entry = lock(&self.users).get(username).cloned();
        if let Some(entry) = &entry {
            entry.retired.store(true, Ordering::SeqCst);
            entry.flush_generation.fetch_add(1, Ordering::SeqCst);
        }
        self.update_accepted_users(|users| {
            users.remove(username);
        })
        .await?;
        self.delete_state_files(username, entry.as_ref()).await?;
        self.finish_pending_delete(username, false, entry.as_ref(), generation);
        Ok(())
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
        #[cfg(test)]
        self.test_gate(username, TestGatePoint::Load).await;
        let _guard = entry.write_lock.lock().await;
        if entry.loaded.load(Ordering::SeqCst) {
            return Ok(());
        }
        if entry.retired.load(Ordering::SeqCst) || self.is_tombstoned(username) || !self.is_accepted_user(username) {
            return Err(UserStateError::Retired);
        }
        let path = self.user_path(username);
        match tokio::fs::read(&path).await {
            Ok(bytes) => match serde_json::from_slice::<UserStateData>(&bytes) {
                Ok(data) => {
                    let generation = entry.rollover_generation.load(Ordering::SeqCst);
                    entry.mark_persisted(generation, data.version);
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

    /// Reads the state of one user through a synchronous closure. The
    /// closure runs under the per-user lock and must not await.
    pub async fn read<T>(&self, username: &str, apply: impl FnOnce(&UserStateData) -> T) -> Result<T, UserStateError> {
        let entry = self.entry_for_active(username)?;
        self.ensure_loaded(&entry, username).await?;
        #[cfg(test)]
        self.test_gate(username, TestGatePoint::BeforeDataLock).await;
        let data = lock(&entry.data);
        if entry.retired.load(Ordering::SeqCst) || self.is_tombstoned(username) {
            return Err(UserStateError::Retired);
        }
        Ok(apply(&data))
    }

    /// Reads the state of one user only when its incarnation epoch
    /// still equals `epoch`. The check runs inside the same critical
    /// section as the read, so credentials never cross a recreation.
    /// A mismatched epoch answers `Ok(None)`.
    pub async fn read_if_epoch<T>(
        &self,
        username: &str,
        epoch: u64,
        apply: impl FnOnce(&UserStateData) -> T,
    ) -> Result<Option<T>, UserStateError> {
        let entry = self.entry_for_active(username)?;
        self.ensure_loaded(&entry, username).await?;
        let data = lock(&entry.data);
        if entry.retired.load(Ordering::SeqCst) || self.is_tombstoned(username) || self.epoch(username) != epoch {
            return Ok(None);
        }
        Ok(Some(apply(&data)))
    }

    /// Whether the state of one user is loaded in memory. Callers
    /// treat a loaded state as authoritative over any disk copy.
    pub fn is_loaded(&self, username: &str) -> bool {
        let entry = lock(&self.users).get(username).cloned();
        entry.is_some_and(|entry| entry.loaded.load(Ordering::SeqCst) && !entry.retired.load(Ordering::SeqCst))
            && !self.is_tombstoned(username)
            && self.is_accepted_user(username)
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
        let entry = self.entry_for_active(username)?;
        self.ensure_loaded(&entry, username).await?;
        #[cfg(test)]
        self.test_gate(username, TestGatePoint::BeforeDataLock).await;
        let result = {
            let mut data = lock(&entry.data);
            if entry.retired.load(Ordering::SeqCst) || self.is_tombstoned(username) {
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
            self.schedule_flush(&entry, username);
        }
        result
    }

    /// Commits one read-modify-write only when the incarnation epoch
    /// of the user still equals `epoch`. The epoch check runs inside
    /// the same critical section as the commit, so work captured
    /// before a delete cannot land on a recreated user.
    pub async fn update_if_epoch<T>(
        &self,
        username: &str,
        epoch: u64,
        apply: impl FnOnce(&mut UserStateData) -> Result<T, UserStateError>,
    ) -> Result<T, UserStateError> {
        let entry = self.entry_for_active(username)?;
        self.ensure_loaded(&entry, username).await?;
        let result = {
            let mut data = lock(&entry.data);
            if entry.retired.load(Ordering::SeqCst) || self.is_tombstoned(username) || self.epoch(username) != epoch {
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
            self.schedule_flush(&entry, username);
        }
        result
    }

    /// A clone of the state of one user, empty when nothing is stored.
    pub async fn snapshot(&self, username: &str) -> Result<UserStateData, UserStateError> {
        self.read(username, Clone::clone).await
    }

    /// Writes the current state of one user to its file at once,
    /// skipping the write when the persisted version is not older.
    /// A snapshot that goes stale from a rollover while waiting for
    /// the write lock is recaptured and retried, up to three
    /// attempts, unless a newer snapshot is already persisted.
    pub async fn flush_user(&self, username: &str) -> Result<(), UserStateError> {
        let entry = self.entry_for_active(username)?;
        for _ in 0..3 {
            if self.is_tombstoned(username) {
                return Err(UserStateError::Retired);
            }
            self.ensure_loaded(&entry, username).await?;
            if entry.retired.load(Ordering::SeqCst) {
                return Err(UserStateError::Retired);
            }
            let snapshot = entry.capture();
            match persist_snapshot(&self.storage_dir, &entry, username, &snapshot).await? {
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
        Err(UserStateError::Io(format!("could not persist user state of {username}: snapshot stayed stale")))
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

    fn schedule_flush(&self, entry: &Arc<UserEntry>, username: &str) {
        let generation = entry.flush_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let storage_dir = self.storage_dir.clone();
        let entry = Arc::clone(entry);
        let username = username.to_string();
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
            if let Err(err) = persist_snapshot(&storage_dir, &entry, &username, &snapshot).await {
                log::warn!("Subsonic user state flush for {username} failed: {err}");
            }
        });
    }

    /// Prunes the expired now playing entries, replaces the entry of
    /// the same user and client, then appends the new one. This keeps
    /// the list bounded when clients use unique names forever.
    pub fn set_now_playing(&self, entry: NowPlayingEntry) {
        let now = now_ms();
        let mut entries = lock(&self.now_playing);
        // The epoch and tombstone check runs under the same lock the
        // retire path clears entries with, so an update authenticated
        // before a retirement cannot land on the recreated user.
        if entry.epoch != self.epoch(&entry.username)
            || self.is_tombstoned(&entry.username)
            || !self.is_accepted_user(&entry.username)
        {
            return;
        }
        entries.retain(|existing| existing.expires_at_ms > now);
        entries.retain(|existing| !(existing.username == entry.username && existing.client == entry.client));
        let username = entry.username.clone();
        entries.push(entry);
        while entries.iter().filter(|existing| existing.username == username).count() > MAX_NOW_PLAYING_PER_USER {
            let Some(index) = entries.iter().position(|existing| existing.username == username) else { break };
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

    /// The states found on disk, by the username stored in each file.
    /// Users that never touched this process still show up here, so
    /// public playlists survive a restart. Users already loaded in
    /// memory skip the disk pass, and other files reuse their cached
    /// parse while mtime and length stay unchanged. The scan first
    /// retries every pending delete, drops renamed-aside leftovers
    /// of older builds, and never returns state of a tombstoned or
    /// pending-delete user.
    pub async fn disk_snapshots(&self) -> Vec<(String, UserStateData)> {
        self.retry_pending_deletes().await;
        let loaded_paths: std::collections::HashSet<PathBuf> = {
            let users = lock(&self.users);
            users
                .iter()
                .filter(|(_, entry)| entry.loaded.load(Ordering::SeqCst))
                .map(|(name, _)| self.user_path(name))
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
            let entry_name = entry.file_name().to_string_lossy().into_owned();
            if entry_name.contains(".retired-") {
                if let Err(err) = tokio::fs::remove_file(&path).await {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        log::warn!("could not delete stale retired user state {}: {err}", path.display());
                    }
                }
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "json") || loaded_paths.contains(&path) {
                continue;
            }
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
            if let Some(data) = cached_hit {
                if !self.is_tombstoned(&data.username)
                    && !self.is_pending_delete(&data.username)
                    && self.is_accepted_user(&data.username)
                {
                    seen_paths.insert(path.clone());
                    result.push((data.username.clone(), data));
                }
                continue;
            }
            self.disk_reads.fetch_add(1, Ordering::SeqCst);
            let Ok(bytes) = tokio::fs::read(&path).await else { continue };
            match serde_json::from_slice::<UserStateData>(&bytes) {
                Ok(data)
                    if !data.username.is_empty()
                        && (self.is_tombstoned(&data.username)
                            || self.is_pending_delete(&data.username)
                            || !self.is_accepted_user(&data.username)) => {}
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

    /// The disk listing, reused while it is younger than the listing
    /// TTL. A lookup for an unknown playlist id must not rescan the
    /// state directory on every request. A retirement or recreation
    /// during a scan fences the scan result: it neither lands in
    /// the cache nor goes back to this caller; the call scans again.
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
            // a scan from before a retirement or recreation can
            // never slip its stale listing into the cache.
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
            users.iter().map(|(name, entry)| (name.clone(), Arc::clone(entry))).collect()
        };
        for (name, entry) in entries {
            if !entry.loaded.load(Ordering::SeqCst)
                || entry.retired.load(Ordering::SeqCst)
                || self.is_tombstoned_or_pending(&name)
                || !self.is_accepted_user(&name)
            {
                continue;
            }
            let data = lock(&entry.data);
            if let Some(playlist) = data.playlists.iter().find(|playlist| playlist.id == playlist_id) {
                return Some((name, playlist.clone()));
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

/// The on-disk shape of the accepted-users registry.
#[derive(Debug, Serialize, Deserialize)]
struct AcceptedUsersFile {
    users: Vec<String>,
}

/// The registry path for one storage directory.
fn accepted_registry_path(storage_dir: &std::path::Path) -> PathBuf {
    storage_dir.join("subsonic").join("accepted_users.json")
}

/// Loads the accepted-users registry at store creation. A readable
/// file wins. A missing file starts a migrated install with
/// exactly the config users accepted, so their stored state
/// survives while stale files of unconfigured names stay blocked.
/// An unreadable or corrupt file fails closed: no user is accepted
/// until a later write replaces it with a readable one.
fn load_accepted_registry(storage_dir: &std::path::Path, config_users: HashSet<String>) -> Option<HashSet<String>> {
    let path = accepted_registry_path(storage_dir);
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<AcceptedUsersFile>(&bytes) {
            Ok(file) => Some(file.users.into_iter().collect()),
            Err(err) => {
                log::error!(
                    "music user registry {} is unreadable: {err}; no user state is served until it is readable again",
                    path.display()
                );
                None
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(config_users),
        Err(err) => {
            log::error!(
                "music user registry {} could not be read: {err}; no user state is served until it is readable again",
                path.display()
            );
            None
        }
    }
}

/// Deletes the state file of one user and every sidecar entry in
/// the same directory: corrupt sidecars and renamed-aside leftovers
/// of older builds. A missing file counts as deleted. A
/// non-regular file at a matching name fails, so a blocked path
/// stays pending instead of looking deleted. Every match is
/// attempted; the first failure comes back as the error.
async fn delete_user_state_files(path: &std::path::Path) -> Result<(), UserStateError> {
    let mut first_error: Option<UserStateError> = None;
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => {
            if let Err(err) = tokio::fs::remove_file(path).await {
                if err.kind() != std::io::ErrorKind::NotFound {
                    first_error =
                        Some(UserStateError::Io(format!("could not delete user state {}: {err}", path.display())));
                }
            }
        }
        Ok(_) => {
            first_error = Some(UserStateError::Io(format!("user state {} is not a file", path.display())));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            first_error = Some(UserStateError::Io(format!("could not stat user state {}: {err}", path.display())));
        }
    }
    match list_state_sidecars(path).await {
        Ok(sidecars) => {
            for sidecar in sidecars {
                if let Err(err) = tokio::fs::remove_file(&sidecar).await {
                    if err.kind() != std::io::ErrorKind::NotFound && first_error.is_none() {
                        first_error = Some(UserStateError::Io(format!(
                            "could not delete user state {}: {err}",
                            sidecar.display()
                        )));
                    }
                }
            }
        }
        Err(err) => {
            if first_error.is_none() {
                first_error = Some(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Entries in the user state dir whose name starts with the state
/// file name and carries a corrupt or retired marker. Regular and
/// non-regular entries list alike, so a blocking directory counts
/// as a sidecar. A missing dir lists as empty.
async fn list_state_sidecars(path: &std::path::Path) -> Result<Vec<PathBuf>, UserStateError> {
    let Some(parent) = path.parent() else { return Ok(Vec::new()) };
    let Some(file_name) = path.file_name() else { return Ok(Vec::new()) };
    let prefix = file_name.to_string_lossy().into_owned();
    let mut entries = match tokio::fs::read_dir(parent).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(UserStateError::Io(format!("could not list user state dir {}: {err}", parent.display())));
        }
    };
    let mut targets = Vec::new();
    loop {
        let entry = match entries.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(err) => {
                return Err(UserStateError::Io(format!("could not list user state dir {}: {err}", parent.display())));
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix)
            && (name.contains(".corrupt-") || name.contains(".retired-") || name.ends_with(".pending-cleanup"))
        {
            targets.push(entry.path());
        }
    }
    Ok(targets)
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
    let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
    let path = storage_dir.join("subsonic").join("users").join(format!("{stem}.json"));
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| UserStateError::Io(format!("could not create {}: {err}", parent.display())))?;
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
        ensure_queue_entries, persist_snapshot, FlushSnapshot, NowPlayingEntry, ScrobbleEvent, ScrobbleHook,
        SubsonicUserState, UserStateData, UserStateError,
    };
    use std::{path::PathBuf, sync::Arc};
    use tempfile::TempDir;

    fn test_store(root: &std::path::Path) -> SubsonicUserState { test_store_with_config_users(root, &["alice", "bob"]) }

    fn test_store_with_config_users(root: &std::path::Path, config_users: &[&str]) -> SubsonicUserState {
        SubsonicUserState::open(root.to_path_buf(), None, config_users.iter().map(|name| (*name).to_string()).collect())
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
        let stale = FlushSnapshot {
            generation: entry.rollover_generation.load(std::sync::atomic::Ordering::SeqCst),
            version: 1,
            data: UserStateData { version: 1, ..UserStateData::default() },
        };
        persist_snapshot(&store.storage_dir, &entry, "alice", &stale).await.expect("stale write stays ok");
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
            if entry.persisted_marker() == (0, 3) {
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

    #[cfg(unix)]
    #[tokio::test]
    async fn user_state_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.listenbrainz_token = Some("lb-secret".to_string());
                data.lastfm = Some(super::LastFmSessionData {
                    session_key: "lf-secret".to_string(),
                    username: "lfuser".to_string(),
                });
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let mode = std::fs::metadata(user_file(dir.path(), "alice")).expect("state file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn store_stays_bound_to_its_start_dir_after_provider_switch() {
        let dir_a = TempDir::new().expect("temp dir a");
        let dir_b = TempDir::new().expect("temp dir b");
        let current = Arc::new(std::sync::Mutex::new(dir_a.path().to_path_buf()));
        let provider = Arc::clone(&current);
        let store = SubsonicUserState::new(move || provider.lock().expect("provider lock").clone());
        store.seed_accepted_for_test(&["alice"]);
        // A reload that changes storage_dir: the provider now answers
        // the new directory, but this store keeps the old one.
        *current.lock().expect("provider lock") = dir_b.path().to_path_buf();
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        assert!(user_file(dir_a.path(), "alice").exists(), "state writes to the start directory");
        assert!(!user_file(dir_b.path(), "alice").exists(), "state must not write into the new directory");
    }

    #[tokio::test]
    async fn corrupt_file_that_cannot_move_aside_fails_and_stays_unloaded() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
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
        let result = store.snapshot("alice").await;
        for blocker in &blockers {
            std::fs::remove_dir(blocker).expect("remove blocking directory");
        }
        assert!(matches!(result, Err(UserStateError::Io(_))), "rename failure is Io: {result:?}");
        let loaded = store.snapshot("alice").await.expect("entry stayed unloaded, retry loads");
        assert_eq!(loaded.version, 0);
        assert!(!path.exists(), "corrupt file moved aside on retry");
    }

    #[tokio::test]
    async fn flush_user_propagates_a_persist_failure() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("first flush");
        let users_dir = user_file(dir.path(), "alice").parent().expect("parent").to_path_buf();
        std::fs::remove_dir_all(&users_dir).expect("remove users dir");
        std::fs::write(&users_dir, b"blocked").expect("blocking file");
        store
            .update("alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let result = store.flush_user("alice").await;
        assert!(matches!(result, Err(UserStateError::Io(_))), "persist failure propagates: {result:?}");
        assert_eq!(store.entry_for("alice").persisted_marker(), (0, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn retired_user_file_is_not_recreated_by_a_delayed_flush() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                data.listenbrainz_token = Some("lb-secret".to_string());
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        store.store_lastfm_pending("tok-1".to_string(), "alice".to_string(), i64::MAX / 4, 1, store.epoch("alice"));
        // A second commit schedules a debounced flush; retiring the
        // user before it fires must cancel that write for good.
        store
            .update("alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        store.retire_user("alice").await.expect("retire");
        assert!(!user_file(dir.path(), "alice").exists(), "state file deleted");
        assert!(!store.usernames().iter().any(|name| name == "alice"), "cached entry dropped");
        assert!(store.take_lastfm_pending("tok-1").is_none(), "pending authorizations invalidated");
        for _ in 0..40 {
            tokio::time::advance(std::time::Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
        }
        assert!(!user_file(dir.path(), "alice").exists(), "delayed flush did not recreate the file");
        assert!(store.snapshot("alice").await.is_err(), "tombstoned user loads nothing");
        store.prepare_new_user("alice").await.expect("prepare recreated user");
        let fresh = store.snapshot("alice").await.expect("recreated user loads");
        assert!(fresh.starred.is_empty(), "recreated user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None);
    }

    #[test]
    fn now_playing_update_prunes_expired_entries() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let entry = |client: &str, expires_at_ms: i64| NowPlayingEntry {
            username: "alice".to_string(),
            track_id: "song-1".to_string(),
            client: client.to_string(),
            player_id: 0,
            started_ms: 1000,
            expires_at_ms,
            epoch: 0,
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
            expires_at_ms: 4_000_000_000_000,
            epoch: 0,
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
        let path = user_file(dir.path(), "bob");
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
    async fn disk_listing_scan_racing_retire_and_recreate_serves_no_stale_owner() {
        use std::future::Future as _;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store.seed_accepted_for_test(&["dummy"]);
        let users_dir = dir.path().join("subsonic").join("users");
        std::fs::create_dir_all(&users_dir).expect("users dir");
        let write_state = |username: &str, data: UserStateData| {
            let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
            std::fs::write(users_dir.join(format!("{stem}.json")), serde_json::to_vec(&data).expect("state json"))
                .expect("state file");
        };
        for index in 0..31 {
            let name = format!("ghost{index}");
            write_state(
                &name,
                UserStateData {
                    username: name.clone(),
                    version: 1,
                    playlists: vec![super::PlaylistData {
                        id: format!("pl-{name}"),
                        name: "Ghost Mix".to_string(),
                        comment: None,
                        public: true,
                        created_ms: 1,
                        changed_ms: 2,
                        entries: Vec::new(),
                    }],
                    ..Default::default()
                },
            );
        }
        write_state("dummy", UserStateData { username: "dummy".to_string(), version: 1, ..Default::default() });
        // Start the listing scan and pause it while it reads, then
        // retire and recreate every ghost owner. The scan resumes
        // with reads from before the recreation.
        let mut scan = std::pin::pin!(store.disk_snapshots_cached());
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let mut finished = None;
        for _ in 0..100_000 {
            if let std::task::Poll::Ready(listing) = scan.as_mut().poll(&mut context) {
                finished = Some(listing);
                break;
            }
            if store.disk_read_count() >= 31 {
                break;
            }
            tokio::task::yield_now().await;
        }
        for index in 0..31 {
            let name = format!("ghost{index}");
            store.retire_user(&name).await.expect("retire ghost");
            store.prepare_new_user(&name).await.expect("recreate ghost");
        }
        if finished.is_none() {
            for _ in 0..100_000 {
                if let std::task::Poll::Ready(listing) = scan.as_mut().poll(&mut context) {
                    finished = Some(listing);
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        let listing = finished.expect("scan finishes");
        let names: Vec<&str> = listing.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["dummy"], "scan result serves no recreated owner");
        let cached = store.disk_snapshots_cached().await;
        let names: Vec<&str> = cached.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["dummy"], "cached listing serves no recreated owner");
    }

    #[tokio::test]
    async fn retired_user_calls_leave_no_entry_behind() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        store.retire_user("alice").await.expect("retire");
        let has_entry = |store: &SubsonicUserState| store.users.lock().expect("users lock").contains_key("alice");
        assert!(!has_entry(&store), "retire drops the entry");
        assert!(matches!(store.snapshot("alice").await, Err(UserStateError::Retired)), "snapshot retired");
        assert!(!has_entry(&store), "snapshot leaves no zombie entry");
        assert!(matches!(store.read("alice", |_| ()).await, Err(UserStateError::Retired)), "read retired");
        assert!(!has_entry(&store), "read leaves no zombie entry");
        assert!(matches!(store.update("alice", |_| Ok(())).await, Err(UserStateError::Retired)), "update retired");
        assert!(!has_entry(&store), "update leaves no zombie entry");
        assert!(matches!(store.flush_user("alice").await, Err(UserStateError::Retired)), "flush retired");
        assert!(!has_entry(&store), "flush leaves no zombie entry");
        assert!(
            matches!(store.read_if_epoch("alice", 0, |_| ()).await, Err(UserStateError::Retired)),
            "read_if_epoch retired"
        );
        assert!(!has_entry(&store), "read_if_epoch leaves no zombie entry");
        assert!(
            matches!(store.update_if_epoch("alice", 0, |_| Ok(())).await, Err(UserStateError::Retired)),
            "update_if_epoch retired"
        );
        assert!(!has_entry(&store), "update_if_epoch leaves no zombie entry");
    }

    #[tokio::test]
    async fn update_that_races_retirement_is_rejected() {
        use std::future::Future as _;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let hold = store.arm_test_hold("alice", super::TestGatePoint::BeforeDataLock);
        let mut pending = std::pin::pin!(store.update("alice", |data| {
            data.starred.insert("song-2".to_string(), 200);
            Ok(())
        }));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        for _ in 0..1000 {
            if hold.entered_count() >= 1 {
                break;
            }
            let _ = pending.as_mut().poll(&mut context);
            tokio::task::yield_now().await;
        }
        assert_eq!(hold.entered_count(), 1, "update parks before the data lock");
        store.retire_user("alice").await.expect("retire");
        hold.release();
        let mut result = None;
        for _ in 0..1000 {
            if let std::task::Poll::Ready(outcome) = pending.as_mut().poll(&mut context) {
                result = Some(outcome);
                break;
            }
            tokio::task::yield_now().await;
        }
        let result = result.expect("update finishes");
        assert!(matches!(result, Err(UserStateError::Retired)), "racing update is rejected: {result:?}");
    }

    #[tokio::test]
    async fn read_that_races_retirement_is_rejected() {
        use std::future::Future as _;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let hold = store.arm_test_hold("alice", super::TestGatePoint::BeforeDataLock);
        let mut pending = std::pin::pin!(store.read("alice", |data| data.starred.clone()));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        for _ in 0..1000 {
            if hold.entered_count() >= 1 {
                break;
            }
            let _ = pending.as_mut().poll(&mut context);
            tokio::task::yield_now().await;
        }
        assert_eq!(hold.entered_count(), 1, "read parks before the data lock");
        store.retire_user("alice").await.expect("retire");
        hold.release();
        let mut result = None;
        for _ in 0..1000 {
            if let std::task::Poll::Ready(outcome) = pending.as_mut().poll(&mut context) {
                result = Some(outcome);
                break;
            }
            tokio::task::yield_now().await;
        }
        let result = result.expect("read finishes");
        assert!(matches!(result, Err(UserStateError::Retired)), "racing read is rejected: {result:?}");
    }

    #[tokio::test]
    async fn retry_finish_does_not_complete_a_newer_pending_delete() {
        use std::future::Future as _;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let path = user_file(dir.path(), "alice");
        std::fs::remove_file(&path).expect("remove state file");
        std::fs::create_dir(&path).expect("blocking directory");
        let failed = store.prepare_new_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked prepare fails: {failed:?}");
        assert!(store.is_pending_delete("alice"), "failed prepare records the pending delete");
        std::fs::remove_dir(&path).expect("remove blocking directory");
        let hold = store.arm_test_hold("alice", super::TestGatePoint::BeforeRetryFinish);
        let mut scan = std::pin::pin!(store.disk_snapshots());
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        for _ in 0..100_000 {
            if hold.entered_count() >= 1 {
                break;
            }
            let _ = scan.as_mut().poll(&mut context);
            tokio::task::yield_now().await;
        }
        assert_eq!(hold.entered_count(), 1, "retry parks before finishing its delete");
        store.retire_user("alice").await.expect("retire succeeds");
        std::fs::create_dir(&path).expect("new blocking directory");
        let failed = store.prepare_new_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "second blocked prepare fails: {failed:?}");
        hold.release();
        let mut finished = false;
        for _ in 0..100_000 {
            if matches!(scan.as_mut().poll(&mut context), std::task::Poll::Ready(_)) {
                finished = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(finished, "scan finishes after the hold releases");
        assert!(store.is_tombstoned("alice"), "newer failed prepare keeps its tombstone");
        assert!(store.is_pending_delete("alice"), "newer pending delete stays pending");
        let _ = std::fs::remove_dir(&path);
    }

    #[tokio::test]
    async fn find_playlist_owner_uses_loaded_state_without_a_disk_scan() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.playlists.push(super::PlaylistData {
                    id: "pl-1".to_string(),
                    name: "Mix".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 2,
                    entries: vec!["song-1".to_string()],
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
    async fn retired_user_state_fails_closed_until_recreated() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        store.retire_user("alice").await.expect("retire");
        assert!(store.snapshot("alice").await.is_err(), "tombstoned snapshot must fail");
        assert!(
            store
                .update("alice", |data| {
                    data.starred.insert("song-2".to_string(), 200);
                    Ok(())
                })
                .await
                .is_err(),
            "tombstoned update must fail"
        );
        assert!(store.flush_user("alice").await.is_err(), "tombstoned flush must fail");
        assert!(!user_file(dir.path(), "alice").exists(), "no file recreated");
    }

    #[tokio::test]
    async fn retire_of_never_loaded_user_blocks_later_loads() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store.retire_user("ghost").await.expect("retire never-loaded user");
        assert!(store.snapshot("ghost").await.is_err(), "retired ghost snapshot must fail");
        assert!(
            store
                .update("ghost", |data| {
                    data.starred.insert("song-1".to_string(), 100);
                    Ok(())
                })
                .await
                .is_err(),
            "retired ghost update must fail"
        );
    }

    #[tokio::test]
    async fn version_overflow_resets_and_persists() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let store = test_store(dir.path());
        let loaded = store.snapshot("alice").await.expect("snapshot at max version");
        assert_eq!(loaded.version, u64::MAX);
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit past max version");
        let after = store.snapshot("alice").await.expect("snapshot after overflow");
        assert_eq!(after.version, 1, "overflow resets version to 1");
        store.flush_user("alice").await.expect("flush after overflow");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 1, "reset version reaches disk");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        store
            .update("alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let after = store.snapshot("alice").await.expect("snapshot after second commit");
        assert_eq!(after.version, 2);
        store.flush_user("alice").await.expect("second flush");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 2);
    }

    #[tokio::test]
    async fn stale_flush_snapshot_does_not_mark_the_rollover_version_persisted() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let store = test_store(dir.path());
        let loaded = store.snapshot("alice").await.expect("snapshot at max version");
        assert_eq!(loaded.version, u64::MAX);
        // A flush snapshot captured before the rollover, like a
        // debounced flush captures it.
        let entry = store.entry_for("alice");
        let stale = FlushSnapshot { generation: 0, version: u64::MAX, data: loaded.clone() };
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        store
            .update("alice", |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        persist_snapshot(&store.storage_dir, &entry, "alice", &stale).await.expect("stale persist");
        assert_eq!(entry.persisted_marker(), (1, 0), "pre-rollover snapshot must not mark the new version persisted");
        store.flush_user("alice").await.expect("flush current state");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(&path).expect("state file")).expect("state json");
        assert_eq!(on_disk.version, 2);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        assert_eq!(on_disk.starred.get("song-2"), Some(&200));
    }

    #[tokio::test]
    async fn retire_removes_corrupt_sidecars() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.listenbrainz_token = Some("lb-secret".to_string());
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let path = user_file(dir.path(), "alice");
        let sidecar = {
            let mut name = path.clone().into_os_string();
            name.push(".corrupt-123");
            PathBuf::from(name)
        };
        std::fs::write(&sidecar, b"secret-copy").expect("sidecar file");
        store.retire_user("alice").await.expect("retire");
        assert!(!path.exists(), "state file deleted");
        assert!(!sidecar.exists(), "corrupt sidecar deleted");
    }

    #[tokio::test]
    async fn failed_retire_keeps_the_tombstone_and_retries() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let path = user_file(dir.path(), "alice");
        std::fs::remove_file(&path).expect("remove state file");
        std::fs::create_dir(&path).expect("blocking directory");
        let failed = store.retire_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked retire fails: {failed:?}");
        assert!(!store.usernames().iter().any(|name| name == "alice"), "failed retire keeps the user tombstoned");
        assert!(store.snapshot("alice").await.is_err(), "failed retire keeps the user unreadable");
        assert!(store.is_pending_delete("alice"), "failed retire records the pending delete");
        std::fs::remove_dir(&path).expect("remove blocking directory");
        assert!(store.snapshot("alice").await.is_err(), "unblocking alone does not lift the tombstone");
        store.retire_user("alice").await.expect("retire retry succeeds");
        assert!(!store.is_pending_delete("alice"), "successful retry clears the pending delete");
        assert!(store.snapshot("alice").await.is_err(), "successful retire tombstones the user");
    }

    #[tokio::test]
    async fn blocked_retire_stays_tombstoned_and_a_scan_completes_the_delete() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        let path = user_file(dir.path(), "alice");
        std::fs::remove_file(&path).expect("remove state file");
        std::fs::create_dir(&path).expect("blocking directory");
        let failed = store.retire_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked retire fails: {failed:?}");
        assert!(store.snapshot("alice").await.is_err(), "failed retire keeps the tombstone");
        assert!(!store.usernames().iter().any(|name| name == "alice"), "tombstoned user stays unlisted");
        assert!(store.is_tombstoned("alice"), "tombstone kept after failed retire");
        assert!(store.is_pending_delete("alice"), "failed retire records the pending delete");
        std::fs::remove_dir(&path).expect("remove blocking directory");
        let snapshots = store.disk_snapshots().await;
        assert!(
            snapshots.iter().all(|(name, _)| name != "alice"),
            "scan completes the pending delete and returns no alice state"
        );
        assert!(store.snapshot("alice").await.is_err(), "scan completion keeps the tombstone");
        assert!(!store.is_pending_delete("alice"), "scan completion clears the pending delete");
        assert!(!store.usernames().iter().any(|name| name == "alice"), "completed delete drops the entry");
    }

    #[tokio::test]
    async fn prepare_new_user_removes_stale_state_of_an_earlier_account() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stale = UserStateData {
            username: "alice".to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            listenbrainz_token: Some("lb-old".to_string()),
            lastfm: Some(super::LastFmSessionData {
                session_key: "lf-old".to_string(),
                username: "lfalice".to_string(),
            }),
            ..UserStateData::default()
        };
        std::fs::write(&path, serde_json::to_vec(&stale).expect("stale json")).expect("stale file");
        let store = test_store(dir.path());
        store.prepare_new_user("alice").await.expect("prepare new user");
        assert!(!path.exists(), "stale state file deleted");
        assert!(!store.is_tombstoned("alice"), "tombstone lifted");
        assert!(!store.is_pending_delete("alice"), "no pending delete left");
        let fresh = store.snapshot("alice").await.expect("new user loads");
        assert!(fresh.starred.is_empty(), "new user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None, "new user inherits no ListenBrainz token");
        assert!(fresh.lastfm.is_none(), "new user inherits no Last.fm session");
    }

    #[tokio::test]
    async fn prepare_failure_keeps_the_tombstone_until_a_scan_succeeds() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("alice").await.expect("flush");
        store.retire_user("alice").await.expect("retire");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(&path).expect("blocking directory");
        let failed = store.prepare_new_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked prepare fails: {failed:?}");
        assert!(store.is_tombstoned("alice"), "failed prepare keeps the tombstone");
        assert!(store.is_pending_delete("alice"), "failed prepare records the pending delete");
        assert!(store.snapshot("alice").await.is_err(), "music API refuses the user while pending");
        std::fs::remove_dir(&path).expect("remove blocking directory");
        store.disk_snapshots().await;
        assert!(!store.is_tombstoned("alice"), "scan success lifts the tombstone");
        assert!(!store.is_pending_delete("alice"), "scan success clears the pending delete");
        let fresh = store.snapshot("alice").await.expect("prepared user loads after scan");
        assert!(fresh.starred.is_empty(), "prepared user starts empty");
    }

    fn registry_file(root: &std::path::Path) -> PathBuf { root.join("subsonic").join("accepted_users.json") }

    fn write_registry(root: &std::path::Path, users: &[&str]) {
        let path = registry_file(root);
        std::fs::create_dir_all(path.parent().expect("registry parent")).expect("subsonic dir");
        let body = serde_json::json!({ "users": users }).to_string();
        std::fs::write(&path, body).expect("registry file");
    }

    fn registry_users(root: &std::path::Path) -> Vec<String> {
        let body = std::fs::read_to_string(registry_file(root)).expect("registry file reads");
        let value: serde_json::Value = serde_json::from_str(&body).expect("registry json");
        value["users"]
            .as_array()
            .expect("registry users")
            .iter()
            .filter_map(|user| user.as_str().map(str::to_string))
            .collect()
    }

    fn write_stale_state(root: &std::path::Path, username: &str) -> PathBuf {
        let path = user_file(root, username);
        std::fs::create_dir_all(path.parent().expect("users dir")).expect("users dir");
        let stale = UserStateData {
            username: username.to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            ..UserStateData::default()
        };
        std::fs::write(&path, serde_json::to_vec(&stale).expect("stale json")).expect("stale file");
        path
    }

    #[tokio::test]
    async fn prepare_failure_keeps_the_user_blocked_across_a_restart() {
        let dir = TempDir::new().expect("temp dir");
        write_registry(dir.path(), &["bob"]);
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(&path).expect("blocking directory");
        let store = test_store(dir.path());
        let failed = store.prepare_new_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked prepare fails: {failed:?}");
        assert!(
            matches!(store.snapshot("alice").await, Err(UserStateError::Retired)),
            "failed prepare keeps the user retired"
        );
        drop(store);

        // A restarted store keeps the unaccepted name retired while
        // the cleanup is blocked and after it unblocks, until a
        // prepare accepts the name.
        let restarted = test_store(dir.path());
        assert!(
            matches!(restarted.snapshot("alice").await, Err(UserStateError::Retired)),
            "restarted store answers Retired for the blocked user"
        );
        drop(restarted);
        std::fs::remove_dir(&path).expect("remove blocking directory");
        write_stale_state(dir.path(), "alice");
        let restarted = test_store(dir.path());
        assert!(
            matches!(restarted.snapshot("alice").await, Err(UserStateError::Retired)),
            "unaccepted user stays retired until prepared"
        );
        restarted.prepare_new_user("alice").await.expect("prepare after unblock");
        assert!(!path.exists(), "prepare removes the stale file");
        let fresh = restarted.snapshot("alice").await.expect("prepared user loads");
        assert!(fresh.starred.is_empty(), "prepared user inherits no stale stars");
    }

    #[tokio::test]
    async fn corrupt_registry_blocks_every_user_state() {
        let dir = TempDir::new().expect("temp dir");
        write_stale_state(dir.path(), "alice");
        std::fs::write(registry_file(dir.path()), b"not json").expect("corrupt registry");
        let store = test_store(dir.path());
        assert!(
            matches!(store.snapshot("alice").await, Err(UserStateError::Retired)),
            "corrupt registry fails closed for a stored user"
        );
        assert!(
            matches!(store.snapshot("bob").await, Err(UserStateError::Retired)),
            "corrupt registry fails closed for a user without a file"
        );
        assert!(store.disk_snapshots().await.is_empty(), "corrupt registry lists no state");
    }

    #[tokio::test]
    async fn unaccepted_user_is_blocked_until_prepared() {
        let dir = TempDir::new().expect("temp dir");
        write_registry(dir.path(), &["bob"]);
        write_stale_state(dir.path(), "alice");
        let store = test_store(dir.path());
        assert!(
            matches!(store.snapshot("alice").await, Err(UserStateError::Retired)),
            "unaccepted user cannot load stale state"
        );
        let bob = store.snapshot("bob").await.expect("accepted user loads");
        assert!(bob.starred.is_empty(), "accepted user without a file starts empty");
        store.prepare_new_user("alice").await.expect("prepare accepts alice");
        let fresh = store.snapshot("alice").await.expect("prepared user loads");
        assert!(fresh.starred.is_empty(), "prepared user inherits no stale stars");
        assert_eq!(
            registry_users(dir.path()),
            vec!["alice".to_string(), "bob".to_string()],
            "registry holds bob and the prepared alice"
        );
    }

    #[tokio::test]
    async fn prepare_fails_when_the_registry_write_fails_and_the_user_stays_blocked() {
        let dir = TempDir::new().expect("temp dir");
        let path = write_stale_state(dir.path(), "alice");
        std::fs::create_dir_all(registry_file(dir.path())).expect("registry path is a directory");
        let store = test_store(dir.path());
        let failed = store.prepare_new_user("alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked registry write fails prepare: {failed:?}");
        assert!(!path.exists(), "stale file is gone before the registry write");
        assert!(
            matches!(store.snapshot("alice").await, Err(UserStateError::Retired)),
            "user stays retired while the registry write fails"
        );
        std::fs::remove_dir(registry_file(dir.path())).expect("remove registry directory");
        store.prepare_new_user("alice").await.expect("prepare succeeds once the registry writes");
        let fresh = store.snapshot("alice").await.expect("prepared user loads");
        assert!(fresh.starred.is_empty(), "prepared user starts empty");
    }

    #[tokio::test]
    async fn missing_registry_migrates_existing_state_and_tracks_delete_and_readd() {
        let dir = TempDir::new().expect("temp dir");
        write_stale_state(dir.path(), "alice");
        // Only alice is configured at startup, so only her state
        // migrates; bob joins through prepare below.
        let store = test_store_with_config_users(dir.path(), &["alice"]);
        let migrated = store.snapshot("alice").await.expect("existing state loads without a registry");
        assert_eq!(migrated.starred.get("song-old"), Some(&100), "migration keeps the stored state");
        store.prepare_new_user("bob").await.expect("prepare bob");
        assert_eq!(
            registry_users(dir.path()),
            vec!["alice".to_string(), "bob".to_string()],
            "first registry write keeps the migrated alice and adds bob"
        );
        store.retire_user("bob").await.expect("retire bob");
        assert_eq!(registry_users(dir.path()), vec!["alice".to_string()], "delete removes bob from the registry");
        assert!(matches!(store.snapshot("bob").await, Err(UserStateError::Retired)), "deleted user stays retired");
        store.prepare_new_user("bob").await.expect("re-add bob");
        let fresh = store.snapshot("bob").await.expect("re-added user loads");
        assert!(fresh.starred.is_empty(), "re-added user starts empty");
    }

    #[tokio::test]
    async fn missing_registry_does_not_migrate_an_unconfigured_users_stale_state() {
        let dir = TempDir::new().expect("temp dir");
        let stale_path = write_stale_state(dir.path(), "mallory");
        // No registry file and no configured users: the stale file
        // of a deleted account must not migrate into acceptance.
        let root = dir.path().to_path_buf();
        let store = SubsonicUserState::new(move || root.clone());
        assert!(
            matches!(store.snapshot("mallory").await, Err(UserStateError::Retired)),
            "unconfigured stale state stays retired without a registry"
        );
        store.prepare_new_user("mallory").await.expect("adding mallory clears the stale state first");
        assert!(!stale_path.exists(), "prepare removed the stale file");
        let fresh = store.snapshot("mallory").await.expect("added user loads");
        assert!(fresh.starred.is_empty(), "added user starts empty, not with the stale stars");
    }

    #[tokio::test]
    async fn scan_keeps_state_of_a_configured_user_who_is_not_loaded() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let bob_path = user_file(dir.path(), "bob");
        std::fs::create_dir_all(bob_path.parent().expect("parent")).expect("users dir");
        let mut bob = UserStateData { username: "bob".to_string(), version: 3, ..UserStateData::default() };
        bob.starred.insert("song-b".to_string(), 300);
        std::fs::write(&bob_path, serde_json::to_vec(&bob).expect("bob json")).expect("bob file");
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("alice commit");
        store.flush_user("alice").await.expect("alice flush");
        let alice_path = user_file(dir.path(), "alice");
        std::fs::remove_file(&alice_path).expect("remove alice file");
        std::fs::create_dir(&alice_path).expect("blocking directory");
        assert!(store.retire_user("alice").await.is_err(), "blocked retire fails");
        std::fs::remove_dir(&alice_path).expect("remove blocking directory");

        let snapshots = store.disk_snapshots().await;
        assert!(bob_path.exists(), "configured user file survives the scan");
        let bob_snapshot = snapshots.iter().find(|(name, _)| name == "bob").expect("bob returned by scan");
        assert_eq!(bob_snapshot.1.version, 3);
        assert_eq!(bob_snapshot.1.starred.get("song-b"), Some(&300));
        assert!(snapshots.iter().all(|(name, _)| name != "alice"), "pending delete returns no alice state");
        assert!(store.snapshot("alice").await.is_err(), "scan completion keeps alice tombstoned");
    }

    #[tokio::test]
    async fn explicit_flush_across_a_rollover_persists_the_latest_version() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        std::fs::write(&path, serde_json::to_vec(&stored).expect("stored json")).expect("state file");
        let store = Arc::new(test_store(dir.path()));
        assert_eq!(store.snapshot("alice").await.expect("snapshot").version, u64::MAX);
        let entry = store.entry_for("alice");
        let guard = entry.write_lock.lock().await;
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        drop(guard);
        flush.await.expect("flush task").expect("explicit flush persists");
        let memory = store.snapshot("alice").await.expect("snapshot after flush");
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
        let extra_refs: Vec<&str> = extra_users.iter().map(String::as_str).collect();
        store.seed_accepted_for_test(&extra_refs);
        let entry = |username: &str, client: &str| NowPlayingEntry {
            username: username.to_string(),
            track_id: "song-1".to_string(),
            client: client.to_string(),
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch: 0,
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
            now_playing: std::sync::Mutex::new(Vec::new()),
            scrobble_hook: std::sync::Mutex::new(None),
            lastfm_pending: std::sync::Mutex::new(std::collections::HashMap::new()),
            shutdown: Some(token.clone()),
            disk_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            disk_listing_cache: std::sync::Mutex::new(None),
            disk_listing_generation: std::sync::atomic::AtomicU64::new(0),
            disk_reads: std::sync::atomic::AtomicU64::new(0),
            epochs: std::sync::Mutex::new(std::collections::HashMap::new()),
            tombstones: std::sync::Mutex::new(std::collections::HashSet::new()),
            pending_deletes: std::sync::Mutex::new(std::collections::HashMap::new()),
            pending_delete_generation: std::sync::atomic::AtomicU64::new(0),
            lastfm_attempts: std::sync::atomic::AtomicU64::new(0),
            accepted_users: std::sync::Mutex::new(Some(std::collections::HashSet::from(["alice".to_string()]))),
            accepted_write_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_load_hold: std::sync::Mutex::new(None),
            #[cfg(test)]
            test_disk_listing: std::sync::Mutex::new(None),
        };
        store
            .update("alice", |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        assert!(!user_file(dir.path(), "alice").exists(), "flush waits behind the delay");
        token.cancel();
        let mut flushed = false;
        for _ in 0..2000 {
            if user_file(dir.path(), "alice").exists() {
                flushed = true;
                break;
            }
            tokio::time::advance(std::time::Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        assert!(flushed, "token cancel wakes the debounced flush");
        let on_disk: UserStateData =
            serde_json::from_slice(&std::fs::read(user_file(dir.path(), "alice")).expect("state file"))
                .expect("state json");
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn epoch_bumps_on_retire_and_stale_commits_are_rejected() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let first_epoch = store.epoch("alice");
        store
            .update_if_epoch("alice", first_epoch, |data| {
                data.starred.insert("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit at current epoch");
        store.retire_user("alice").await.expect("retire");
        store.prepare_new_user("alice").await.expect("prepare recreated user");
        let second_epoch = store.epoch("alice");
        assert_eq!(second_epoch, first_epoch + 1, "retire increments the epoch exactly once");
        let stale = store
            .update_if_epoch("alice", first_epoch, |data| {
                data.starred.insert("song-2".to_string(), 200);
                Ok(())
            })
            .await;
        assert!(matches!(stale, Err(UserStateError::Stale)), "old epoch commit rejected: {stale:?}");
        store
            .update_if_epoch("alice", second_epoch, |data| {
                data.starred.insert("song-3".to_string(), 300);
                Ok(())
            })
            .await
            .expect("commit at recreated epoch");
        let fresh = store.snapshot("alice").await.expect("snapshot");
        assert!(!fresh.starred.contains_key("song-2"), "stale commit stored nothing");
        assert_eq!(fresh.starred.get("song-3"), Some(&300));
        assert!(!fresh.starred.contains_key("song-1"), "recreated user inherits no stars");
    }

    #[tokio::test]
    async fn now_playing_insert_with_a_stale_epoch_is_dropped() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let entry = |epoch: u64| NowPlayingEntry {
            username: "alice".to_string(),
            track_id: "song-1".to_string(),
            client: "phone".to_string(),
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch,
        };
        store.set_now_playing(entry(store.epoch("alice")));
        assert_eq!(store.now_playing_entries().len(), 1, "entry of the current epoch lands");
        store.retire_user("alice").await.expect("retire");
        store.prepare_new_user("alice").await.expect("prepare recreated user");
        assert!(store.now_playing_entries().is_empty(), "retire drops the entries");
        store.set_now_playing(entry(0));
        assert!(store.now_playing_entries().is_empty(), "insert of the old incarnation is dropped");
        store.set_now_playing(entry(store.epoch("alice")));
        assert_eq!(store.now_playing_entries().len(), 1, "entry of the new epoch lands");
    }

    #[tokio::test]
    async fn lastfm_attempts_never_repeat_across_recreation() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let (first_attempt, first_epoch) = store.begin_lastfm_auth("alice").await.expect("first begin");
        let (bob_attempt, _) = store.begin_lastfm_auth("bob").await.expect("bob begin");
        assert_eq!(bob_attempt, first_attempt + 1, "attempts come from one store-wide counter");
        store.retire_user("alice").await.expect("retire");
        store.prepare_new_user("alice").await.expect("prepare recreated user");
        let (second_attempt, second_epoch) = store.begin_lastfm_auth("alice").await.expect("second begin");
        assert_eq!(second_attempt, bob_attempt + 1, "recreated user never reuses an attempt number");
        assert_eq!(second_epoch, first_epoch + 1);
        let pending_epoch = store.epoch("alice");
        assert_eq!(pending_epoch, second_epoch);
    }
}
