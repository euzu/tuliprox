//! Per-user Subsonic state: stars, ratings, play stats, playlists, the
//! play queue and bookmarks, plus the in-memory now playing list.
//!
//! One B+Tree file per account under `<storage_dir>/subsonic/users/`,
//! named by the hex blake3 hash of the account state key
//! `music:<music_id>`. Each record holds one item of the state (one
//! star, rating, playlist, queue entry and so on), so a flush writes
//! only the records that changed since the last persisted snapshot.
//! An account without a music id has no key and no music state access.
//! The watch progress store follows
//! the same one-file-per-user pattern, but it reloads the file on
//! every operation; this store keeps the state in memory while it
//! is touched, because browsing reads annotations on every request
//! and scrobble bursts must not rewrite a file each time. A sweep
//! task unloads a state after five idle minutes: it flushes dirty
//! records first, then drops the resident copy, and the next
//! access loads it again from disk.
//!
//! Invariant: every read-modify-write runs as one synchronous closure
//! under the per-user lock, so no std lock is held across an await.
//! Persisting happens after the commit: a per-user version guards each
//! write, an async mutex serializes the file writes, a write of an older
//! version never overwrites a newer one, and commits debounce behind a
//! short flush delay (or flush at once on shutdown).

mod accounts;
mod db;
mod disk_listing;
mod flush;
mod playback;
mod queue;
mod records;
mod store;
mod types;
mod user_data;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use self::db::write_state_db_for_test;
pub(crate) use self::queue::seeded_shuffle;
pub use self::{disk_listing::MAX_DISK_LISTING_FILES, queue::*, store::SubsonicUserState, types::*, user_data::*};
use std::{
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};

/// How long a pending `Last.fm` authorization stays valid, in milliseconds.
pub const LASTFM_PENDING_TTL_MS: i64 = 10 * 60 * 1000;

pub const MAX_PLAYLISTS: usize = 200;
pub const MAX_PLAYLIST_ENTRIES: usize = 5000;
pub const MAX_PLAY_QUEUE_ENTRIES: usize = 5000;
pub const MAX_BOOKMARKS: usize = 1000;
/// Starred items kept per user. One record per item on disk; the
/// resident copy leaves with the idle unload.
pub const MAX_STARRED: usize = 50000;
/// Ratings kept per user, same residency as the stars.
pub const MAX_RATINGS: usize = 50000;
/// Play stats kept per user, same residency as the stars.
pub const MAX_PLAY_STATS: usize = 50000;
pub const MAX_NOW_PLAYING_PER_USER: usize = 100;
pub const MAX_NOW_PLAYING_TOTAL: usize = 1000;
pub const MAX_NAME_CHARS: usize = 256;
pub const MAX_COMMENT_CHARS: usize = 1024;
pub const MAX_RECENT_PLAYS: usize = 1500;
/// Most track ids one scrobble call may carry. A larger batch
/// answers the limit error and counts nothing.
pub const MAX_SCROBBLE_BATCH: usize = 500;
/// Admitted Web UI play reports per user per minute.
pub const MAX_WEB_REPORTS_PER_MINUTE: usize = 60;
/// Length of the Web UI play report window in milliseconds.
pub const WEB_REPORT_WINDOW_MS: i64 = 60_000;
/// Live Web UI playback attempts kept per user. A ninth start
/// evicts the oldest attempt, whose submission then counts
/// nothing.
pub const MAX_WEB_PLAYBACKS_PER_USER: usize = 8;
/// Longest accepted client playback id in chars. Longer or empty
/// ids count as unset and the server mints one instead.
pub const MAX_PLAYBACK_ID_CHARS: usize = 128;
/// Spacing of the queue order keys. An insert between two
/// neighbours takes the midpoint of their orders; the whole
/// queue renumbers in one batch when no gap is left.
pub const QUEUE_ORDER_STEP: u64 = 1 << 20;
pub(super) const FLUSH_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// How often the idle sweep looks for unloadable states.
pub(super) const IDLE_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a loaded state may idle before the sweep unloads it.
/// While loaded, its maps, tracking sets and playlist baselines
/// stay resident, bounded by the per-user caps; the unload drops
/// every one of them.
pub(super) const IDLE_UNLOAD_AFTER: std::time::Duration = std::time::Duration::from_secs(300);
/// How long one disk listing stays reusable. Writes in this process
/// land in loaded memory first, so a short listing cache only delays
/// files that appear on disk from outside.
pub(super) const DISK_LISTING_TTL: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The accepted form of one client playback id: trimmed, within
/// bounds. An unset or overlong id counts as unnamed everywhere
/// ids are handled, so registration, dedup and storage agree.
pub fn web_playback_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|id| !id.is_empty() && id.chars().count() <= MAX_PLAYBACK_ID_CHARS).map(str::to_string)
}

/// The current unix time in milliseconds.
pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

/// The file stem of one music state key: the hex blake3 hash of
/// the complete key.
pub(super) fn state_stem(key: &str) -> String { tuliprox_core::model::music_state_stem(key) }
