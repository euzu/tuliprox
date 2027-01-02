use super::{
    records::StoredPlaylistHeader, PlaylistData, MAX_BOOKMARKS, MAX_COMMENT_CHARS, MAX_NAME_CHARS, MAX_PLAYLISTS,
    MAX_PLAYLIST_ENTRIES, MAX_PLAY_QUEUE_ENTRIES, MAX_PLAY_STATS, MAX_RATINGS, MAX_SCROBBLE_BATCH, MAX_STARRED,
};
use serde::{Deserialize, Serialize};
use std::fmt;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

/// One play count for a track.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayStat {
    pub count: u64,
    pub last_ms: i64,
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

/// The scrobble connection state of one loaded user state: which
/// providers hold a credential, and the generation of each
/// connection. Credentials themselves never leave the store here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrobbleConnections {
    pub listenbrainz_connected: bool,
    pub listenbrainz_connection_id: u64,
    pub lastfm_connected: bool,
    pub lastfm_connection_id: u64,
}

/// One now playing entry. In memory only, never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlayingEntry {
    pub key: String,
    pub username: String,
    pub track_id: String,
    pub client: String,
    /// Trusted report origin: a Web adapter report carries true,
    /// a REST report false. Rows replace only within one origin,
    /// so a REST client named like the Web player never replaces
    /// the browser row. The client name stays for display.
    pub from_web: bool,
    pub player_id: i64,
    pub started_ms: i64,
    /// Moment after which this entry counts as expired and the next
    /// update prunes it.
    pub expires_at_ms: i64,
    /// Incarnation epoch of the account when the entry was accepted.
    /// Entries of an older incarnation never show as now playing.
    pub epoch: u64,
    /// Report sequence the store assigned on acceptance. Zero
    /// stays unassigned; a report compares its sequence to tell
    /// its own row from a newer report of the same client.
    pub report_seq: u64,
}

/// One live Web UI playback attempt. In memory only, never
/// persisted. A now-playing report registers or refreshes the
/// attempt of its playback id; a submission counts only while its
/// named attempt is live for the same track. Admission claims the
/// attempt (`recording`) until the play is stored, then marks it
/// `recorded`: it stays in the bounded map until it expires, and
/// a retry naming it answers recorded without counting or
/// forwarding the play again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPlaybackAttempt {
    pub playback_id: String,
    pub track_id: String,
    pub started_ms: i64,
    pub expires_at_ms: i64,
    pub recorded: bool,
    pub recording: bool,
    /// Token of the in-flight claim, zero while unclaimed. Only
    /// the exact claim that took it may release or confirm it, so
    /// a retiring request never frees a successor claim that
    /// reuses the same key, track and playback id.
    pub claim_token: u64,
}

/// Admission outcome of one Web UI play report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebPlayAdmission {
    /// The report may count. A named submission claims its
    /// attempt until the caller confirms or releases it.
    Admitted,
    /// The named attempt already recorded its play. The caller
    /// answers recorded true and counts and forwards nothing.
    AlreadyRecorded,
    /// No live evidence, a claim already in flight, or the
    /// per-minute budget is spent. Nothing is counted.
    Dropped,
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
    /// A visible playlist position outside the visible entries.
    InvalidPosition,
    /// A playlist edit bound to a revision another write already
    /// passed. The stored playlist stays as the newer write left it.
    PlaylistSuperseded,
    /// A position write bound to a position version an accepted
    /// write already passed. The stored position stays as the
    /// newer write left it.
    PositionSuperseded,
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
            Self::InvalidPosition => write!(f, "invalid position"),
            Self::PlaylistSuperseded => write!(f, "playlist edit superseded by a newer edit"),
            Self::PositionSuperseded => write!(f, "position write superseded by a newer write"),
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

/// Fails when one scrobble call carries more ids than the batch limit.
pub fn ensure_scrobble_batch(count: usize) -> Result<(), UserStateError> {
    if count > MAX_SCROBBLE_BATCH {
        return Err(UserStateError::limit(format!("scrobble batch limit of {MAX_SCROBBLE_BATCH} entries exceeded")));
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

/// Fails when `count` reaches the starred limit.
pub fn ensure_starred_room(count: usize) -> Result<(), UserStateError> {
    if count >= MAX_STARRED {
        return Err(UserStateError::limit(format!("starred limit of {MAX_STARRED} reached")));
    }
    Ok(())
}

/// Fails when `count` reaches the ratings limit.
pub fn ensure_rating_room(count: usize) -> Result<(), UserStateError> {
    if count >= MAX_RATINGS {
        return Err(UserStateError::limit(format!("rating limit of {MAX_RATINGS} reached")));
    }
    Ok(())
}

/// Fails when `count` reaches the play stats limit.
pub fn ensure_play_room(count: usize) -> Result<(), UserStateError> {
    if count >= MAX_PLAY_STATS {
        return Err(UserStateError::limit(format!("play stats limit of {MAX_PLAY_STATS} reached")));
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

/// Header fields of one playlist without its entries, for list
/// paging that must not clone whole user states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistHeaderInfo {
    pub id: String,
    pub name: String,
    pub comment: Option<String>,
    pub public: bool,
    pub created_ms: i64,
    pub changed_ms: i64,
    pub source_url: Option<String>,
    pub revision: u64,
    /// Entry count from the header record, so a listing answers
    /// counts without reading any entry record.
    pub entry_count: usize,
}

impl PlaylistHeaderInfo {
    pub fn from_playlist(playlist: &PlaylistData) -> Self {
        Self {
            id: playlist.id.clone(),
            name: playlist.name.clone(),
            comment: playlist.comment.clone(),
            public: playlist.public,
            created_ms: playlist.created_ms,
            changed_ms: playlist.changed_ms,
            source_url: playlist.source_url.clone(),
            revision: playlist.revision,
            entry_count: playlist.entries.len(),
        }
    }

    pub(super) fn from_header(header: &StoredPlaylistHeader) -> Self {
        Self {
            id: header.id.clone(),
            name: header.name.clone(),
            comment: header.comment.clone(),
            public: header.public,
            created_ms: header.created_ms,
            changed_ms: header.changed_ms,
            source_url: header.source_url.clone(),
            revision: header.revision,
            entry_count: header.entry_count,
        }
    }
}

/// One unloaded user's playlists as the disk listing sees them:
/// headers only, in stored list order. Entry lists stay on disk
/// until a caller reads one playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskUserListing {
    pub username: String,
    pub playlists: Vec<PlaylistHeaderInfo>,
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
    /// In `update_if_epoch`, after loading and before the commit.
    BeforeCommit,
    /// In `flush_user_if_epoch`, before the flush selects its
    /// entry. Lets a test replace the account between the
    /// commit the flush binds to and the flush itself.
    BeforeFlush,
    /// In the flush write, after the retired check and before the
    /// database write, with the entry write lock held.
    BeforeAtomicWrite,
    /// Inside the dispatched blocking write of one flush, with
    /// the owned write gate held by the blocking closure.
    DuringAtomicWrite,
    /// In the flush write, when a vanished database sends the
    /// retry into its baseline reconcile.
    BeforeRetryReconcile,
}

/// A test hold on one key at one gate point. The call that reaches
/// the gate counts itself in `entered` and waits for `release`.
#[cfg(test)]
pub struct TestLoadHold {
    pub(super) key: String,
    pub(super) point: TestGatePoint,
    pub(super) entered: AtomicU64,
    pub(super) released: tokio::sync::watch::Sender<bool>,
}

#[cfg(test)]
impl TestLoadHold {
    /// How many calls reached the gate so far.
    pub fn entered_count(&self) -> u64 { self.entered.load(Ordering::SeqCst) }

    /// Lets every parked call continue.
    pub fn release(&self) { let _ = self.released.send(true); }

    /// Keeps one receiver alive, so a release after the parked
    /// call dropped its own receiver still stores its value.
    pub fn subscribe_released(&self) -> tokio::sync::watch::Receiver<bool> { self.released.subscribe() }
}
