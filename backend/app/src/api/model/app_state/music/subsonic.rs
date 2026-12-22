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

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tuliprox_repository::{BPlusTree, BPlusTreeQuery, BPlusTreeUpdate, FlushPolicy};

/// How long a pending `Last.fm` authorization stays valid, in milliseconds.
pub const LASTFM_PENDING_TTL_MS: i64 = 10 * 60 * 1000;
use tokio_util::sync::CancellationToken;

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
const FLUSH_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// How often the idle sweep looks for unloadable states.
const IDLE_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a loaded state may idle before the sweep unloads it.
/// While loaded, its maps, tracking sets and playlist baselines
/// stay resident, bounded by the per-user caps; the unload drops
/// every one of them.
const IDLE_UNLOAD_AFTER: std::time::Duration = std::time::Duration::from_secs(300);
/// How long one disk listing stays reusable. Writes in this process
/// land in loaded memory first, so a short listing cache only delays
/// files that appear on disk from outside.
const DISK_LISTING_TTL: std::time::Duration = std::time::Duration::from_secs(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

/// The accepted form of one client playback id: trimmed, within
/// bounds. An unset or overlong id counts as unnamed everywhere
/// ids are handled, so registration, dedup and storage agree.
pub fn web_playback_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|id| !id.is_empty() && id.chars().count() <= MAX_PLAYBACK_ID_CHARS).map(str::to_string)
}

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
    /// Stable list order, assigned at creation from the per-user
    /// counter and never changed afterwards. A removal leaves a
    /// gap instead of rewriting the playlists behind it.
    #[serde(default)]
    pub order: u64,
    /// Edit revision of this playlist. Every successful edit grows
    /// it, so a client binding its edit to the revision it read
    /// never applies positions to a playlist another write changed.
    #[serde(default)]
    pub revision: u64,
}

impl PlaylistData {
    /// Grows the edit revision past zero on every change.
    pub fn bump_revision(&mut self) {
        let next = self.revision.wrapping_add(1);
        self.revision = if next == 0 { 1 } else { next };
    }
}

/// One queue entry in memory: its order key, its stable entry
/// id and its track id. Entries stay sorted by order key, so the
/// vector order is the queue order and an edit touches only the
/// entries it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntryData {
    pub order: u64,
    pub entry_id: u64,
    pub track_id: String,
}

/// The saved play queue of one user. Entry ids come from the
/// per-user monotonic counter and never change for the life of an
/// entry; `revision` grows on every content change (queue edits
/// and Subsonic saves) and anchors the position writes, which
/// never bump it. Both counters sit at the end of the stored
/// meta record.
#[derive(Debug, Clone, Default, Eq, Serialize, Deserialize)]
pub struct QueueData {
    #[serde(default)]
    pub entries: Vec<QueueEntryData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_entry_id: Option<u64>,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub changed_ms: i64,
    #[serde(default)]
    pub changed_by: String,
    /// Next entry id to hand out. Appended last with `revision`,
    /// so older records decode with both at zero.
    #[serde(default)]
    pub next_entry_id: u64,
    #[serde(default)]
    pub revision: u64,
    /// Position write version, appended last. Every accepted
    /// position write grows it, so a delayed older save within one
    /// revision never overwrites a newer position.
    #[serde(default)]
    pub position_version: u64,
    /// Order keys the mutating methods changed or created since
    /// the last `replace_queue` consumed them. Memory only, and
    /// equality ignores both tracking sets.
    #[serde(skip)]
    pub(crate) dirty_orders: std::collections::BTreeSet<u64>,
    /// Order keys the mutating methods removed since the last
    /// `replace_queue` consumed them. Memory only.
    #[serde(skip)]
    pub(crate) removed_orders: std::collections::BTreeSet<u64>,
}

impl PartialEq for QueueData {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.current_entry_id == other.current_entry_id
            && self.position_ms == other.position_ms
            && self.changed_ms == other.changed_ms
            && self.changed_by == other.changed_by
            && self.next_entry_id == other.next_entry_id
            && self.revision == other.revision
            && self.position_version == other.position_version
    }
}

/// The orders for `count` entries inserted at `at`, spaced
/// between the neighbours there. `None` when no gap is left and
/// the caller renumbers the whole queue instead.
fn orders_for_insert(entries: &[QueueEntryData], at: usize, count: usize) -> Option<Vec<u64>> {
    if count == 0 {
        return Some(Vec::new());
    }
    let step = |index: usize| QUEUE_ORDER_STEP.saturating_mul(u64::try_from(index + 1).unwrap_or(u64::MAX));
    let prev = if at == 0 { None } else { entries.get(at - 1).map(|entry| entry.order) };
    let next = entries.get(at).map(|entry| entry.order);
    let orders: Vec<u64> = match (prev, next) {
        (None, None) => (0..count).map(step).collect(),
        (Some(prev), None) => {
            let mut result = Vec::with_capacity(count);
            for index in 0..count {
                result.push(prev.checked_add(step(index))?);
            }
            result
        }
        (None, Some(next)) => {
            let mut result = Vec::with_capacity(count);
            for index in 0..count {
                let order = u128::from(next) * u128::try_from(index + 1).ok()? / u128::try_from(count + 1).ok()?;
                if order >= u128::from(next) {
                    return None;
                }
                result.push(u64::try_from(order).ok()?);
            }
            result
        }
        (Some(prev), Some(next)) => {
            if next <= prev {
                return None;
            }
            let gap = u128::from(next - prev);
            let mut result = Vec::with_capacity(count);
            for index in 0..count {
                let order =
                    u128::from(prev) + gap * u128::try_from(index + 1).ok()? / u128::try_from(count + 1).ok()?;
                if order <= u128::from(prev) || order >= u128::from(next) {
                    return None;
                }
                result.push(u64::try_from(order).ok()?);
            }
            result
        }
    };
    if orders.windows(2).any(|pair| pair[0] >= pair[1]) {
        return None;
    }
    Some(orders)
}

/// Fisher-Yates shuffle driven by one linear generator. The
/// seed keeps shuffles of the same segment reproducible.
pub(crate) fn seeded_shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed };
    for index in (1..items.len()).rev() {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let other = usize::try_from(state >> 33).unwrap_or(usize::MAX) % (index + 1);
        items.swap(index, other);
    }
}

impl QueueData {
    /// The position of one entry id in queue order.
    pub fn entry_index(&self, entry_id: u64) -> Option<usize> {
        self.entries.iter().position(|entry| entry.entry_id == entry_id)
    }

    /// The next per-user entry id. Zero stays unused, even across
    /// a wrap, because reads treat it as "nothing handed out yet".
    fn take_entry_id(&mut self) -> u64 {
        let id = self.next_entry_id.max(1);
        self.next_entry_id = id.saturating_add(1);
        if self.next_entry_id == 0 {
            self.next_entry_id = 1;
        }
        id
    }

    /// Tracks one order key whose entry record appeared or
    /// changed, for the next `replace_queue`.
    fn record_dirty_order(&mut self, order: u64) {
        self.removed_orders.remove(&order);
        self.dirty_orders.insert(order);
    }

    /// Tracks one order key whose entry record vanished, for
    /// the next `replace_queue`.
    fn record_removed_order(&mut self, order: u64) {
        self.dirty_orders.remove(&order);
        self.removed_orders.insert(order);
    }

    /// Tracks an entry moving from one order key to another.
    fn record_order_change(&mut self, old: u64, new: u64) {
        if old != new {
            self.record_removed_order(old);
        }
        self.record_dirty_order(new);
    }

    /// Respacing every order key in queue order. Only an insert
    /// that finds no gap left calls this, so the batch writes
    /// every entry once and later inserts have room again.
    fn renumber(&mut self) {
        let mut changes: Vec<(u64, u64)> = Vec::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter_mut().enumerate() {
            let order = QUEUE_ORDER_STEP.saturating_mul(u64::try_from(index + 1).unwrap_or(u64::MAX));
            changes.push((entry.order, order));
            entry.order = order;
        }
        for (old, new) in changes {
            self.record_order_change(old, new);
        }
    }

    /// Inserts tracks at `at` with fresh entry ids and returns
    /// the ids in insertion order.
    pub fn insert_at(&mut self, at: usize, track_ids: &[String]) -> Vec<u64> {
        let at = at.min(self.entries.len());
        let mut created = Vec::with_capacity(track_ids.len());
        let mut fresh: Vec<QueueEntryData> = Vec::with_capacity(track_ids.len());
        for track_id in track_ids {
            let entry_id = self.take_entry_id();
            created.push(entry_id);
            fresh.push(QueueEntryData { order: 0, entry_id, track_id: track_id.clone() });
        }
        let renumber = match orders_for_insert(&self.entries, at, fresh.len()) {
            Some(orders) => {
                for (entry, order) in fresh.iter_mut().zip(orders) {
                    entry.order = order;
                    self.record_dirty_order(order);
                }
                false
            }
            None => true,
        };
        // One splice moves the tail once, where inserting each
        // fresh entry in turn would shift it per entry.
        self.entries.splice(at..at, fresh).for_each(drop);
        if renumber {
            self.renumber();
        }
        created
    }

    /// Appends one track at the end and returns its entry id.
    pub fn push_entry(&mut self, track_id: &str) -> u64 {
        self.insert_at(self.entries.len(), &[track_id.to_string()]).into_iter().next().unwrap_or(0)
    }

    /// Moves one entry right after `after`, or to the front when
    /// `after` is unset. The entry keeps its id; only its order
    /// key (or the whole queue on a renumber) changes.
    pub fn move_entry(&mut self, entry_id: u64, after: Option<u64>) -> Result<(), UserStateError> {
        let from = self.entry_index(entry_id).ok_or(UserStateError::Superseded)?;
        if after == Some(entry_id) {
            return Ok(());
        }
        if let Some(after_id) = after {
            if self.entry_index(after_id).is_none() {
                return Err(UserStateError::Superseded);
            }
        }
        let entry = self.entries.remove(from);
        let at = match after {
            None => 0,
            Some(after_id) => self.entry_index(after_id).map_or(0, |index| index + 1),
        };
        if let Some(mut orders) = orders_for_insert(&self.entries, at, 1) {
            let mut entry = entry;
            let new_order = orders.remove(0);
            self.record_order_change(entry.order, new_order);
            entry.order = new_order;
            self.entries.insert(at, entry);
        } else {
            self.entries.insert(at, entry);
            self.renumber();
        }
        Ok(())
    }

    /// Removes the named entries. Removing the current entry
    /// hands the current slot to the next surviving entry (the
    /// previous one at the end) at position zero.
    pub fn remove_entries(&mut self, entry_ids: &[u64]) -> Result<(), UserStateError> {
        let wanted: std::collections::HashSet<u64> = entry_ids.iter().copied().collect();
        let present = self.entries.iter().filter(|entry| wanted.contains(&entry.entry_id)).count();
        if present != wanted.len() {
            return Err(UserStateError::Superseded);
        }
        let removed_current = self.current_entry_id.is_some_and(|current| wanted.contains(&current));
        let mut fallback: Option<u64> = None;
        if removed_current {
            let current = self.current_entry_id.unwrap_or(0);
            let current_index = self.entry_index(current).unwrap_or(0);
            for entry in self.entries.iter().skip(current_index + 1) {
                if !wanted.contains(&entry.entry_id) {
                    fallback = Some(entry.entry_id);
                    break;
                }
            }
            if fallback.is_none() {
                for entry in self.entries[..current_index].iter().rev() {
                    if !wanted.contains(&entry.entry_id) {
                        fallback = Some(entry.entry_id);
                        break;
                    }
                }
            }
        }
        let removed_orders: Vec<u64> =
            self.entries.iter().filter(|entry| wanted.contains(&entry.entry_id)).map(|entry| entry.order).collect();
        for order in removed_orders {
            self.record_removed_order(order);
        }
        self.entries.retain(|entry| !wanted.contains(&entry.entry_id));
        if removed_current {
            self.current_entry_id = fallback;
            self.position_ms = 0;
        }
        Ok(())
    }

    /// Drops every entry after the named one and returns how
    /// many went. When the dropped tail held the current entry,
    /// the named entry becomes current at position zero.
    pub fn remove_after(&mut self, entry_id: u64) -> Result<usize, UserStateError> {
        let at = self.entry_index(entry_id).ok_or(UserStateError::Superseded)?;
        let removed_current =
            self.current_entry_id.is_some_and(|current| self.entry_index(current).is_some_and(|index| index > at));
        let removed = self.entries.len() - at - 1;
        let removed_orders: Vec<u64> = self.entries[at + 1..].iter().map(|entry| entry.order).collect();
        for order in removed_orders {
            self.record_removed_order(order);
        }
        self.entries.truncate(at + 1);
        if removed_current {
            self.current_entry_id = Some(entry_id);
            self.position_ms = 0;
        }
        Ok(removed)
    }

    /// Shuffles the entries after the named one, or every entry
    /// when no entry is named. Entries keep their ids; only
    /// their order keys change, rewritten for the shuffled
    /// segment in one batch.
    pub fn shuffle_after(&mut self, entry_id: Option<u64>, seed: u64) -> Result<(), UserStateError> {
        let start = match entry_id {
            None => 0,
            Some(id) => self.entry_index(id).ok_or(UserStateError::Superseded)? + 1,
        };
        if start >= self.entries.len() {
            return Ok(());
        }
        seeded_shuffle(&mut self.entries[start..], seed);
        self.rewrite_segment_orders(start);
        Ok(())
    }

    /// Respacing the order keys of the segment from `start` on,
    /// behind the entry before it. Falls back to a whole-queue
    /// renumber when the segment no longer fits behind the anchor.
    fn rewrite_segment_orders(&mut self, start: usize) {
        let base = if start == 0 { 0 } else { self.entries[start - 1].order };
        let mut previous = base;
        let mut fits = true;
        let mut changes: Vec<(u64, u64)> = Vec::new();
        for (index, entry) in self.entries.iter_mut().skip(start).enumerate() {
            let offset = QUEUE_ORDER_STEP
                .checked_mul(u64::try_from(index + 1).unwrap_or(u64::MAX))
                .and_then(|step| base.checked_add(step));
            match offset {
                Some(order) if order > previous => {
                    changes.push((entry.order, order));
                    entry.order = order;
                    previous = order;
                }
                _ => {
                    fits = false;
                    break;
                }
            }
        }
        for (old, new) in changes {
            self.record_order_change(old, new);
        }
        if !fits {
            self.renumber();
        }
    }

    /// Drops every entry and the current slot.
    pub fn clear_entries(&mut self) {
        let removed_orders: Vec<u64> = self.entries.iter().map(|entry| entry.order).collect();
        for order in removed_orders {
            self.record_removed_order(order);
        }
        self.entries.clear();
        self.current_entry_id = None;
        self.position_ms = 0;
    }

    /// Sets the current entry and position in one step.
    pub fn set_current_entry(&mut self, entry_id: u64, position_ms: i64) -> Result<(), UserStateError> {
        if self.entry_index(entry_id).is_none() {
            return Err(UserStateError::Superseded);
        }
        self.current_entry_id = Some(entry_id);
        self.position_ms = position_ms.max(0);
        Ok(())
    }

    /// Grows the revision past zero on every content change.
    pub fn bump_revision(&mut self) {
        let next = self.revision.wrapping_add(1);
        self.revision = if next == 0 { 1 } else { next };
    }

    /// Grows the position version past zero on every accepted
    /// position write. Content edits leave it alone and return
    /// the current value to the writer.
    pub fn bump_position_version(&mut self) {
        let next = self.position_version.wrapping_add(1);
        self.position_version = if next == 0 { 1 } else { next };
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
/// session key are secrets and never appear in debug output. Commits
/// mutate the state through the `set_*` and `remove_*` helpers of this
/// type, which record the touched record keys, so a flush writes only
/// those records.
#[derive(Clone, Default, Serialize, Deserialize)]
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
    /// Generation of the current `ListenBrainz` connection. Every
    /// token change grows it, so a queued scrobble can tell the
    /// connection it was queued for from a replacement.
    #[serde(default)]
    pub listenbrainz_connection_id: u64,
    /// Generation of the current `Last.fm` connection. Every session
    /// install, disconnect and clearing grows it, for the same
    /// reason as the `ListenBrainz` generation.
    #[serde(default)]
    pub lastfm_connection_id: u64,
    /// Counted plays, oldest first, capped at `MAX_RECENT_PLAYS`.
    /// Each entry serializes as a compact `[track_id, played_at_ms]`
    /// array.
    #[serde(default)]
    pub recent_plays: Vec<(String, i64)>,
    /// Order the next created playlist gets. Stored in the meta
    /// record and only ever grows, so playlist orders stay stable
    /// for the life of the state.
    #[serde(default)]
    pub next_playlist_order: u64,
    /// Sequence the next counted play gets. Stored in the meta
    /// record; each play record carries its own sequence, so a play
    /// keeps its key when the oldest play leaves at the cap.
    #[serde(default)]
    pub next_play_seq: u64,
    /// Sequence of each recent play, parallel to `recent_plays`.
    /// Memory only: the stored record carries its own copy.
    #[serde(skip)]
    pub recent_play_seqs: Vec<u64>,
    /// Web playback id of each recent play, parallel to
    /// `recent_plays`; empty for a play without one. Memory only:
    /// the stored record carries its own copy. A submission whose
    /// id is already recorded here answers recorded without
    /// counting again, also after the live attempt expired.
    #[serde(skip)]
    pub recent_playback_ids: Vec<String>,
    /// Whether each recent play arrived through the Web adapter,
    /// parallel to `recent_plays`. Memory only: the stored record
    /// carries its own copy. Only a Web-recorded play satisfies
    /// the Web receipt lookup, so an id a REST caller supplied
    /// never answers a Web submission.
    #[serde(skip)]
    pub recent_playback_from_web: Vec<bool>,
    /// Entry list of each playlist as of its last tracked edit,
    /// so an edit tracks only the entry records it touched.
    /// Resident only while the state is loaded; the idle unload
    /// drops it with the rest of the state. Its size mirrors the
    /// playlist entries, bounded by the playlist caps.
    #[serde(skip)]
    pub(crate) playlist_entry_baseline: HashMap<String, Vec<String>>,
    /// Records this state changed since the last flush took them.
    /// Memory only; equality ignores both tracking sets.
    #[serde(skip)]
    pub(crate) dirty_records: BTreeSet<StateKey>,
    /// Records this state removed since the last flush took them.
    #[serde(skip)]
    pub(crate) removed_records: BTreeSet<StateKey>,
}

impl PartialEq for UserStateData {
    fn eq(&self, other: &Self) -> bool {
        self.username == other.username
            && self.version == other.version
            && self.starred == other.starred
            && self.ratings == other.ratings
            && self.plays == other.plays
            && self.playlists == other.playlists
            && self.play_queue == other.play_queue
            && self.bookmarks == other.bookmarks
            && self.listenbrainz_token == other.listenbrainz_token
            && self.lastfm == other.lastfm
            && self.lastfm_auth_attempt == other.lastfm_auth_attempt
            && self.listenbrainz_connection_id == other.listenbrainz_connection_id
            && self.lastfm_connection_id == other.lastfm_connection_id
            && self.recent_plays == other.recent_plays
            && self.next_playlist_order == other.next_playlist_order
            && self.next_play_seq == other.next_play_seq
            && self.recent_play_seqs == other.recent_play_seqs
            && self.recent_playback_ids == other.recent_playback_ids
            && self.recent_playback_from_web == other.recent_playback_from_web
    }
}

impl UserStateData {
    /// Marks the next `ListenBrainz` connection generation.
    pub fn bump_listenbrainz_connection(&mut self) {
        self.listenbrainz_connection_id = self.listenbrainz_connection_id.saturating_add(1);
    }

    /// Marks the next `Last.fm` connection generation.
    pub fn bump_lastfm_connection(&mut self) {
        self.lastfm_connection_id = self.lastfm_connection_id.saturating_add(1);
    }

    /// Records one changed record key for the next flush.
    fn mark_dirty(&mut self, key: StateKey) {
        self.removed_records.remove(&key);
        self.dirty_records.insert(key);
    }

    /// Records one removed record key for the next flush.
    fn mark_removed(&mut self, key: StateKey) {
        self.dirty_records.remove(&key);
        self.removed_records.insert(key);
    }

    /// Sets the star time of one track and tracks its record.
    pub fn set_starred(&mut self, id: String, starred_ms: i64) {
        self.starred.insert(id.clone(), starred_ms);
        self.mark_dirty((KIND_STAR, id));
    }

    /// Removes the star of one track and tracks the removal.
    pub fn remove_starred(&mut self, id: &str) {
        if self.starred.remove(id).is_some() {
            self.mark_removed((KIND_STAR, id.to_string()));
        }
    }

    /// Sets the rating of one item and tracks its record.
    pub fn set_rating(&mut self, id: String, rating: i64) {
        self.ratings.insert(id.clone(), rating);
        self.mark_dirty((KIND_RATING, id));
    }

    /// Removes the rating of one item and tracks the removal.
    pub fn remove_rating(&mut self, id: &str) {
        if self.ratings.remove(id).is_some() {
            self.mark_removed((KIND_RATING, id.to_string()));
        }
    }

    /// Sets the play stats of one track and tracks its record.
    pub fn set_play(&mut self, id: String, play: PlayStat) {
        self.plays.insert(id.clone(), play);
        self.mark_dirty((KIND_PLAY, id));
    }

    /// Counts one play of a track at `played_at_ms` and tracks it.
    pub fn record_play(&mut self, id: &str, played_at_ms: i64) {
        let stat = self.plays.entry(id.to_string()).or_default();
        stat.count = stat.count.saturating_add(1);
        stat.last_ms = stat.last_ms.max(played_at_ms);
        self.mark_dirty((KIND_PLAY, id.to_string()));
    }

    /// Tracks the entry records one playlist edit touched: the
    /// positions whose track changed against the tracked
    /// baseline, plus the vanished tail positions. The baseline
    /// then advances to the current entries, so the next edit
    /// diffs against them.
    fn track_playlist_entries(&mut self, id: &str, current: &[String]) {
        let baseline = self.playlist_entry_baseline.remove(id).unwrap_or_default();
        let span = baseline.len().max(current.len());
        for position in 0..span {
            match (baseline.get(position), current.get(position)) {
                (Some(old), Some(new)) if old == new => {}
                (_, Some(_)) => self.mark_dirty(playlist_entry_key(id, position)),
                (Some(_), None) => self.mark_removed(playlist_entry_key(id, position)),
                (None, None) => {}
            }
        }
        self.playlist_entry_baseline.insert(id.to_string(), current.to_vec());
    }

    /// Inserts one playlist or replaces the one with its id, and
    /// tracks its header plus the entry records that changed.
    pub fn upsert_playlist(&mut self, playlist: PlaylistData) {
        let key = (KIND_PLAYLIST, playlist.id.clone());
        self.track_playlist_entries(&playlist.id, &playlist.entries);
        match self.playlists.iter_mut().find(|existing| existing.id == playlist.id) {
            Some(existing) => *existing = playlist,
            None => self.playlists.push(playlist),
        }
        self.mark_dirty(key);
    }

    /// Removes one playlist and tracks the removal of its header
    /// and entry records. Answers whether the playlist was present.
    pub fn remove_playlist(&mut self, id: &str) -> bool {
        let tracked = self.playlist_entry_baseline.remove(id);
        let before = self.playlists.len();
        let mut stored_len = 0_usize;
        self.playlists.retain(|playlist| {
            if playlist.id == id {
                stored_len = playlist.entries.len();
            }
            playlist.id != id
        });
        let removed = self.playlists.len() != before;
        if removed {
            self.mark_removed((KIND_PLAYLIST, id.to_string()));
            let span = tracked.as_ref().map_or(stored_len, Vec::len).max(stored_len);
            for position in 0..span {
                self.mark_removed(playlist_entry_key(id, position));
            }
        }
        removed
    }

    /// Tracks the playlist one `iter_mut` edit just changed: its
    /// header plus the entry records the edit touched.
    pub fn touch_playlist(&mut self, id: &str) {
        let current = self.playlists.iter().find(|playlist| playlist.id == id).map(|playlist| playlist.entries.clone());
        if let Some(current) = current {
            self.track_playlist_entries(id, &current);
            self.mark_dirty((KIND_PLAYLIST, id.to_string()));
        }
    }

    /// Sets one bookmark and tracks its record. An existing
    /// bookmark keeps its creation time.
    pub fn set_bookmark(&mut self, id: String, bookmark: BookmarkData) {
        self.bookmarks.insert(id.clone(), bookmark);
        self.mark_dirty((KIND_BOOKMARK, id));
    }

    /// Creates or updates one bookmark from a play report.
    pub fn upsert_bookmark(&mut self, id: String, position_ms: i64, comment: String, now_ms: i64) {
        let bookmark = self.bookmarks.entry(id.clone()).or_insert(BookmarkData {
            position_ms,
            comment: comment.clone(),
            created_ms: now_ms,
            changed_ms: now_ms,
        });
        bookmark.position_ms = position_ms;
        bookmark.comment = comment;
        bookmark.changed_ms = now_ms;
        self.mark_dirty((KIND_BOOKMARK, id));
    }

    /// Removes the bookmark of one track and tracks it.
    pub fn remove_bookmark(&mut self, id: &str) {
        if self.bookmarks.remove(id).is_some() {
            self.mark_removed((KIND_BOOKMARK, id.to_string()));
        }
    }

    /// Sets the `ListenBrainz` token and tracks its record. Answers
    /// whether the token changed.
    pub fn set_listenbrainz_token(&mut self, token: Option<String>) -> bool {
        if self.listenbrainz_token == token {
            return false;
        }
        if token.is_some() {
            self.listenbrainz_token = token;
            self.mark_dirty((KIND_LISTENBRAINZ, String::new()));
        } else {
            self.listenbrainz_token = None;
            self.mark_removed((KIND_LISTENBRAINZ, String::new()));
        }
        true
    }

    /// Sets the Last.fm session and tracks its record. Answers
    /// whether the session changed.
    pub fn set_lastfm(&mut self, session: Option<LastFmSessionData>) -> bool {
        if self.lastfm == session {
            return false;
        }
        if session.is_some() {
            self.lastfm = session;
            self.mark_dirty((KIND_LASTFM, String::new()));
        } else {
            self.lastfm = None;
            self.mark_removed((KIND_LASTFM, String::new()));
        }
        true
    }

    /// Replaces the play queue and tracks every entry record
    /// whose order key appeared, vanished or changed value. A
    /// queue edited from the stored one carries the order keys
    /// its edits touched, so only those keys resolve here, plus
    /// a merge pass that deletes stored orders the new queue no
    /// longer holds; a directly built queue without tracking
    /// falls back to a two-pointer diff over the sorted entry
    /// slices by reference.
    pub fn replace_queue(&mut self, queue: QueueData) {
        let mut queue = queue;
        let dirty_orders = std::mem::take(&mut queue.dirty_orders);
        let removed_orders = std::mem::take(&mut queue.removed_orders);
        if dirty_orders.is_empty() && removed_orders.is_empty() {
            let mut changed: Vec<u64> = Vec::new();
            let mut vanished: Vec<u64> = Vec::new();
            {
                let old = &self.play_queue.entries;
                let mut new_index = 0;
                let mut old_index = 0;
                while old_index < old.len() || new_index < queue.entries.len() {
                    enum Step {
                        Both,
                        OldOnly,
                        NewOnly,
                    }
                    let step = match (old.get(old_index), queue.entries.get(new_index)) {
                        (Some(old_entry), Some(new_entry)) => match old_entry.order.cmp(&new_entry.order) {
                            std::cmp::Ordering::Equal => Step::Both,
                            std::cmp::Ordering::Less => Step::OldOnly,
                            std::cmp::Ordering::Greater => Step::NewOnly,
                        },
                        (Some(_), None) => Step::OldOnly,
                        (None, Some(_)) => Step::NewOnly,
                        (None, None) => break,
                    };
                    match step {
                        Step::Both => {
                            let old_entry = &old[old_index];
                            let new_entry = &queue.entries[new_index];
                            if old_entry.entry_id != new_entry.entry_id || old_entry.track_id != new_entry.track_id {
                                changed.push(new_entry.order);
                            }
                            old_index += 1;
                            new_index += 1;
                        }
                        Step::OldOnly => {
                            vanished.push(old[old_index].order);
                            old_index += 1;
                        }
                        Step::NewOnly => {
                            changed.push(queue.entries[new_index].order);
                            new_index += 1;
                        }
                    }
                }
            }
            for order in changed {
                self.mark_dirty(queue_entry_key(order));
            }
            for order in vanished {
                self.mark_removed(queue_entry_key(order));
            }
        } else {
            for order in removed_orders.iter().chain(dirty_orders.iter()) {
                let present = {
                    let at = queue.entries.partition_point(|entry| entry.order < *order);
                    queue.entries.get(at).is_some_and(|entry| entry.order == *order)
                };
                if present {
                    self.mark_dirty(queue_entry_key(*order));
                } else {
                    self.mark_removed(queue_entry_key(*order));
                }
            }
            // A queue built fresh instead of edited from the
            // stored one tracks only its new orders, so stored
            // orders that vanished without a tracked removal
            // still need their deletion. Both slices stay sorted
            // by order, so one merge pass finds them.
            let mut vanished: Vec<u64> = Vec::new();
            {
                let new_entries = &queue.entries;
                let mut new_index = 0;
                for entry in &self.play_queue.entries {
                    while new_index < new_entries.len() && new_entries[new_index].order < entry.order {
                        new_index += 1;
                    }
                    let present = new_entries.get(new_index).is_some_and(|next| next.order == entry.order);
                    if !present && !removed_orders.contains(&entry.order) {
                        vanished.push(entry.order);
                    }
                }
            }
            for order in vanished {
                self.mark_removed(queue_entry_key(order));
            }
        }
        self.play_queue = queue;
    }

    /// Applies one accepted queue position write. Only the meta
    /// record changes, so no entry record is tracked.
    pub fn set_queue_position(
        &mut self,
        entry_id: u64,
        position_ms: i64,
        changed_ms: i64,
        changed_by: &str,
    ) -> Result<(), UserStateError> {
        self.play_queue.set_current_entry(entry_id, position_ms)?;
        self.play_queue.bump_position_version();
        self.play_queue.changed_ms = changed_ms;
        self.play_queue.changed_by = changed_by.to_string();
        Ok(())
    }

    /// Append one counted play, keep the history ordered by play
    /// time, and drop the oldest entries past the cap. Each play
    /// takes the next per-user sequence, which stays with the play
    /// for its whole life in the history.
    pub fn record_recent_play(&mut self, track_id: &str, played_at_ms: i64) {
        self.record_recent_play_with_playback_source(track_id, played_at_ms, "", false);
    }

    /// Whether the recorded history already holds this playback
    /// id for this track through the Web adapter. Newest first,
    /// so a retry finds its play at the head of the bounded
    /// history. A play a REST caller recorded under the same id
    /// never matches: the stored source decides which receipt
    /// namespace the id belongs to.
    pub fn recorded_playback_in(&self, track_id: &str, playback_id: &str) -> bool {
        if playback_id.is_empty() {
            return false;
        }
        self.recent_plays
            .iter()
            .zip(&self.recent_playback_ids)
            .zip(&self.recent_playback_from_web)
            .rev()
            .any(|(((track, _), id), from_web)| track == track_id && id == playback_id && *from_web)
    }

    /// Append one counted play under its Web playback id (empty
    /// when the submission named none). The id stays with the
    /// stored record, so a retry answers recorded for as long as
    /// the play sits in the history.
    pub fn record_recent_play_with_playback(&mut self, track_id: &str, played_at_ms: i64, playback_id: &str) {
        self.record_recent_play_with_playback_source(track_id, played_at_ms, playback_id, true);
    }

    /// Append one counted play under a playback id and its
    /// source. `from_web` marks plays the trusted Web adapter
    /// recorded; only they satisfy the Web receipt lookup.
    pub fn record_recent_play_with_playback_source(
        &mut self,
        track_id: &str,
        played_at_ms: i64,
        playback_id: &str,
        from_web: bool,
    ) {
        self.record_recent_plays(&[(track_id.to_string(), played_at_ms)], playback_id, from_web);
    }

    /// Append a batch of counted plays under one playback id and
    /// source, then sort and evict once for the whole batch. Each
    /// play takes the next per-user sequence in batch order.
    pub fn record_recent_plays(&mut self, plays: &[(String, i64)], playback_id: &str, from_web: bool) {
        if plays.is_empty() {
            return;
        }
        // Plays pushed outside this method have no sequence yet;
        // give them the next ones so both lists stay aligned.
        if self.recent_play_seqs.len() < self.recent_plays.len() {
            let missing = self.recent_plays.len() - self.recent_play_seqs.len();
            for offset in 0..missing {
                let seq = self.next_play_seq.saturating_add(u64::try_from(offset).unwrap_or(u64::MAX));
                self.recent_play_seqs.push(seq);
            }
            self.next_play_seq = self.next_play_seq.saturating_add(u64::try_from(missing).unwrap_or(u64::MAX));
            // The newly sequenced plays have no stored record yet.
            let sequenced: Vec<StateKey> = self
                .recent_plays
                .iter()
                .enumerate()
                .map(|(index, (_, played_at_ms))| recent_play_key(*played_at_ms, self.recent_play_seqs[index]))
                .collect();
            for key in sequenced {
                self.mark_dirty(key);
            }
        }
        self.recent_play_seqs.truncate(self.recent_plays.len());
        // Plays pushed outside this method carry no playback id;
        // pad the parallel lists so they stay aligned.
        while self.recent_playback_ids.len() < self.recent_plays.len() {
            self.recent_playback_ids.push(String::new());
        }
        self.recent_playback_ids.truncate(self.recent_plays.len());
        while self.recent_playback_from_web.len() < self.recent_plays.len() {
            self.recent_playback_from_web.push(false);
        }
        self.recent_playback_from_web.truncate(self.recent_plays.len());
        let mut inserted: Vec<(i64, u64)> = Vec::with_capacity(plays.len());
        for (track_id, played_at_ms) in plays {
            let seq = self.next_play_seq;
            self.next_play_seq = self.next_play_seq.saturating_add(1);
            self.recent_plays.push((track_id.clone(), *played_at_ms));
            self.recent_play_seqs.push(seq);
            self.recent_playback_ids.push(playback_id.to_string());
            self.recent_playback_from_web.push(from_web);
            inserted.push((*played_at_ms, seq));
        }
        // Sort plays together with their sequences, ids and
        // sources, so neither leaves the play it was assigned to.
        let mut paired: Vec<((String, i64), u64, String, bool)> = std::mem::take(&mut self.recent_plays)
            .into_iter()
            .zip(std::mem::take(&mut self.recent_play_seqs))
            .zip(std::mem::take(&mut self.recent_playback_ids))
            .zip(std::mem::take(&mut self.recent_playback_from_web))
            .map(|(((play, seq), playback_id), from_web)| (play, seq, playback_id, from_web))
            .collect();
        paired.sort_by_key(|((_, played_at_ms), _, _, _)| *played_at_ms);
        let excess = paired.len().saturating_sub(MAX_RECENT_PLAYS);
        for ((_, played_at_ms), evicted_seq, _, _) in &paired[..excess] {
            self.mark_removed(recent_play_key(*played_at_ms, *evicted_seq));
        }
        paired.drain(..excess);
        // The new plays track even when one sorted past the cap
        // and left again in the same call.
        for (inserted_at_ms, inserted_seq) in inserted {
            if paired.iter().any(|(_, play_seq, _, _)| *play_seq == inserted_seq) {
                self.mark_dirty(recent_play_key(inserted_at_ms, inserted_seq));
            }
        }
        let mut plays = Vec::with_capacity(paired.len());
        let mut seqs = Vec::with_capacity(paired.len());
        let mut playback_ids = Vec::with_capacity(paired.len());
        let mut playback_from_web = Vec::with_capacity(paired.len());
        for (play, play_seq, play_id, play_from_web) in paired {
            plays.push(play);
            seqs.push(play_seq);
            playback_ids.push(play_id);
            playback_from_web.push(play_from_web);
        }
        self.recent_plays = plays;
        self.recent_play_seqs = seqs;
        self.recent_playback_ids = playback_ids;
        self.recent_playback_from_web = playback_from_web;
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
            .field("listenbrainz_connection_id", &self.listenbrainz_connection_id)
            .field("lastfm_connection_id", &self.lastfm_connection_id)
            .field("recent_plays", &self.recent_plays)
            .field("next_playlist_order", &self.next_playlist_order)
            .field("next_play_seq", &self.next_play_seq)
            .field("recent_play_seqs", &self.recent_play_seqs)
            .field("recent_playback_ids", &self.recent_playback_ids)
            .field("recent_playback_from_web", &self.recent_playback_from_web)
            .field("playlist_entry_baseline", &self.playlist_entry_baseline)
            .field("dirty_records", &self.dirty_records)
            .field("removed_records", &self.removed_records)
            .finish()
    }
}

// One record kind per item of the persisted state. The key of a
// record is its kind byte plus the item id. Queue entries carry a
// zero-padded order key as their id and recent plays carry play time
// plus sequence, so the sorted record order is the state order.
// Playlist order lives in the stored value, assigned once at
// creation, so a removal never rewrites the surviving playlists.
const KIND_META: u8 = 0;
const KIND_STAR: u8 = 1;
const KIND_RATING: u8 = 2;
const KIND_PLAY: u8 = 3;
const KIND_PLAYLIST: u8 = 4;
const KIND_QUEUE_ENTRY: u8 = 5;
const KIND_BOOKMARK: u8 = 6;
const KIND_LISTENBRAINZ: u8 = 7;
const KIND_LASTFM: u8 = 8;
const KIND_RECENT_PLAY: u8 = 9;
const KIND_PLAYLIST_ENTRY: u8 = 10;

type StateKey = (u8, String);

/// The scalar part of the state: identity, version and the queue
/// fields that are not entries. Stored values serialize positionally,
/// so no field ever carries a skip attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct MetaRecord {
    username: String,
    version: u64,
    lastfm_auth_attempt: u64,
    queue_current: Option<String>,
    queue_current_index: Option<usize>,
    queue_position_ms: i64,
    queue_changed_ms: i64,
    queue_changed_by: String,
    /// Legacy per-client queue sequences. Kept for the stored
    /// field order; writes store it empty and reads ignore it.
    queue_client_seqs: Vec<(String, u64)>,
    /// Next playlist order to hand out. Appended last; a removal
    /// leaves a gap in the stored orders instead of shifting them.
    #[serde(default)]
    next_playlist_order: u64,
    /// Next recent-play sequence to hand out. Appended last; each
    /// play record carries the sequence it was assigned.
    #[serde(default)]
    next_play_seq: u64,
    /// The current queue entry id. Appended last with the queue
    /// counters; the legacy current fields above stay written
    /// from the same entry for older readers.
    #[serde(default)]
    queue_current_entry_id: Option<u64>,
    /// Next queue entry id to hand out, appended last. Entry ids
    /// only ever grow, so a removed entry id never comes back.
    #[serde(default)]
    queue_next_entry_id: u64,
    /// Queue content revision, appended last. Grows on every
    /// queue content change; position writes leave it alone.
    #[serde(default)]
    queue_revision: u64,
    /// Scrobble connection generations, appended last. They grow
    /// whenever the matching credential changes, so queued jobs
    /// can drop instead of sending under a replacement credential.
    #[serde(default)]
    listenbrainz_connection_id: u64,
    #[serde(default)]
    lastfm_connection_id: u64,
    /// Queue position write version, appended last. Grows on every
    /// accepted position write; content edits return it unchanged.
    #[serde(default)]
    queue_position_version: u64,
}

/// One queue entry as stored: the stable entry id and the track
/// id. The record key carries the order key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredQueueEntry {
    entry_id: u64,
    track_id: String,
}

/// One playlist header as stored, without its entries. `order`
/// keeps the playlist list order across a reload; the record key
/// alone would sort by playlist id. The entries live in their own
/// records keyed by playlist id and position, so a header read
/// never touches them. `entry_count` counts those records and
/// rides every header write, so listings answer counts from the
/// header alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredPlaylistHeader {
    order: u64,
    id: String,
    name: String,
    comment: Option<String>,
    public: bool,
    created_ms: i64,
    changed_ms: i64,
    source_url: Option<String>,
    /// Edit revision, appended last so older records decode at zero.
    #[serde(default)]
    revision: u64,
    /// Entry record count, appended last with the header split.
    #[serde(default)]
    entry_count: usize,
}

/// The record key of one playlist entry: playlist id, a NUL
/// separator, and the zero-padded position, so the sorted record
/// order is the playlist order inside one playlist.
fn playlist_entry_key(playlist_id: &str, position: usize) -> StateKey {
    (KIND_PLAYLIST_ENTRY, format!("{playlist_id}\u{0}{position:020}"))
}

/// One bookmark as stored, without serialization skips.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredBookmark {
    position_ms: i64,
    comment: String,
    created_ms: i64,
    changed_ms: i64,
}

/// The connected `Last.fm` account as stored. The session key is a
/// secret and stays out of debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredLastFm {
    session_key: String,
    username: String,
}

impl fmt::Debug for StoredLastFm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredLastFm").field("session_key", &"<redacted>").field("username", &self.username).finish()
    }
}

/// One counted play as stored in a recent-play record. The
/// sequence is part of the record key and never changes, so the
/// play keeps its record when older plays leave at the cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredRecentPlay {
    track_id: String,
    played_at_ms: i64,
    #[serde(default)]
    seq: u64,
    /// Web playback id of the submission that counted this play,
    /// empty when it named none. Appended last: stored values are
    /// positional, so older records decode with an empty id.
    #[serde(default)]
    playback_id: String,
    /// Whether the Web adapter recorded this play. Appended
    /// after the id for the same positional reason: older
    /// records decode as not from the Web adapter.
    #[serde(default)]
    from_web: bool,
}

/// One stored record value. The variant must match the kind byte of
/// its key. Secrets never appear in debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum StateRecord {
    Meta(MetaRecord),
    Star(i64),
    Rating(i64),
    Play(PlayStat),
    Playlist(StoredPlaylistHeader),
    PlaylistEntry(String),
    QueueEntry(StoredQueueEntry),
    Bookmark(StoredBookmark),
    ListenBrainz(String),
    LastFm(StoredLastFm),
    RecentPlay(StoredRecentPlay),
}

impl fmt::Debug for StateRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Meta(value) => f.debug_tuple("Meta").field(value).finish(),
            Self::Star(value) => f.debug_tuple("Star").field(value).finish(),
            Self::Rating(value) => f.debug_tuple("Rating").field(value).finish(),
            Self::Play(value) => f.debug_tuple("Play").field(value).finish(),
            Self::Playlist(value) => f.debug_tuple("Playlist").field(value).finish(),
            Self::PlaylistEntry(value) => f.debug_tuple("PlaylistEntry").field(value).finish(),
            Self::QueueEntry(value) => f.debug_tuple("QueueEntry").field(value).finish(),
            Self::Bookmark(value) => f.debug_tuple("Bookmark").field(value).finish(),
            Self::ListenBrainz(_) => f.write_str("ListenBrainz(<redacted>)"),
            Self::LastFm(value) => f.debug_tuple("LastFm").field(value).finish(),
            Self::RecentPlay(value) => f.debug_tuple("RecentPlay").field(value).finish(),
        }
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

/// Chain syncs a failed publication left unacknowledged, one
/// flag per database path at store level. The flag outlives a
/// user entry, so a reload that replaces the entry cannot drop
/// it. Each mark bumps the obligation generation of its path,
/// so a retry clears only the generation it started with and
/// never a newer publication's flag. The flag clears only
/// after the whole chain synced once, or when a delete
/// confirms the database is gone.
#[derive(Default)]
struct PendingDirSyncs {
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
struct AdmittedWriter {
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
    fn mark_pending(&self, database: &Path) -> u64 {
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
    fn is_pending(&self, database: &Path) -> bool { lock(&self.pending).contains_key(database) }

    /// The current obligation generation of one database, or
    /// `None` when no chain sync is pending for it.
    fn pending_generation(&self, database: &Path) -> Option<u64> { lock(&self.pending).get(database).copied() }

    /// Clears the pending flag of one database, but only when
    /// it still carries `generation`; a newer mark keeps its flag.
    fn clear_pending_if_generation(&self, database: &Path, generation: Option<u64>) {
        let mut pending = lock(&self.pending);
        if pending.get(database).copied() == generation {
            pending.remove(database);
        }
    }

    /// Clears the pending flag of one database unconditionally.
    /// Only a delete that confirmed the database gone calls it.
    fn forget(&self, database: &Path) { lock(&self.pending).remove(database); }

    /// Admits one writer for `key` until the returned token drops.
    fn admit_writer(self: &Arc<Self>, key: &str) -> Arc<AdmittedWriter> {
        *lock(&self.writers).entry(key.to_string()).or_insert(0) += 1;
        Arc::new(AdmittedWriter { pending: Arc::clone(self), key: key.to_string() })
    }

    /// Admitted writers of the given keys.
    fn writer_count_for(&self, keys: &[String]) -> u64 {
        let writers = lock(&self.writers);
        keys.iter().map(|key| writers.get(key).copied().unwrap_or(0)).sum()
    }

    /// Waits until no admitted writer of `keys` runs. The caller
    /// bounds the wait with the shutdown deadline.
    async fn wait_for_no_writers_for(&self, keys: &[String]) {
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
    fn sync_chain(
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

struct UserEntry {
    data: Mutex<UserStateData>,
    loaded: AtomicBool,
    /// Set while this load cycle has a database file on disk:
    /// the load found one, or a persist wrote one. Cleared when
    /// the state unloads. A later flush that finds the file gone
    /// writes the complete state instead of one incremental
    /// batch into a fresh empty database, and a state without a
    /// file never gets one created by an empty flush.
    has_disk_file: AtomicBool,
    /// The (rollover generation, version) pair last written to disk.
    /// A version counts as persisted only in its own generation.
    persisted: Mutex<(u64, u64)>,
    /// Set when a commit error leaves it unknown whether the batch
    /// landed on disk. The next flush re-reads the database and
    /// diffs against what is really stored instead of trusting the
    /// record keys this entry tracked.
    baseline_unknown: AtomicBool,
    /// Bumped when the version wraps past `u64::MAX`. A flush snapshot
    /// from before the wrap must never mark the new version persisted.
    rollover_generation: AtomicU64,
    flush_generation: AtomicU64,
    /// Set when the key left the configured accounts. A delayed
    /// flush of such an entry must never recreate its file.
    retired: AtomicBool,
    /// Last read or update access, on the Tokio clock so tests
    /// can pause it. The idle sweep unloads the resident state
    /// once this passes the idle bound.
    last_access: Mutex<tokio::time::Instant>,
    /// The write gate of the entry key. The store keeps one gate per
    /// key across retire and reactivation, so a reactivated entry
    /// waits for a retired writer of the same key.
    write_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes capture with its write, so two flushes of one
    /// version cannot take the pending keys apart.
    capture_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    test_flush_hold: Mutex<Option<Arc<TestLoadHold>>>,
    #[cfg(test)]
    test_fail_after_write: AtomicBool,
    #[cfg(test)]
    test_fail_dir_sync: AtomicBool,
}

impl UserEntry {
    fn new(write_lock: Arc<tokio::sync::Mutex<()>>) -> Self {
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
    fn touch_access(&self) { *lock(&self.last_access) = tokio::time::Instant::now(); }

    fn last_access_at(&self) -> tokio::time::Instant { *lock(&self.last_access) }

    fn persisted_marker(&self) -> (u64, u64) { *lock(&self.persisted) }

    /// Advances the persisted marker. The marker only moves
    /// forward within its generation, so a flush that resumes
    /// after a cancelled dispatch cannot move the version a newer
    /// flush already persisted backwards.
    fn mark_persisted(&self, generation: u64, version: u64) {
        let mut persisted = lock(&self.persisted);
        if generation > persisted.0 || (generation == persisted.0 && version > persisted.1) {
            *persisted = (generation, version);
        }
    }

    fn baseline_is_unknown(&self) -> bool { self.baseline_unknown.load(Ordering::SeqCst) }

    fn mark_baseline_unknown(&self) { self.baseline_unknown.store(true, Ordering::SeqCst); }

    fn clear_baseline_unknown(&self) { self.baseline_unknown.store(false, Ordering::SeqCst); }

    /// Puts record keys a failed or skipped write took back into
    /// the pending sets. A key a newer commit already tracked in
    /// the other set keeps the newer tracking.
    fn restore_dirty(&self, dirty: &BTreeSet<StateKey>, removed: &BTreeSet<StateKey>) {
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
    fn capture(&self, username: &str) -> FlushSnapshot {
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

/// One captured batch to write to disk. The rollover generation is
/// part of the capture, so a snapshot taken before a version rollover
/// cannot claim the restarted version as persisted afterwards. The
/// taken key sets go back into the live state when the write does
/// not land.
struct FlushSnapshot {
    generation: u64,
    version: u64,
    upserts: Vec<(StateKey, StateRecord)>,
    deletes: Vec<StateKey>,
    dirty_keys: BTreeSet<StateKey>,
    removed_keys: BTreeSet<StateKey>,
}

/// One parsed disk listing kept for reuse inside its TTL.
type DiskListingCache = Mutex<Option<(tokio::time::Instant, Arc<Vec<DiskUserListing>>)>>;

/// One injected disk listing in tests.
#[cfg(test)]
type TestDiskListing = Mutex<Option<Vec<DiskUserListing>>>;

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

    fn from_header(header: &StoredPlaylistHeader) -> Self {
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

/// Most user files the disk listing cache holds. One entry per
/// file in least-recently-used order; the 257th file drops the
/// oldest, so listing memory stays bounded by file count.
pub const MAX_DISK_LISTING_FILES: usize = 256;

struct CachedDiskSnapshot {
    modified: SystemTime,
    len: u64,
    headers: Arc<Vec<PlaylistHeaderInfo>>,
}

/// The header cache of the disk listing: one entry per user file,
/// oldest first. A hit moves its file to the back; an insert past
/// the bound drops the front.
#[derive(Default)]
struct DiskHeaderCache {
    by_path: HashMap<PathBuf, CachedDiskSnapshot>,
    order: VecDeque<PathBuf>,
    /// Bumped by every remove, eviction and shrink, so a scan
    /// that read its files before one of those never inserts
    /// the stale headers it captured.
    generation: u64,
}

impl DiskHeaderCache {
    fn get(&mut self, path: &Path, modified: SystemTime, len: u64) -> Option<Arc<Vec<PlaylistHeaderInfo>>> {
        let cached = self.by_path.get(path)?;
        if cached.modified != modified || cached.len != len {
            return None;
        }
        let headers = Arc::clone(&cached.headers);
        if let Some(position) = self.order.iter().position(|seen| seen == path) {
            if let Some(seen) = self.order.remove(position) {
                self.order.push_back(seen);
            }
        }
        Some(headers)
    }

    fn generation(&self) -> u64 { self.generation }

    /// Inserts one snapshot only while the cache generation still
    /// equals the one captured before the scan read its files.
    /// A flush, unload or eviction since the capture bumped the
    /// generation, and the captured headers stay out.
    fn insert_fenced(&mut self, generation: u64, path: PathBuf, snapshot: CachedDiskSnapshot) -> bool {
        if self.generation != generation {
            return false;
        }
        if self.by_path.insert(path.clone(), snapshot).is_none() {
            self.order.push_back(path);
        } else if let Some(position) = self.order.iter().position(|seen| *seen == path) {
            let path = self.order.remove(position).unwrap_or(path);
            self.order.push_back(path);
        }
        while self.by_path.len() > MAX_DISK_LISTING_FILES {
            let Some(oldest) = self.order.pop_front() else { break };
            self.by_path.remove(&oldest);
            self.generation = self.generation.wrapping_add(1);
        }
        true
    }

    fn remove(&mut self, path: &Path) {
        self.by_path.remove(path);
        self.order.retain(|seen| seen != path);
        self.generation = self.generation.wrapping_add(1);
    }

    fn retain_seen(&mut self, seen: &std::collections::HashSet<PathBuf>) {
        let before = self.by_path.len();
        self.by_path.retain(|path, _| seen.contains(path));
        self.order.retain(|path| seen.contains(path));
        if self.by_path.len() != before {
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

/// One unloaded state database found by a disk listing pass,
/// before its cached parse is checked.
struct DiskCandidate {
    path: PathBuf,
    username: String,
    modified: SystemTime,
    len: u64,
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

    /// Keeps one receiver alive, so a release after the parked
    /// call dropped its own receiver still stores its value.
    pub fn subscribe_released(&self) -> tokio::sync::watch::Receiver<bool> { self.released.subscribe() }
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
    /// Directory syncs a failed publication left unacknowledged,
    /// keyed by target path. Store level, so replacing a user
    /// entry on reload keeps the obligation.
    pending_dir_syncs: Arc<PendingDirSyncs>,
    /// The configured accounts, synced from the published api-proxy
    /// config at startup and after every accounts reload or change.
    accounts: Mutex<MusicAccounts>,
    now_playing: Mutex<Vec<NowPlayingEntry>>,
    /// Next now playing report sequence. Zero stays unused.
    now_playing_reports: AtomicU64,
    /// Arrival times of admitted Web UI play reports per key.
    web_reports: Mutex<HashMap<String, VecDeque<std::time::Instant>>>,
    /// Live Web UI playback attempts per key, oldest first.
    web_playbacks: Mutex<HashMap<String, Vec<WebPlaybackAttempt>>>,
    /// Next Web playback claim token. Zero stays unused, so an
    /// unclaimed attempt never matches a release or confirm.
    web_claims: AtomicU64,
    scrobble_hook: Mutex<Option<Arc<dyn ScrobbleHook>>>,
    lastfm_pending: Mutex<HashMap<String, PendingLastFmAuth>>,
    shutdown: Option<CancellationToken>,
    /// Playlist headers of unloaded user files, keyed by path and
    /// validated by mtime plus length. Bounded by file count; see
    /// `DiskHeaderCache`.
    disk_cache: Arc<Mutex<DiskHeaderCache>>,
    disk_listing_cache: Arc<DiskListingCache>,
    disk_listing_generation: Arc<AtomicU64>,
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
    test_disk_listing: TestDiskListing,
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
    fn spawn_idle_sweep(self: &Arc<Self>) {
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

    fn open(storage_dir: PathBuf, shutdown: Option<CancellationToken>) -> Self {
        Self {
            storage_dir,
            users: Mutex::new(HashMap::new()),
            retired_entries: Mutex::new(HashMap::new()),
            write_locks: Mutex::new(HashMap::new()),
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
            lock(&self.web_reports).remove(key);
            lock(&self.web_playbacks).remove(key);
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

    /// Lists one users directory for the delete below. A missing
    /// directory confirms absence; any other listing error
    /// confirms nothing, so the caller keeps the database sync
    /// target pending. Returns the entries, whether the
    /// directory is absent, and whether listing it failed.
    async fn list_state_dir(dir: &Path) -> (Vec<PathBuf>, bool, bool) {
        let mut entries = match tokio::fs::read_dir(dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), true, false),
            Err(err) => {
                log::warn!("could not list user state dir {}: {err}", dir.display());
                return (Vec::new(), false, true);
            }
        };
        let mut paths = Vec::new();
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
        (paths, false, false)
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
        let main_name = format!("{stem}.db");
        let legacy_name = format!("{stem}.json");
        let index_name = tuliprox_repository::get_file_path_for_db_index(Path::new(&main_name))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lock_name = tuliprox_repository::sidecar_lock_path(Path::new(&main_name))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = self.storage_dir.join("subsonic").join("users");
        let (paths, dir_absent, dir_unlisted) = Self::list_state_dir(&dir).await;
        let mut deleted_any = false;
        let main_path = dir.join(&main_name);
        let mut main_gone = false;
        for path in paths {
            let is_main = path == main_path;
            let Some(name) = path.file_name().map(|name| name.to_string_lossy().into_owned()) else { continue };
            // The main file, its write-ahead log, index and lock
            // sidecars, quarantine files and a leftover legacy JSON
            // file belong to this key; nothing else in the directory
            // is touched.
            if name != main_name
                && !name.starts_with(&format!("{main_name}."))
                && name != legacy_name
                && !name.starts_with(&format!("{legacy_name}."))
                && name != lock_name
                && name != index_name
            {
                continue;
            }
            match tokio::fs::metadata(&path).await {
                Ok(metadata) if metadata.is_file() => match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        deleted_any = true;
                        main_gone |= is_main;
                        lock(&self.disk_cache).remove(&path);
                    }
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        log::warn!("could not delete music state {}: {err}", path.display());
                    }
                    Err(_) => {
                        main_gone |= is_main;
                    }
                },
                Ok(metadata) if metadata.is_dir() => match tokio::fs::remove_dir(&path).await {
                    Ok(()) => {
                        deleted_any = true;
                        main_gone |= is_main;
                        lock(&self.disk_cache).remove(&path);
                    }
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                        log::warn!("could not delete music state dir {}: {err}", path.display());
                    }
                    Err(_) => {
                        main_gone |= is_main;
                    }
                },
                Ok(_) => log::warn!("music state {} is not a file or directory; leaving it", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    main_gone |= is_main;
                }
                Err(err) => log::warn!("could not stat music state {}: {err}", path.display()),
            }
        }
        // A database confirmed gone takes its pending chain flag
        // with it. Any other stat error leaves the flag pending:
        // the file may still be there, and a later flush of a
        // recreated account must retry the sync instead of
        // trusting the restored marker.
        let confirmed_gone = main_gone
            || dir_absent
            || (!dir_unlisted
                && matches!(
                    tokio::fs::metadata(&main_path).await,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound
                ));
        if confirmed_gone {
            self.pending_dir_syncs.forget(&main_path);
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

    /// The scrobble connections of one key for its captured
    /// incarnation, read synchronously from the loaded cache. The
    /// scrobble hook runs outside async code, so an unloaded,
    /// retired or recreated state answers `None` and the caller
    /// drops the event instead of queueing it.
    pub fn scrobble_connections(&self, key: &str, epoch: u64) -> Option<ScrobbleConnections> {
        let entry = lock(&self.users).get(key).cloned()?;
        if entry.retired.load(Ordering::SeqCst) || !entry.loaded.load(Ordering::SeqCst) {
            return None;
        }
        if !self.is_configured(key) || self.epoch(key) != epoch {
            return None;
        }
        let data = lock(&entry.data);
        Some(ScrobbleConnections {
            listenbrainz_connected: data.listenbrainz_token.is_some(),
            listenbrainz_connection_id: data.listenbrainz_connection_id,
            lastfm_connected: data.lastfm.is_some(),
            lastfm_connection_id: data.lastfm_connection_id,
        })
    }

    /// Loads the state of one key for its captured incarnation and
    /// answers its scrobble connections. Work captured before a
    /// restart or recreation answers `None` for an older epoch.
    pub async fn scrobble_connections_loaded(&self, key: &str, epoch: u64) -> Option<ScrobbleConnections> {
        match self
            .read_if_epoch(key, epoch, |data| ScrobbleConnections {
                listenbrainz_connected: data.listenbrainz_token.is_some(),
                listenbrainz_connection_id: data.listenbrainz_connection_id,
                lastfm_connected: data.lastfm.is_some(),
                lastfm_connection_id: data.lastfm_connection_id,
            })
            .await
        {
            Ok(connections) => connections,
            Err(err) => {
                log::warn!("music scrobble connections of {key} could not be loaded: {err}");
                None
            }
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
        Self::clear_disk_listing(&self.disk_listing_cache, &self.disk_listing_generation);
    }

    /// Clears one cached disk listing and fences every scan that
    /// started before the clear. The debounced flush runs without
    /// the store, so it shares this helper over the cloned cache
    /// handles.
    fn clear_disk_listing(cache: &DiskListingCache, generation: &AtomicU64) {
        let mut cached = lock(cache);
        *cached = None;
        generation.fetch_add(1, Ordering::SeqCst);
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
        self.storage_dir.join("subsonic").join("users").join(format!("{}.db", state_stem(key)))
    }

    /// Loads the state file of one user once. A missing file loads as
    /// empty. A file that does not decode moves aside first, so the
    /// next flush cannot overwrite it with an empty state. Any other
    /// read error keeps the entry not loaded and fails the caller
    /// instead, so nothing overwrites the file either.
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
    async fn flush_user_entry(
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

    fn schedule_flush(&self, entry: &Arc<UserEntry>, key: &str) {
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

    /// Prunes the expired now playing entries, replaces the entry of
    /// the same key, origin and client, then appends the new one.
    /// This keeps the list bounded when clients use unique names
    /// forever.
    pub fn set_now_playing(&self, entry: NowPlayingEntry) -> u64 {
        let now = now_ms();
        let mut entries = lock(&self.now_playing);
        // The epoch and configured check runs under the same lock the
        // account sync clears entries with, so an update authenticated
        // before a removal cannot land on the recreated account.
        if entry.epoch != self.epoch(&entry.key) || !self.is_configured(&entry.key) {
            return 0;
        }
        entries.retain(|existing| existing.expires_at_ms > now);
        entries.retain(|existing| {
            !(existing.key == entry.key && existing.from_web == entry.from_web && existing.client == entry.client)
        });
        let report_seq = self.next_now_playing_report();
        let key = entry.key.clone();
        entries.push(NowPlayingEntry { report_seq, ..entry });
        while entries.iter().filter(|existing| existing.key == key).count() > MAX_NOW_PLAYING_PER_USER {
            let Some(index) = entries.iter().position(|existing| existing.key == key) else { break };
            entries.remove(index);
        }
        while entries.len() > MAX_NOW_PLAYING_TOTAL {
            entries.remove(0);
        }
        report_seq
    }

    /// The next now playing report sequence, past zero.
    fn next_now_playing_report(&self) -> u64 {
        loop {
            let report = self.now_playing_reports.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if report != 0 {
                return report;
            }
        }
    }

    /// Whether the row with this report sequence is still the
    /// current row of its user, origin and client. A report that
    /// waited on a load checks this before it enqueues its
    /// forward, so a newer report of the same client and origin
    /// wins even when it enqueued first, while the other origin
    /// keeps its own row. The check runs under the same lock
    /// that accepts newer reports. Once queued, the provider
    /// worker does not check the row again before sending.
    pub fn now_playing_is_current(&self, key: &str, from_web: bool, client: &str, report_seq: u64) -> bool {
        if report_seq == 0 {
            return false;
        }
        let now = now_ms();
        lock(&self.now_playing).iter().any(|entry| {
            entry.key == key
                && entry.from_web == from_web
                && entry.client == client
                && entry.report_seq == report_seq
                && entry.expires_at_ms > now
        })
    }

    /// A clone of the current now playing entries, oldest first.
    pub fn now_playing_entries(&self) -> Vec<NowPlayingEntry> { lock(&self.now_playing).clone() }

    /// Registers or refreshes one Web UI playback attempt and
    /// answers the attempt id the submission must name. A client
    /// id within bounds stays; an unset or overlong id gets a
    /// minted one. Refreshing a live attempt of the same track
    /// keeps its start and extends its expiry (one duration plus
    /// the slack minute), so a resume after a long pause evidences
    /// again. A live id bound to another track is rejected: the
    /// caller answers without an attempt and mints a new id.
    /// Expired attempts prune, and at most
    /// `MAX_WEB_PLAYBACKS_PER_USER` stay live, oldest first out.
    /// Answers an empty id on a binding conflict.
    pub fn register_web_playback(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        duration_secs: Option<u32>,
        now_ms: i64,
    ) -> String {
        self.register_or_refresh_web_playback(key, track_id, playback_id, duration_secs, now_ms).unwrap_or_default()
    }

    /// Renews the evidence of one named Web UI playback attempt
    /// without touching the now playing list. Answers false on a
    /// binding conflict with a live attempt of another track. A
    /// retained retry whose evidence expired registers fresh, so
    /// its resubmission can count unless the recorded history
    /// already holds the id.
    pub fn refresh_web_playback(
        &self,
        key: &str,
        track_id: &str,
        playback_id: &str,
        duration_secs: Option<u32>,
        now_ms: i64,
    ) -> bool {
        self.register_or_refresh_web_playback(key, track_id, Some(playback_id), duration_secs, now_ms).is_some()
    }

    /// Whether the recorded history of one key already holds this
    /// playback id for this track through the Web adapter, so a
    /// submission naming it answers recorded without counting
    /// again. Plays a REST caller recorded under the same id
    /// never answer here. The history is the bounded recent
    /// plays, newest first; Io failures of the cold load surface
    /// to the caller. The read carries the same epoch fence as
    /// every other account-state read: a request that captured
    /// an older incarnation never answers recorded for the
    /// recreated account under the same key.
    pub async fn has_recorded_web_playback(
        &self,
        key: &str,
        epoch: u64,
        track_id: &str,
        playback_id: &str,
    ) -> Result<bool, UserStateError> {
        let Some(id) = web_playback_id(Some(playback_id)) else { return Ok(false) };
        match self.read_if_epoch(key, epoch, |data| data.recorded_playback_in(track_id, &id)).await {
            Ok(Some(recorded)) => Ok(recorded),
            Err(UserStateError::Io(message)) => Err(UserStateError::Io(message)),
            _ => Ok(false),
        }
    }

    fn register_or_refresh_web_playback(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        duration_secs: Option<u32>,
        now_ms: i64,
    ) -> Option<String> {
        let wanted = web_playback_id(playback_id);
        let after_ms = i64::from(duration_secs.unwrap_or(0)).saturating_add(60).saturating_mul(1000);
        let expires_at_ms = now_ms.saturating_add(after_ms);
        let mut attempts = lock(&self.web_playbacks);
        let owned = attempts.entry(key.to_string()).or_default();
        owned.retain(|attempt| attempt.expires_at_ms > now_ms);
        // A live id stays bound to the track that registered it:
        // naming it for another track replaces nothing.
        if let Some(id) = &wanted {
            if owned.iter().any(|attempt| &attempt.playback_id == id && attempt.track_id != track_id) {
                return None;
            }
        }
        // A minted id is a fresh random id, unique across
        // restarts: a per-process sequence would repeat its
        // first value after a restart and could satisfy the
        // receipt of a play recorded before it. It must still
        // not collide with a live client id, so pick under the
        // lock and skip every live attempt.
        let playback_id = match wanted {
            Some(id) => id,
            None => loop {
                let candidate = format!("web-{}", uuid::Uuid::new_v4());
                if !owned.iter().any(|attempt| attempt.playback_id == candidate) {
                    break candidate;
                }
            },
        };
        // A refresh of the same track keeps its start and its
        // recorded or claiming state, so a resume neither loses
        // the evidence window nor frees a consumed attempt. The
        // expired prune above already dropped a consumed attempt
        // whose window closed, so its refresh starts fresh.
        let (started_ms, recorded, recording, claim_token) =
            match owned.iter().find(|attempt| attempt.playback_id == playback_id && attempt.track_id == track_id) {
                Some(existing) => (existing.started_ms, existing.recorded, existing.recording, existing.claim_token),
                None => (now_ms, false, false, 0),
            };
        owned.retain(|attempt| attempt.playback_id != playback_id);
        owned.push(WebPlaybackAttempt {
            playback_id: playback_id.clone(),
            track_id: track_id.to_string(),
            started_ms,
            expires_at_ms,
            recorded,
            recording,
            claim_token,
        });
        while owned.len() > MAX_WEB_PLAYBACKS_PER_USER {
            owned.remove(0);
        }
        Some(playback_id)
    }

    /// Spends one report from the per-minute budget of a key.
    /// Answers false without spending when the budget is spent.
    /// The monotonic clock is sampled under the budget lock, so
    /// arrival order and clock order agree; the wall clock stays
    /// for play history and evidence expiry. Playback refresh
    /// reports take this budget-only admission; they take no
    /// claim, so no token can be discarded on their path.
    pub(crate) fn spend_web_report_budget(&self, key: &str) -> bool {
        let mut reports = lock(&self.web_reports);
        let now = std::time::Instant::now();
        let window = std::time::Duration::from_millis(u64::try_from(WEB_REPORT_WINDOW_MS).unwrap_or(0));
        let times = reports.entry(key.to_string()).or_default();
        while times.front().is_some_and(|at| now.duration_since(*at) >= window) {
            times.pop_front();
        }
        if times.len() >= MAX_WEB_REPORTS_PER_MINUTE {
            return false;
        }
        times.push_back(now);
        true
    }

    /// The next Web playback claim token. Zero stays unused.
    fn next_web_claim(&self) -> u64 {
        loop {
            let token = self.web_claims.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if token != 0 {
                return token;
            }
        }
    }

    /// Releases the claim `admit_web_play_report_with_claim` took on one
    /// named attempt without recording it, so a retry can count.
    /// Only the exact claim token settles: a stale guard whose
    /// key, track and playback id a successor reclaimed releases
    /// nothing.
    pub fn release_web_playback_recording(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        claim_token: u64,
    ) {
        if claim_token == 0 {
            return;
        }
        let Some(id) = playback_id.map(str::trim).filter(|id| !id.is_empty()) else { return };
        let mut attempts = lock(&self.web_playbacks);
        if let Some(attempt) = attempts.get_mut(key).and_then(|owned| {
            owned.iter_mut().find(|attempt| {
                attempt.playback_id == id && attempt.track_id == track_id && attempt.claim_token == claim_token
            })
        }) {
            attempt.recording = false;
            attempt.claim_token = 0;
        }
    }

    /// Marks one claimed named attempt recorded after its play
    /// landed. Only the exact claim token settles it. The
    /// attempt stays in the bounded map until it expires (or
    /// the cap evicts it), so every later submission naming it
    /// answers already recorded.
    pub fn confirm_web_playback_recorded(
        &self,
        key: &str,
        track_id: &str,
        playback_id: Option<&str>,
        claim_token: u64,
    ) {
        if claim_token == 0 {
            return;
        }
        let Some(id) = playback_id.map(str::trim).filter(|id| !id.is_empty()) else { return };
        let mut attempts = lock(&self.web_playbacks);
        if let Some(attempt) = attempts.get_mut(key).and_then(|owned| {
            owned.iter_mut().find(|attempt| {
                attempt.playback_id == id && attempt.track_id == track_id && attempt.claim_token == claim_token
            })
        }) {
            attempt.recording = false;
            attempt.claim_token = 0;
            attempt.recorded = true;
        }
    }

    /// Admission bound for play reports that arrive through the Web
    /// UI: a submission counts only with live evidence of the same
    /// user and track, and every admitted report spends from the
    /// per-minute budget. A named attempt binds the evidence to
    /// that play start and is consumed by its first counted play:
    /// admission claims it under the lock, a concurrent duplicate
    /// drops, and the caller confirms it once the play is stored
    /// (or releases the claim on failure). A retry after that
    /// answers already recorded, spends no budget, and counts and
    /// forwards nothing. A report without a named attempt falls
    /// back to a live now playing entry; it has no id to consume,
    /// so it counts on its evidence alone. A dropped report
    /// spends nothing.
    /// Admission with its claim token. The token is the exact
    /// claim this call took (zero for unnamed reports and every
    /// non-admitted answer), returned under the same lock step
    /// that took the claim so no later lookup can capture a
    /// successor claim. The caller moves it straight into its
    /// guard; a budget denial releases the exact token here.
    pub fn admit_web_play_report_with_claim(
        &self,
        key: &str,
        track_id: &str,
        submission: bool,
        playback_id: Option<&str>,
        now_ms: i64,
    ) -> (WebPlayAdmission, u64) {
        if submission {
            let named = playback_id.map(str::trim).filter(|id| !id.is_empty());
            if let Some(id) = named {
                enum Claim {
                    Recorded,
                    Recording,
                    Claimed(u64),
                    Missing,
                }
                let claim = {
                    let mut attempts = lock(&self.web_playbacks);
                    match attempts.get_mut(key).and_then(|owned| {
                        owned.iter_mut().find(|attempt| {
                            attempt.playback_id == id
                                && attempt.track_id == track_id
                                && attempt.started_ms <= now_ms
                                && now_ms < attempt.expires_at_ms
                        })
                    }) {
                        Some(attempt) if attempt.recorded => Claim::Recorded,
                        Some(attempt) if attempt.recording => Claim::Recording,
                        Some(attempt) => {
                            let claim_token = self.next_web_claim();
                            attempt.recording = true;
                            attempt.claim_token = claim_token;
                            Claim::Claimed(claim_token)
                        }
                        None => Claim::Missing,
                    }
                };
                match claim {
                    Claim::Recorded => return (WebPlayAdmission::AlreadyRecorded, 0),
                    Claim::Recording | Claim::Missing => return (WebPlayAdmission::Dropped, 0),
                    Claim::Claimed(claim_token) => {
                        if self.spend_web_report_budget(key) {
                            return (WebPlayAdmission::Admitted, claim_token);
                        }
                        self.release_web_playback_recording(key, track_id, Some(id), claim_token);
                        return (WebPlayAdmission::Dropped, 0);
                    }
                }
            }
            // A named attempt always returns above; what remains
            // is the unnamed report and its now playing evidence.
            let evidenced = {
                let entries = lock(&self.now_playing);
                entries.iter().any(|entry| {
                    entry.key == key
                        && entry.track_id == track_id
                        && entry.started_ms <= now_ms
                        && now_ms < entry.expires_at_ms
                })
            };
            if !evidenced {
                return (WebPlayAdmission::Dropped, 0);
            }
        }
        if self.spend_web_report_budget(key) {
            (WebPlayAdmission::Admitted, 0)
        } else {
            (WebPlayAdmission::Dropped, 0)
        }
    }

    /// How many user state files this store read from disk.
    pub fn disk_read_count(&self) -> u64 { self.disk_reads.load(Ordering::SeqCst) }

    /// The playlist headers found on disk, by the current username
    /// of the configured account behind each file key. Accounts
    /// that never touched this process still show up here, so
    /// public playlists survive a restart. Files whose key belongs
    /// to no configured account (or to a blocked colliding key)
    /// stay out, and while the account list has not loaded nothing
    /// shows up at all. Users already loaded in memory skip the
    /// disk pass, and other files reuse their cached headers while
    /// mtime and length stay unchanged. No entry record is read:
    /// a caller that needs one playlist's entries reads them from
    /// that user's file on demand.
    pub async fn disk_snapshots(&self) -> Vec<DiskUserListing> {
        // Captured before the scan reads any file: a flush,
        // unload or eviction after this point fences the inserts
        // of the headers this scan captured.
        let cache_generation = lock(&self.disk_cache).generation();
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
        // One candidate per unloaded database file on disk. The
        // directory pass itself stays async; only the database
        // reads below block, and they share one blocking task.
        let mut candidates: Vec<DiskCandidate> = Vec::new();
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
            if path.extension().is_none_or(|ext| ext != "db") || loaded_paths.contains(&path) {
                continue;
            }
            let Some(stem) = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()) else { continue };
            let Some(username) = usernames_by_stem.get(&stem) else { continue };
            let Ok(metadata) = entry.metadata().await else { continue };
            candidates.push(DiskCandidate {
                path,
                username: username.clone(),
                modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                len: metadata.len(),
            });
        }
        let mut result = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        let mut to_load: Vec<DiskCandidate> = Vec::new();
        for candidate in candidates {
            let cached_hit = lock(&self.disk_cache).get(&candidate.path, candidate.modified, candidate.len);
            if let Some(headers) = cached_hit {
                seen_paths.insert(candidate.path.clone());
                result.push(DiskUserListing { username: candidate.username, playlists: (*headers).clone() });
                continue;
            }
            to_load.push(candidate);
        }
        self.load_disk_candidates(&dir, to_load, &mut result, &mut seen_paths, cache_generation).await;
        lock(&self.disk_cache).retain_seen(&seen_paths);
        result.sort_by(|a, b| a.username.cmp(&b.username));
        result
    }

    /// Reads the playlist headers of the candidate databases that
    /// missed the listing cache and folds them into the result and
    /// the cache. Opening each database, replaying its log and
    /// reading its header records blocks on disk, so the whole
    /// pass runs as one task on the blocking pool, not per file.
    async fn load_disk_candidates(
        &self,
        dir: &Path,
        to_load: Vec<DiskCandidate>,
        result: &mut Vec<DiskUserListing>,
        seen_paths: &mut std::collections::HashSet<PathBuf>,
        cache_generation: u64,
    ) {
        if to_load.is_empty() {
            return;
        }
        self.disk_reads.fetch_add(u64::try_from(to_load.len()).unwrap_or(u64::MAX), Ordering::SeqCst);
        let paths: Vec<PathBuf> = to_load.iter().map(|candidate| candidate.path.clone()).collect();
        let loaded = tokio::task::spawn_blocking(move || {
            paths.iter().map(|path| (path.clone(), load_playlist_headers(path))).collect::<Vec<_>>()
        })
        .await;
        match loaded {
            Ok(results) if results.len() == to_load.len() => {
                for (candidate, (_, read)) in to_load.into_iter().zip(results) {
                    match read {
                        Ok(Some(headers)) => {
                            seen_paths.insert(candidate.path.clone());
                            let infos: Vec<PlaylistHeaderInfo> =
                                headers.iter().map(PlaylistHeaderInfo::from_header).collect();
                            lock(&self.disk_cache).insert_fenced(
                                cache_generation,
                                candidate.path.clone(),
                                CachedDiskSnapshot {
                                    modified: candidate.modified,
                                    len: candidate.len,
                                    headers: Arc::new(infos.clone()),
                                },
                            );
                            result.push(DiskUserListing { username: candidate.username, playlists: infos });
                        }
                        Ok(None) => {}
                        Err(err) => {
                            log::warn!(
                                "Subsonic user state {} is unreadable: {err}. Skipping.",
                                candidate.path.display()
                            );
                        }
                    }
                }
            }
            Ok(_) => log::warn!("Subsonic user state listing in {} returned no reads. Skipping.", dir.display()),
            Err(err) => log::warn!("Subsonic user state listing in {} failed: {err}. Skipping.", dir.display()),
        }
    }

    /// The disk listing, reused while it is younger than the listing
    /// TTL. A lookup for an unknown playlist id must not rescan the
    /// state directory on every request. An accounts sync during a
    /// scan fences the scan result: it neither lands in the cache nor
    /// goes back to this caller; the call scans again.
    pub async fn disk_snapshots_cached(&self) -> Vec<DiskUserListing> {
        self.disk_listing_shared().await.as_ref().clone()
    }

    /// The cached disk listing as a shared handle, so a caller can
    /// project headers out of it without cloning every listing.
    async fn disk_listing_shared(&self) -> Arc<Vec<DiskUserListing>> {
        loop {
            #[cfg(test)]
            if let Some(listing) = lock(&self.test_disk_listing).clone() {
                return Arc::new(listing);
            }
            {
                let cache = lock(&self.disk_listing_cache);
                if let Some((cached_at, listing)) = cache.as_ref() {
                    if cached_at.elapsed() < DISK_LISTING_TTL {
                        return Arc::clone(listing);
                    }
                }
            }
            let generation = self.disk_listing_generation.load(Ordering::SeqCst);
            let listing = Arc::new(self.disk_snapshots().await);
            // The generation check and the store share the cache
            // lock with the clear in `invalidate_disk_listing`, so
            // a scan from before an accounts sync can never slip
            // its stale listing into the cache.
            let mut cache = lock(&self.disk_listing_cache);
            if self.disk_listing_generation.load(Ordering::SeqCst) == generation {
                *cache = Some((tokio::time::Instant::now(), Arc::clone(&listing)));
                return listing;
            }
        }
    }

    /// One playlist of the disk listing by id, with its entries
    /// range-read from the owner's file. The listing decides which
    /// owner holds the id; only that playlist's entry records are
    /// read.
    pub async fn disk_playlist(&self, playlist_id: &str) -> Option<(String, PlaylistData)> {
        let listing = self.disk_listing_shared().await;
        let owner = listing
            .iter()
            .find(|listing| listing.playlists.iter().any(|header| header.id == playlist_id))
            .map(|listing| listing.username.clone())?;
        let key = self.key_for_username(&owner)?;
        // A loaded owner serves its in-memory state only: its
        // disk copy can lag the latest commit. The check repeats
        // after the read, so an owner that loaded meanwhile
        // never serves the copy read here.
        if self.is_loaded(&key) {
            return None;
        }
        let path = self.user_path(&key);
        let playlist_id = playlist_id.to_string();
        let loaded = tokio::task::spawn_blocking(move || load_playlist_full(&path, &playlist_id)).await;
        match loaded {
            Ok(Ok(Some(playlist))) if !self.is_loaded(&key) => Some((owner, playlist)),
            Ok(Ok(Some(_) | None)) => None,
            Ok(Err(err)) => {
                log::warn!("Subsonic user state playlist read failed: {err}. Skipping.");
                None
            }
            Err(err) => {
                log::warn!("Subsonic user state playlist read failed: {err}. Skipping.");
                None
            }
        }
    }

    /// One public playlist of another owner. The disk read declines
    /// when the owner loads meanwhile; the loaded state answers then.
    pub async fn public_playlist_of(&self, owner: &str, playlist_id: &str) -> Option<PlaylistData> {
        if let Some((found_owner, playlist)) = self.disk_playlist(playlist_id).await {
            return (found_owner == owner && playlist.public).then_some(playlist);
        }
        let key = self.key_for_username(owner)?;
        if !self.is_loaded(&key) {
            return None;
        }
        self.playlist_by_id(&key, playlist_id).await.ok().flatten().filter(|playlist| playlist.public)
    }

    /// The one playlist of one key with the given id, cloned under
    /// its lock. `None` when the key holds no such playlist.
    pub async fn playlist_by_id(&self, key: &str, playlist_id: &str) -> Result<Option<PlaylistData>, UserStateError> {
        self.read(key, |data| data.playlists.iter().find(|playlist| playlist.id == playlist_id).cloned()).await
    }

    /// Test helper: installs a listing that every cached read
    /// returns until the test ends, so a handler reads a snapshot
    /// taken before an owner loaded. The listing never expires on
    /// the TTL clock, so no rescan can mask the use-time filter.
    #[cfg(test)]
    pub(crate) fn inject_disk_listing_for_test(&self, listing: Vec<DiskUserListing>) {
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
enum PersistOutcome {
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
enum BaselineDiff {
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

/// The file stem of one music state key: the hex blake3 hash of
/// the complete key.
fn state_stem(key: &str) -> String { tuliprox_core::model::music_state_stem(key) }

/// Owns the record keys one write took out of the live state,
/// from the capture and from a recovery clone. Dropping it
/// while armed puts the keys back and marks the disk baseline
/// uncertain, so a caller that stops waiting (a cancelled
/// flush) can never lose the keys before the write result is
/// known. Success and the explicit settled paths disarm it.
struct DirtyKeyGuard {
    entry: Arc<UserEntry>,
    dirty: BTreeSet<StateKey>,
    removed: BTreeSet<StateKey>,
    armed: bool,
}

impl DirtyKeyGuard {
    fn new(entry: Arc<UserEntry>, dirty: BTreeSet<StateKey>, removed: BTreeSet<StateKey>) -> Self {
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
async fn persist_snapshot(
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
async fn reconciled_diff(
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

/// The record key of one queue entry order. The zero-padded
/// order keeps the sorted record order equal to the queue order.
fn queue_entry_key(order: u64) -> StateKey { (KIND_QUEUE_ENTRY, format!("{order:020}")) }

/// The record key of one recent play. The sign-bit flip keeps
/// signed play times in key order, and the sequence breaks ties
/// between plays in one millisecond while older plays leave.
fn recent_play_key(played_at_ms: i64, seq: u64) -> StateKey {
    let ordered_ms = played_at_ms.cast_unsigned() ^ (1_u64 << 63);
    (KIND_RECENT_PLAY, format!("{ordered_ms:020}:{seq:020}"))
}

/// The meta record of one state under the account username.
fn meta_record(data: &UserStateData, username: &str) -> MetaRecord {
    let (queue_current, queue_current_index) = match data
        .play_queue
        .current_entry_id
        .and_then(|entry_id| data.play_queue.entries.iter().position(|entry| entry.entry_id == entry_id))
    {
        Some(index) => (Some(data.play_queue.entries[index].track_id.clone()), Some(index)),
        None => (None, None),
    };
    MetaRecord {
        username: username.to_string(),
        version: data.version,
        lastfm_auth_attempt: data.lastfm_auth_attempt,
        queue_current,
        queue_current_index,
        queue_position_ms: data.play_queue.position_ms,
        queue_changed_ms: data.play_queue.changed_ms,
        queue_changed_by: data.play_queue.changed_by.clone(),
        queue_client_seqs: Vec::new(),
        next_playlist_order: data.next_playlist_order,
        next_play_seq: data.next_play_seq,
        queue_current_entry_id: data.play_queue.current_entry_id,
        queue_next_entry_id: data.play_queue.next_entry_id,
        queue_revision: data.play_queue.revision,
        listenbrainz_connection_id: data.listenbrainz_connection_id,
        lastfm_connection_id: data.lastfm_connection_id,
        queue_position_version: data.play_queue.position_version,
    }
}

/// The stored header form of one playlist.
fn stored_playlist_header(playlist: &PlaylistData) -> StoredPlaylistHeader {
    StoredPlaylistHeader {
        order: playlist.order,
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

/// The stored form of one queue entry.
fn stored_queue_entry(entry: &QueueEntryData) -> StoredQueueEntry {
    StoredQueueEntry { entry_id: entry.entry_id, track_id: entry.track_id.clone() }
}

/// The sequence of one recent play by index. Plays without a
/// stored sequence take the next sequences in list order.
/// The playback id of one recent play by index. Plays without
/// one take the empty id.
fn recent_playback_id(data: &UserStateData, index: usize) -> String {
    data.recent_playback_ids.get(index).cloned().unwrap_or_default()
}

/// The Web source flag of one recent play by index. Plays
/// without one count as not from the Web adapter.
fn recent_playback_from_web(data: &UserStateData, index: usize) -> bool {
    data.recent_playback_from_web.get(index).copied().unwrap_or(false)
}

fn recent_play_seq(data: &UserStateData, index: usize) -> u64 {
    data.recent_play_seqs
        .get(index)
        .copied()
        .unwrap_or_else(|| data.next_play_seq.saturating_add(u64::try_from(index).unwrap_or(u64::MAX)))
}

/// Builds the recent play records once when a capture holds any
/// of them, so each tracked play resolves without a scan.
fn recent_records_index(data: &UserStateData, dirty: &BTreeSet<StateKey>) -> Option<BTreeMap<StateKey, StateRecord>> {
    if !dirty.iter().any(|(kind, _)| *kind == KIND_RECENT_PLAY) {
        return None;
    }
    Some(
        data.recent_plays
            .iter()
            .enumerate()
            .map(|(index, (track_id, played_at_ms))| {
                let seq = recent_play_seq(data, index);
                let stored = StoredRecentPlay {
                    track_id: track_id.clone(),
                    played_at_ms: *played_at_ms,
                    seq,
                    playback_id: recent_playback_id(data, index),
                    from_web: recent_playback_from_web(data, index),
                };
                (recent_play_key(*played_at_ms, seq), StateRecord::RecentPlay(stored))
            })
            .collect(),
    )
}

/// The current value of one tracked record key, when the state
/// still holds it. The meta record takes the account username.
fn record_value(
    data: &UserStateData,
    key: &StateKey,
    username: &str,
    recent_records: Option<&BTreeMap<StateKey, StateRecord>>,
) -> Option<StateRecord> {
    match key.0 {
        KIND_META => Some(StateRecord::Meta(meta_record(data, username))),
        KIND_STAR => data.starred.get(&key.1).copied().map(StateRecord::Star),
        KIND_RATING => data.ratings.get(&key.1).copied().map(StateRecord::Rating),
        KIND_PLAY => data.plays.get(&key.1).copied().map(StateRecord::Play),
        KIND_PLAYLIST => data
            .playlists
            .iter()
            .find(|playlist| playlist.id == key.1)
            .map(|playlist| StateRecord::Playlist(stored_playlist_header(playlist))),
        KIND_PLAYLIST_ENTRY => {
            let separator = key.1.rfind('\u{0}')?;
            let (playlist_id, position) = key.1.split_at(separator);
            let position: usize = position[1..].parse().ok()?;
            data.playlists
                .iter()
                .find(|playlist| playlist.id == playlist_id)
                .and_then(|playlist| playlist.entries.get(position))
                .map(|track_id| StateRecord::PlaylistEntry(track_id.clone()))
        }
        // Entries stay sorted by order, so one tracked key
        // resolves by binary search instead of a scan or a
        // whole-queue record map.
        KIND_QUEUE_ENTRY => {
            let order: u64 = key.1.parse().ok()?;
            let entries = &data.play_queue.entries;
            let at = entries.partition_point(|entry| entry.order < order);
            entries
                .get(at)
                .filter(|entry| entry.order == order)
                .map(|entry| StateRecord::QueueEntry(stored_queue_entry(entry)))
        }
        KIND_BOOKMARK => data.bookmarks.get(&key.1).map(|bookmark| {
            StateRecord::Bookmark(StoredBookmark {
                position_ms: bookmark.position_ms,
                comment: bookmark.comment.clone(),
                created_ms: bookmark.created_ms,
                changed_ms: bookmark.changed_ms,
            })
        }),
        KIND_LISTENBRAINZ => data.listenbrainz_token.clone().map(StateRecord::ListenBrainz),
        KIND_LASTFM => data.lastfm.as_ref().map(|session| {
            StateRecord::LastFm(StoredLastFm {
                session_key: session.session_key.clone(),
                username: session.username.clone(),
            })
        }),
        KIND_RECENT_PLAY => recent_records.and_then(|records| records.get(key).cloned()).or_else(|| {
            data.recent_plays.iter().enumerate().find_map(|(index, (track_id, played_at_ms))| {
                let seq = recent_play_seq(data, index);
                (recent_play_key(*played_at_ms, seq) == *key).then(|| {
                    StateRecord::RecentPlay(StoredRecentPlay {
                        track_id: track_id.clone(),
                        played_at_ms: *played_at_ms,
                        seq,
                        playback_id: recent_playback_id(data, index),
                        from_web: recent_playback_from_web(data, index),
                    })
                })
            })
        }),
        _ => None,
    }
}

// Whole-state assemblies on this test thread. Thread-local so
// a parallel test seeding another store cannot move the count
// a flush test reads.
#[cfg(test)]
thread_local! {
    static STATE_RECORDS_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn state_records_calls_for_test() -> u64 { STATE_RECORDS_CALLS.with(std::cell::Cell::get) }

#[cfg(test)]
pub(crate) fn reset_state_records_calls_for_test() { STATE_RECORDS_CALLS.with(|calls| calls.set(0)); }

/// The records of one state, keyed for the database. Whole-state
/// assembly stays for test seeding and the ambiguous-commit
/// recovery diff; the flush path materializes tracked keys only.
fn state_records(data: &UserStateData) -> BTreeMap<StateKey, StateRecord> {
    #[cfg(test)]
    STATE_RECORDS_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
    let mut records: BTreeMap<StateKey, StateRecord> = BTreeMap::new();
    records.insert((KIND_META, String::new()), StateRecord::Meta(meta_record(data, &data.username)));
    for (id, starred_ms) in &data.starred {
        records.insert((KIND_STAR, id.clone()), StateRecord::Star(*starred_ms));
    }
    for (id, rating) in &data.ratings {
        records.insert((KIND_RATING, id.clone()), StateRecord::Rating(*rating));
    }
    for (id, play) in &data.plays {
        records.insert((KIND_PLAY, id.clone()), StateRecord::Play(*play));
    }
    for playlist in &data.playlists {
        records.insert((KIND_PLAYLIST, playlist.id.clone()), StateRecord::Playlist(stored_playlist_header(playlist)));
        for (position, track_id) in playlist.entries.iter().enumerate() {
            records.insert(playlist_entry_key(&playlist.id, position), StateRecord::PlaylistEntry(track_id.clone()));
        }
    }
    for entry in &data.play_queue.entries {
        records.insert(queue_entry_key(entry.order), StateRecord::QueueEntry(stored_queue_entry(entry)));
    }
    for (id, bookmark) in &data.bookmarks {
        let stored = StoredBookmark {
            position_ms: bookmark.position_ms,
            comment: bookmark.comment.clone(),
            created_ms: bookmark.created_ms,
            changed_ms: bookmark.changed_ms,
        };
        records.insert((KIND_BOOKMARK, id.clone()), StateRecord::Bookmark(stored));
    }
    if let Some(token) = &data.listenbrainz_token {
        records.insert((KIND_LISTENBRAINZ, String::new()), StateRecord::ListenBrainz(token.clone()));
    }
    if let Some(lastfm) = &data.lastfm {
        let stored = StoredLastFm { session_key: lastfm.session_key.clone(), username: lastfm.username.clone() };
        records.insert((KIND_LASTFM, String::new()), StateRecord::LastFm(stored));
    }
    for (index, (track_id, played_at_ms)) in data.recent_plays.iter().enumerate() {
        let seq = recent_play_seq(data, index);
        let stored = StoredRecentPlay {
            track_id: track_id.clone(),
            played_at_ms: *played_at_ms,
            seq,
            playback_id: recent_playback_id(data, index),
            from_web: recent_playback_from_web(data, index),
        };
        records.insert(recent_play_key(*played_at_ms, seq), StateRecord::RecentPlay(stored));
    }
    records
}

/// The upserts and deletes that turn the stored state into the
/// current one. Only the ambiguous-commit recovery diff uses this
/// whole-state comparison; the meta record is written whenever
/// it changed, version included, so the version on disk never
/// lags the state that a restart would load.
fn diff_records(stored: &UserStateData, current: &UserStateData) -> (Vec<(StateKey, StateRecord)>, Vec<StateKey>) {
    let old_records = state_records(stored);
    let new_records = state_records(current);
    let mut upserts = Vec::new();
    let mut deletes = Vec::new();
    for (key, value) in &new_records {
        match old_records.get(key) {
            Some(old_value) if old_value == value => {}
            _ => upserts.push((key.clone(), value.clone())),
        }
    }
    for key in old_records.keys() {
        if !new_records.contains_key(key) {
            deletes.push(key.clone());
        }
    }
    (upserts, deletes)
}

/// Resolves the legacy current track and raw index of records
/// older than entry ids onto the loaded entries, where both
/// sides exist.
fn resolve_legacy_queue_current(
    data: &mut UserStateData,
    legacy_current: Option<&String>,
    legacy_index: Option<usize>,
) {
    if data.play_queue.current_entry_id.is_none() {
        if let Some(index) = legacy_index {
            if let Some(entry) = data.play_queue.entries.get(index) {
                if legacy_current.is_none_or(|current| current == &entry.track_id) {
                    data.play_queue.current_entry_id = Some(entry.entry_id);
                }
            }
        }
        if data.play_queue.current_entry_id.is_none() {
            if let Some(current) = legacy_current {
                if let Some(entry) = data.play_queue.entries.iter().find(|entry| &entry.track_id == current) {
                    data.play_queue.current_entry_id = Some(entry.entry_id);
                }
            }
        }
    }
}

/// Applies the meta record scalars to the state being assembled
/// and hands back the legacy queue current fields for resolution
/// once the entries are in.
fn apply_meta_record(data: &mut UserStateData, meta: MetaRecord) -> (Option<String>, Option<usize>) {
    data.username = meta.username;
    data.version = meta.version;
    data.lastfm_auth_attempt = meta.lastfm_auth_attempt;
    data.play_queue.current_entry_id = meta.queue_current_entry_id;
    data.play_queue.position_ms = meta.queue_position_ms;
    data.play_queue.changed_ms = meta.queue_changed_ms;
    data.play_queue.changed_by = meta.queue_changed_by;
    data.play_queue.next_entry_id = meta.queue_next_entry_id;
    data.play_queue.revision = meta.queue_revision;
    data.next_playlist_order = meta.next_playlist_order;
    data.next_play_seq = meta.next_play_seq;
    data.listenbrainz_connection_id = meta.listenbrainz_connection_id;
    data.lastfm_connection_id = meta.lastfm_connection_id;
    data.play_queue.position_version = meta.queue_position_version;
    (meta.queue_current, meta.queue_current_index)
}

/// Sorts the loaded playlist headers into list order, attaches
/// their entry records, and seeds the entry baselines from them.
/// Records arrive in sorted key order, so each playlist's
/// entries already stand in position order. Entries whose header
/// is gone stay out with it.
fn attach_playlist_entries(
    data: &mut UserStateData,
    mut playlists: Vec<(u64, PlaylistData)>,
    playlist_entries: Vec<(String, usize, String)>,
) {
    playlists.sort_by_key(|(order, _)| *order);
    data.playlists = playlists.into_iter().map(|(_, playlist)| playlist).collect();
    for (playlist_id, _, track_id) in playlist_entries {
        if let Some(playlist) = data.playlists.iter_mut().find(|playlist| playlist.id == playlist_id) {
            playlist.entries.push(track_id);
        }
    }
    for playlist in &data.playlists {
        data.playlist_entry_baseline.insert(playlist.id.clone(), playlist.entries.clone());
    }
}

/// Assembles a state from its records in sorted key order,
/// streaming one record at a time so the load never holds a full
/// second copy of the file next to the state it builds. A record
/// whose value variant does not match its kind byte fails the load.
fn records_to_data(records: impl Iterator<Item = io::Result<(StateKey, StateRecord)>>) -> io::Result<UserStateData> {
    let mut data = UserStateData::default();
    let mut legacy_queue_current: Option<String> = None;
    let mut legacy_queue_index: Option<usize> = None;
    let mut playlists: Vec<(u64, PlaylistData)> = Vec::new();
    let mut playlist_entries: Vec<(String, usize, String)> = Vec::new();
    for entry in records {
        let ((kind, id), record) = entry?;
        match (kind, record) {
            (KIND_META, StateRecord::Meta(meta)) => {
                let (legacy_current, legacy_index) = apply_meta_record(&mut data, meta);
                legacy_queue_current = legacy_current;
                legacy_queue_index = legacy_index;
            }
            (KIND_STAR, StateRecord::Star(starred_ms)) => {
                data.starred.insert(id, starred_ms);
            }
            (KIND_RATING, StateRecord::Rating(rating)) => {
                data.ratings.insert(id, rating);
            }
            (KIND_PLAY, StateRecord::Play(play)) => {
                data.plays.insert(id, play);
            }
            (KIND_PLAYLIST, StateRecord::Playlist(stored)) => {
                playlists.push((
                    stored.order,
                    PlaylistData {
                        id: stored.id,
                        name: stored.name,
                        comment: stored.comment,
                        public: stored.public,
                        created_ms: stored.created_ms,
                        changed_ms: stored.changed_ms,
                        entries: Vec::new(),
                        source_url: stored.source_url,
                        order: stored.order,
                        revision: stored.revision,
                    },
                ));
            }
            (KIND_PLAYLIST_ENTRY, StateRecord::PlaylistEntry(track_id)) => {
                let separator = id.rfind('\u{0}');
                let parsed = separator.and_then(|at| {
                    let (playlist_id, position) = id.split_at(at);
                    position[1..].parse::<usize>().ok().map(|position| (playlist_id.to_string(), position))
                });
                if let Some((playlist_id, position)) = parsed {
                    playlist_entries.push((playlist_id, position, track_id));
                }
            }
            (KIND_QUEUE_ENTRY, StateRecord::QueueEntry(stored)) => {
                let order = id.parse::<u64>().unwrap_or(0);
                data.play_queue.entries.push(QueueEntryData {
                    order,
                    entry_id: stored.entry_id,
                    track_id: stored.track_id,
                });
            }
            (KIND_BOOKMARK, StateRecord::Bookmark(stored)) => {
                data.bookmarks.insert(
                    id,
                    BookmarkData {
                        position_ms: stored.position_ms,
                        comment: stored.comment,
                        created_ms: stored.created_ms,
                        changed_ms: stored.changed_ms,
                    },
                );
            }
            (KIND_LISTENBRAINZ, StateRecord::ListenBrainz(token)) => {
                data.listenbrainz_token = Some(token);
            }
            (KIND_LASTFM, StateRecord::LastFm(stored)) => {
                data.lastfm = Some(LastFmSessionData { session_key: stored.session_key, username: stored.username });
            }
            (KIND_RECENT_PLAY, StateRecord::RecentPlay(stored)) => {
                data.recent_plays.push((stored.track_id, stored.played_at_ms));
                data.recent_play_seqs.push(stored.seq);
                data.recent_playback_ids.push(stored.playback_id);
                data.recent_playback_from_web.push(stored.from_web);
            }
            (kind, _) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("record kind {kind} carries a mismatched value"),
                ));
            }
        }
    }
    attach_playlist_entries(&mut data, playlists, playlist_entries);
    // The counters in the meta record lead their items, but a file
    // written with hand-picked orders or sequences must not hand
    // out an order or sequence that a loaded item already carries.
    if let Some(max_order) = data.playlists.iter().map(|playlist| playlist.order).max() {
        data.next_playlist_order = data.next_playlist_order.max(max_order.saturating_add(1));
    }
    if let Some(max_seq) = data.recent_play_seqs.iter().copied().max() {
        data.next_play_seq = data.next_play_seq.max(max_seq.saturating_add(1));
    }
    resolve_legacy_queue_current(&mut data, legacy_queue_current.as_ref(), legacy_queue_index);
    if let Some(max_id) = data.play_queue.entries.iter().map(|entry| entry.entry_id).max() {
        data.play_queue.next_entry_id = data.play_queue.next_entry_id.max(max_id.saturating_add(1));
    }
    Ok(data)
}

/// Whether one load failure proves the stored bytes are corrupt:
/// a decode or format error, or a truncated read. Every other
/// error (permissions, recovery failures) may clear on its own, so
/// it never quarantines a readable database.
fn is_corruption_error(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof)
}

/// Replays a pending write-ahead log of one state database, when
/// one waits. A pending WAL is checked before a missing database
/// reads as empty: recovery needs the main file, so its failure
/// keeps the caller from reading an empty state beside a WAL that
/// still holds committed work.
fn recover_pending_wal_if_any(path: &Path) -> io::Result<()> {
    let wal_pending = tuliprox_repository::wal_path(path).try_exists()?
        || tuliprox_repository::wal_temporary_path(path).try_exists()?;
    if wal_pending {
        tuliprox_repository::recover_pending_wal(path)?;
    }
    Ok(())
}

/// Reads every record of one state database. A missing file reads
/// as `None`. Opening the database replays a pending write-ahead
/// log first, so an interrupted flush still lands.
fn load_user_db(path: &Path) -> io::Result<Option<UserStateData>> {
    // Recovery runs as its own step before the database opens, so
    // a WAL failure answers as a recovery failure and never as a
    // decode failure of the main file.
    recover_pending_wal_if_any(path)?;
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => return Err(err),
    }
    let mut query = match BPlusTreeQuery::<StateKey, StateRecord>::try_new(path) {
        Ok(query) => query,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    // The query drops here, at the end of the load, so its memory
    // mapped snapshot is released as soon as the state is built.
    records_to_data(query.iter()).map(Some)
}

/// Reads only the playlist header records of one state database,
/// in stored list order. A missing file reads as `None`. Entry
/// records stay unread, so a listing page never walks them.
fn load_playlist_headers(path: &Path) -> io::Result<Option<Vec<StoredPlaylistHeader>>> {
    recover_pending_wal_if_any(path)?;
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => return Err(err),
    }
    let mut query = match BPlusTreeQuery::<StateKey, StateRecord>::try_new(path) {
        Ok(query) => query,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let start: StateKey = (KIND_PLAYLIST, String::new());
    let end: StateKey = (KIND_PLAYLIST + 1, String::new());
    let mut headers = Vec::new();
    for entry in query.range_iter(std::ops::Bound::Included(&start), std::ops::Bound::Excluded(&end)) {
        let (_, record) = entry?;
        match record {
            StateRecord::Playlist(header) => headers.push(header),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "playlist header range carries a mismatched value",
                ));
            }
        }
    }
    headers.sort_by_key(|header| header.order);
    Ok(Some(headers))
}

/// Reads one playlist with its entries from one state database: a
/// point query for the header plus a range read over that
/// playlist's entry records. A missing file or header reads as
/// `None`.
fn load_playlist_full(path: &Path, playlist_id: &str) -> io::Result<Option<PlaylistData>> {
    recover_pending_wal_if_any(path)?;
    match path.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(err) => return Err(err),
    }
    let mut query = match BPlusTreeQuery::<StateKey, StateRecord>::try_new(path) {
        Ok(query) => query,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let header_key = (KIND_PLAYLIST, playlist_id.to_string());
    let found = query.query(&header_key).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    let Some(StateRecord::Playlist(header)) = found else { return Ok(None) };
    let start: StateKey = (KIND_PLAYLIST_ENTRY, format!("{playlist_id}\u{0}"));
    let end: StateKey = (KIND_PLAYLIST_ENTRY, format!("{playlist_id}\u{1}"));
    let mut entries = Vec::new();
    for entry in query.range_iter(std::ops::Bound::Included(&start), std::ops::Bound::Excluded(&end)) {
        let (_, record) = entry?;
        match record {
            StateRecord::PlaylistEntry(track_id) => entries.push(track_id),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "playlist entry range carries a mismatched value",
                ));
            }
        }
    }
    Ok(Some(PlaylistData {
        id: header.id,
        name: header.name,
        comment: header.comment,
        public: header.public,
        created_ms: header.created_ms,
        changed_ms: header.changed_ms,
        entries,
        source_url: header.source_url,
        order: header.order,
        revision: header.revision,
    }))
}

/// Restricts one file to the owner, like the secret-bearing files
/// elsewhere in the store. Best effort outside unix.
#[cfg(unix)]
fn chmod_owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn chmod_owner_only(_path: &Path) {}

/// Creates the users directory owner-only and tightens it when it
/// already exists with wider permissions. The databases inside hold
/// credentials, so other accounts on the host never list or open
/// them.
fn ensure_users_dir(parent: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // Create with the owner-only mode in the same step, then
        // tighten a pre-existing directory; a failed tightening
        // fails the caller instead of leaving secrets listed.
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Sequence for staging file names. One name per creation keeps
/// concurrent creations for different users apart; the process
/// id keeps a restarted process off a crashed predecessor's
/// staging file.
static DB_STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn db_staging_path(path: &Path) -> PathBuf {
    let sequence = DB_STAGING_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    let stem = path.file_name().map_or_else(|| "state.db".to_string(), |name| name.to_string_lossy().into_owned());
    let staging_name = format!("{stem}.staging-{}-{sequence}", std::process::id());
    match path.parent() {
        Some(parent) => parent.join(staging_name),
        None => PathBuf::from(staging_name),
    }
}

/// Removes only the staging artifacts of one creation. The
/// destination is never an artifact of this set, so a failure
/// here cannot unlink a database another writer published.
fn remove_db_staging(path: &Path, staging: &Path) -> io::Result<()> {
    match tuliprox_repository::BPlusTreeStagingArtifacts::new(path, staging) {
        Ok(artifacts) => artifacts.remove_owned_staging_artifacts(),
        Err(_) => std::fs::remove_file(staging),
    }
}

/// The sync targets one creation publication always covers,
/// storage directory first and the database file itself last:
/// the storage directory, every directory below it down to
/// `users`, and the database. The sync function syncs the
/// containing directory of each target, so the pass fsyncs
/// the storage directory's entry in its parent, then the
/// storage, `subsonic` and `users` directories, with the last
/// target fsyncing `users` for the database entry itself.
/// Ancestors above the storage directory are the operator's
/// provisioned path and never sync. The chain syncs on every
/// creation, whether the hierarchy already existed or this
/// creation made it, so no discovery of created directories
/// is needed. A database outside the storage directory syncs
/// only its own containing directory.
fn creation_sync_targets(path: &Path, storage_dir: &Path) -> Vec<PathBuf> {
    let Ok(relative) = path.strip_prefix(storage_dir) else {
        return vec![path.to_path_buf()];
    };
    let mut targets = vec![storage_dir.to_path_buf()];
    let mut current = storage_dir.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        targets.push(current.clone());
    }
    targets
}

/// Publishes the staged file at the destination without ever
/// replacing an existing one: one no-replace move claims the
/// final name, so a database that appeared meanwhile answers
/// `AlreadyExists` and stays exact, and no copy ever writes
/// partial contents at the final name. A platform without a
/// safe move fails here and creates no destination. After the
/// final name exists, the bounded containing chain syncs
/// before success, so an OS crash cannot lose an entry the
/// caller already counts as persisted. A sync failure sets
/// the pending flag of the database and surfaces as an error;
/// the published file stays in place.
fn publish_db_staging(
    staging: &Path,
    path: &Path,
    storage_dir: &Path,
    sync_dir: &dyn Fn(&Path) -> io::Result<()>,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    tuliprox_repository::with_exclusive_sidecar_lock(path, || {
        // A WAL at the destination belongs to a database this
        // creation plan never saw; publishing beside it leaves a
        // database whose next cold load recovers that WAL.
        for wal in [tuliprox_repository::wal_path(path), tuliprox_repository::wal_temporary_path(path)] {
            if wal.try_exists()? {
                return Err(io::Error::other(format!("destination write-ahead log exists: {}", wal.display())));
            }
        }
        tuliprox_core::utils::move_file_platform(staging, path, false)?;
        pending.sync_chain(path, storage_dir, sync_dir, None)
    })
}

/// Creates the state database from the complete record set. The
/// tree is built and stored in a staging file owned by this
/// operation, then published without replacing an existing
/// destination. An existing database answers `AlreadyExists`,
/// so a creation plan never lands in a database that appeared
/// after the plan was built, and no incremental write follows
/// the publication. A destination WAL refuses publication and
/// stays in place. On failure only the staging artifacts are
/// removed; a directory sync failure after the move keeps the
/// published file, sets the pending flag of the database, and
/// surfaces through the caller's unknown-baseline path instead.
fn create_user_db_from_records(
    path: &Path,
    storage_dir: &Path,
    upserts: &[(StateKey, StateRecord)],
    sync_dir: &dyn Fn(&Path) -> io::Result<()>,
    after_staging: &dyn Fn() -> io::Result<()>,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_users_dir(parent)?;
    }
    let staging = db_staging_path(path);
    let staged = (|| -> io::Result<()> {
        let mut tree = BPlusTree::<StateKey, StateRecord>::new();
        for (key, value) in upserts {
            tree.insert(key.clone(), value.clone());
        }
        tree.store(&staging)?;
        after_staging()?;
        publish_db_staging(&staging, path, storage_dir, sync_dir, pending)
    })();
    match staged {
        Ok(()) => {
            // The database is published and synced; removing
            // the staging artifacts is separate cleanup and a
            // failure here only logs.
            if let Err(err) = remove_db_staging(path, &staging) {
                log::warn!("could not remove staging artifacts of {}: {err}", path.display());
            }
            chmod_owner_only(path);
            Ok(())
        }
        Err(err) => {
            let _ = remove_db_staging(path, &staging);
            Err(err)
        }
    }
}

/// Writes one complete state as a database file. Test builds
/// only, so endpoint tests can seed disk state without a store.
#[cfg(test)]
pub(crate) fn write_state_db_for_test(path: &Path, data: &UserStateData) {
    if let Some(parent) = path.parent() {
        ensure_users_dir(parent).expect("users dir");
    }
    let mut tree = BPlusTree::<StateKey, StateRecord>::new();
    for (key, value) in state_records(data) {
        tree.insert(key, value);
    }
    tree.store(path).expect("state db");
}

/// Writes one record diff as a single batch commit. With
/// `create_if_missing` the complete record set is published
/// from a staging file and an existing database fails with
/// `AlreadyExists` untouched; deletes name records of the
/// empty baseline a creation diffs against, so none exist.
/// Without it the open requires the existing database and a
/// vanished file fails with `NotFound`. Either way the caller
/// reconciles against disk instead of landing a batch in the
/// wrong tree.
fn write_user_diff(
    path: &Path,
    storage_dir: &Path,
    upserts: &[(StateKey, StateRecord)],
    deletes: &[StateKey],
    create_if_missing: bool,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    write_user_diff_inner(
        path,
        storage_dir,
        upserts,
        deletes,
        create_if_missing,
        &tuliprox_repository::sync_parent_directory,
        &|| Ok(()),
        pending,
    )
}

/// The write above with the publication hooks explicit: the
/// directory sync runs after the final name exists, and
/// `after_staging` runs after the staging writer created its
/// artifact and before publication. Production passes the real
/// sync and a no-op hook; tests inject failures at both points.
#[allow(clippy::too_many_arguments)]
fn write_user_diff_inner(
    path: &Path,
    storage_dir: &Path,
    upserts: &[(StateKey, StateRecord)],
    deletes: &[StateKey],
    create_if_missing: bool,
    sync_dir: &dyn Fn(&Path) -> io::Result<()>,
    after_staging: &dyn Fn() -> io::Result<()>,
    pending: &PendingDirSyncs,
) -> io::Result<()> {
    if create_if_missing {
        return create_user_db_from_records(path, storage_dir, upserts, sync_dir, after_staging, pending);
    }
    if upserts.is_empty() && deletes.is_empty() {
        return Ok(());
    }
    let mut tree = BPlusTreeUpdate::<StateKey, StateRecord>::try_new_with_backoff(path)?;
    tree.set_flush_policy(FlushPolicy::Batch);
    if !upserts.is_empty() {
        let refs: Vec<(&StateKey, &StateRecord)> = upserts.iter().map(|(key, value)| (key, value)).collect();
        tree.upsert_batch(&refs)?;
    }
    if !deletes.is_empty() {
        let refs: Vec<&StateKey> = deletes.iter().collect();
        tree.delete_batch(&refs)?;
    }
    tree.commit()?;
    chmod_owner_only(path);
    chmod_owner_only(&tuliprox_repository::wal_path(path));
    chmod_owner_only(&tuliprox_repository::wal_temporary_path(path));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        diff_records, ensure_bookmark_room, ensure_comment_len, ensure_name_len, ensure_play_room,
        ensure_playlist_entries, ensure_playlist_room, ensure_queue_entries, ensure_rating_room, ensure_scrobble_batch,
        ensure_starred_room, persist_snapshot, FlushSnapshot, NowPlayingEntry, PersistOutcome, QueueData,
        QueueEntryData, ScrobbleEvent, ScrobbleHook, SubsonicUserState, UserStateData, UserStateError,
        WebPlayAdmission, KIND_META, KIND_QUEUE_ENTRY, QUEUE_ORDER_STEP,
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
        root.join("subsonic").join("users").join(format!("{}.db", super::state_stem(key)))
    }

    /// Writes one state as a complete database file, the way a
    /// first flush of a fresh store leaves it on disk.
    fn write_state_db(path: &std::path::Path, data: &UserStateData) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("users dir");
        }
        let mut tree = tuliprox_repository::BPlusTree::<super::StateKey, super::StateRecord>::new();
        for (key, value) in super::state_records(data) {
            tree.insert(key, value);
        }
        tree.store(path).expect("state db");
    }

    fn read_state_db(path: &std::path::Path) -> UserStateData {
        super::load_user_db(path).expect("state db loads").expect("state db exists")
    }

    /// The storage directory and every prefix of `path` below
    /// it, storage first and the path itself last: the exact
    /// bounded creation sync chain.
    fn bounded_sync_chain(path: &std::path::Path, storage: &std::path::Path) -> Vec<PathBuf> {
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
    struct HoldReleaseGuard(Arc<super::TestLoadHold>);

    impl Drop for HoldReleaseGuard {
        fn drop(&mut self) { self.0.release(); }
    }

    /// Moves the mtime past a cached copy, so a rewritten database
    /// of the same length still misses the listing cache.
    fn bump_mtime(path: &std::path::Path) {
        let file = std::fs::OpenOptions::new().write(true).open(path).expect("state db opens");
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)).expect("mtime set");
    }

    #[tokio::test]
    async fn closure_commit_bumps_version_and_stale_write_is_skipped() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("flush");
        let entry = store.entry_for("music:alice");
        let stale = FlushSnapshot {
            generation: entry.rollover_generation.load(std::sync::atomic::Ordering::SeqCst),
            version: 1,
            upserts: Vec::new(),
            deletes: Vec::new(),
            dirty_keys: std::collections::BTreeSet::default(),
            removed_keys: std::collections::BTreeSet::default(),
        };
        persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", stale)
            .await
            .expect("stale write stays ok");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        // A closure that validates before it mutates leaves the state
        // unchanged when it answers an error.
        let failed = store
            .update("music:alice", |data| {
                if data.starred.contains_key("song-1") {
                    return Err(UserStateError::limit("no room"));
                }
                data.set_starred("song-2".to_string(), 200);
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
                    data.set_starred(id, 100);
                    Ok(())
                })
                .await
                .expect("commit");
        }
        assert!(!user_file(dir.path(), "music:alice").exists(), "flush waits for the delay");
        // Wait for the blocking write on real time (bounded at
        // ten seconds) while stepping the paused clock past the
        // delay: the flush timer may register after a single
        // advance, and paused-clock sleeps alone spin past a slow
        // blocking write and wore out the old iteration budget.
        let entry = store.entry_for("music:alice");
        let mut flushed = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if entry.persisted_marker() == (0, 3) {
                flushed = true;
                break;
            }
            tokio::time::advance(std::time::Duration::from_millis(100)).await;
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(flushed, "flush runs after the delay");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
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
                data.set_rating("album-1".to_string(), 4);
                data.set_play("song-1".to_string(), super::PlayStat { count: 2, last_ms: 500 });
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
                data.set_starred("song-1".to_string(), 100);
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
                data.set_starred("song-1".to_string(), 100);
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
        write_state_db(&path, &stored);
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
                    data.set_starred(song.to_string(), 100);
                    Ok(())
                })
                .await
                .expect("commit");
        }
        assert!(!user_file(dir.path(), "music:alice").exists());
        assert!(!user_file(dir.path(), "music:bob").exists());
        store.flush_all().await;
        for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
            let on_disk = read_state_db(&user_file(dir.path(), key));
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
        write_state_db(&path, &bob);

        let first = store.disk_snapshots().await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].username, "bob");
        assert_eq!(first[0].playlists.len(), 0);
        assert_eq!(store.disk_read_count(), 1);
        let second = store.disk_snapshots().await;
        assert_eq!(second.len(), 1);
        assert_eq!(store.disk_read_count(), 1);

        let mut changed = UserStateData { username: "bob".to_string(), version: 2, ..UserStateData::default() };
        changed.starred.insert("song-1".to_string(), 100);
        changed.playlists.push(super::PlaylistData {
            id: "pl-bob".to_string(),
            name: "Changed".to_string(),
            comment: None,
            public: true,
            created_ms: 1,
            changed_ms: 2,
            entries: vec!["song-1".to_string(), "song-2".to_string()],
            source_url: None,
            order: 0,
            revision: 1,
        });
        write_state_db(&path, &changed);
        bump_mtime(&path);
        let third = store.disk_snapshots().await;
        assert_eq!(store.disk_read_count(), 2);
        assert_eq!(third[0].playlists.len(), 1);
        assert_eq!(third[0].playlists[0].name, "Changed");
        assert_eq!(third[0].playlists[0].entry_count, 2);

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
                data.set_listenbrainz_token(Some("lb-secret".to_string()));
                data.set_lastfm(Some(super::LastFmSessionData {
                    session_key: "lf-secret".to_string(),
                    username: "lfuser".to_string(),
                }));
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
                data.set_starred("song-1".to_string(), 100);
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
                data.set_starred("song-1".to_string(), 100);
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
                data.set_starred("song-2".to_string(), 200);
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
                data.set_starred("song-1".to_string(), 100);
                data.set_listenbrainz_token(Some("lb-secret".to_string()));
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
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        let kept_path = user_file(dir.path(), "music:alice");
        let kept = read_state_db(&kept_path);
        assert_eq!(kept.version, 1, "the removed account file stays on disk at the first flush version");
        assert_eq!(kept.starred.get("song-1"), Some(&100));
        assert!(!kept.starred.contains_key("song-2"), "the delayed flush wrote nothing after the removal");
        assert!(!store.usernames().iter().any(|name| name == "alice"), "cached entry dropped");
        assert!(store.take_lastfm_pending("tok-1").is_none(), "pending authorizations invalidated");
        for _ in 0..40 {
            tokio::time::advance(std::time::Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
        }
        let after = read_state_db(&kept_path);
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
            write_state_db(&path, &data);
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
                        data.set_starred("song-1".to_string(), 100);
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
        assert_eq!(listing[0].username, "bob");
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
            from_web: false,
            player_id: 0,
            started_ms: 1000,
            expires_at_ms,
            epoch: store.epoch("music:alice"),
            report_seq: 0,
        };
        store.set_now_playing(entry("phone", 1));
        store.set_now_playing(entry("desktop", 4_000_000_000_000));
        let entries = store.now_playing_entries();
        assert_eq!(entries.len(), 1, "expired entry pruned on update");
        assert_eq!(entries[0].client, "desktop");
    }

    #[test]
    fn limit_helpers_accept_the_boundary_and_reject_past_it() {
        assert!(ensure_playlist_room(199).is_ok());
        assert!(ensure_playlist_room(200).is_err());
        assert!(ensure_playlist_entries(5000).is_ok());
        assert!(ensure_playlist_entries(5001).is_err());
        assert!(ensure_queue_entries(5000).is_ok());
        assert!(ensure_queue_entries(5001).is_err());
        assert!(ensure_bookmark_room(999).is_ok());
        assert!(ensure_bookmark_room(1000).is_err());
        assert!(ensure_starred_room(49_999).is_ok());
        assert!(ensure_starred_room(50_000).is_err());
        assert!(ensure_rating_room(49_999).is_ok());
        assert!(ensure_rating_room(50_000).is_err());
        assert!(ensure_play_room(49_999).is_ok());
        assert!(ensure_play_room(50_000).is_err());
        assert!(ensure_name_len(&"x".repeat(256)).is_ok());
        assert!(ensure_name_len(&"x".repeat(257)).is_err());
        assert!(ensure_comment_len(&"x".repeat(1024)).is_ok());
        assert!(ensure_comment_len(&"x".repeat(1025)).is_err());
    }

    #[test]
    fn queue_inserts_take_the_midpoint_and_the_front_takes_the_opening_gap() {
        let mut queue = QueueData::default();
        assert_eq!(queue.push_entry("a"), 1);
        assert_eq!(queue.push_entry("b"), 2);
        assert_eq!(queue.entries[0].order, QUEUE_ORDER_STEP);
        assert_eq!(queue.entries[1].order, 2 * QUEUE_ORDER_STEP);
        assert_eq!(queue.insert_at(1, &["x".to_string()]), vec![3]);
        assert_eq!(queue.entries[1].track_id, "x");
        assert_eq!(queue.entries[1].order, QUEUE_ORDER_STEP + QUEUE_ORDER_STEP / 2);
        assert_eq!(queue.insert_at(0, &["head".to_string()]), vec![4]);
        assert_eq!(queue.entries[0].track_id, "head");
        assert_eq!(queue.entries[0].order, QUEUE_ORDER_STEP / 2);
        assert_eq!(queue.next_entry_id, 5);
    }

    #[test]
    fn queue_insert_without_a_gap_renumbers_the_whole_queue() {
        let mut queue = QueueData {
            entries: vec![
                QueueEntryData { order: 0, entry_id: 1, track_id: "a".to_string() },
                QueueEntryData { order: 1, entry_id: 2, track_id: "b".to_string() },
            ],
            next_entry_id: 3,
            ..Default::default()
        };
        assert_eq!(queue.insert_at(1, &["x".to_string()]), vec![3]);
        assert_eq!(
            queue
                .entries
                .iter()
                .map(|entry| (entry.order, entry.entry_id, entry.track_id.as_str()))
                .collect::<Vec<_>>(),
            vec![(QUEUE_ORDER_STEP, 1, "a"), (2 * QUEUE_ORDER_STEP, 3, "x"), (3 * QUEUE_ORDER_STEP, 2, "b"),]
        );
    }

    #[test]
    fn queue_batch_insert_and_remove_keep_exact_order_and_fallback() {
        let mut queue = QueueData::default();
        for index in 0..50 {
            queue.push_entry(&format!("t{index}"));
        }
        let fresh: Vec<String> = (0..30).map(|index| format!("fresh-{index}")).collect();
        let created = queue.insert_at(10, &fresh);
        assert_eq!(created, (51..=80).collect::<Vec<u64>>());
        assert_eq!(queue.entries.len(), 80);
        let track_ids: Vec<&str> = queue.entries.iter().map(|entry| entry.track_id.as_str()).collect();
        assert_eq!(track_ids[9], "t9");
        assert_eq!(track_ids[10], "fresh-0");
        assert_eq!(track_ids[39], "fresh-29");
        assert_eq!(track_ids[40], "t10");
        assert!(queue.entries.windows(2).all(|pair| pair[0].order < pair[1].order), "orders stay increasing");
        queue.set_current_entry(created[5], 700).expect("current lands");
        let mut remove: Vec<u64> = created[..10].to_vec();
        remove.push(created[5]);
        queue.remove_entries(&remove).expect("batch remove lands");
        assert_eq!(queue.entries.len(), 70);
        assert_eq!(queue.current_entry_id, Some(created[10]), "the next survivor becomes current");
        assert_eq!(queue.position_ms, 0);
        let before: Vec<u64> = queue.entries.iter().map(|entry| entry.entry_id).collect();
        assert_eq!(queue.remove_entries(&[created[10], 999_999]), Err(UserStateError::Superseded));
        assert_eq!(
            queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<u64>>(),
            before,
            "a rejected batch remove stores nothing"
        );
    }

    #[test]
    fn queue_remove_after_drops_the_tail_and_hands_current_to_the_anchor() {
        let mut queue = QueueData::default();
        for track in ["a", "b", "c", "d", "e"] {
            queue.push_entry(track);
        }
        queue.set_current_entry(4, 500).expect("current lands");
        assert_eq!(queue.remove_after(2), Ok(3));
        assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(queue.current_entry_id, Some(2), "the anchor becomes current when the tail held it");
        assert_eq!(queue.position_ms, 0);
        assert_eq!(queue.remove_after(2), Ok(0), "nothing after the anchor stays a no-op");
        assert_eq!(queue.remove_after(99), Err(UserStateError::Superseded));
        assert_eq!(
            queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(),
            vec![1, 2],
            "a rejected remove_after stores nothing"
        );
    }

    #[test]
    fn queue_shuffle_after_rewrites_only_the_tail_orders_for_a_fixed_seed() {
        let mut queue = QueueData::default();
        for track in ["a", "b", "c", "d", "e"] {
            queue.push_entry(track);
        }
        queue.set_current_entry(2, 100).expect("current lands");
        queue.shuffle_after(Some(2), 42).expect("shuffle lands");
        assert_eq!(
            queue.entries.iter().map(|entry| entry.track_id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "e", "c", "d"],
            "seed 42 turns the tail [c, d, e] into [e, c, d]"
        );
        assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![1, 2, 5, 3, 4]);
        assert_eq!(queue.entries[0].order, QUEUE_ORDER_STEP, "the prefix keeps its orders");
        assert_eq!(queue.entries[1].order, 2 * QUEUE_ORDER_STEP);
        assert!(queue.entries.windows(2).all(|pair| pair[0].order < pair[1].order), "orders stay ascending");
        assert_eq!(queue.current_entry_id, Some(2));

        let mut whole = QueueData::default();
        for track in ["a", "b", "c", "d", "e"] {
            whole.push_entry(track);
        }
        whole.shuffle_after(None, 7).expect("whole shuffle lands");
        assert_eq!(
            whole.entries.iter().map(|entry| entry.track_id.as_str()).collect::<Vec<_>>(),
            vec!["c", "b", "a", "e", "d"],
            "seed 7 shuffles the whole queue into this exact order"
        );
        assert_eq!(whole.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![3, 2, 1, 5, 4]);
        let before = whole.entries.clone();
        assert_eq!(whole.shuffle_after(Some(99), 1), Err(UserStateError::Superseded));
        assert_eq!(whole.entries, before, "an unknown anchor changes nothing");
        assert_eq!(whole.shuffle_after(Some(4), 1), Ok(()), "entry 4 sits last, so nothing shuffles");
        assert_eq!(whole.entries, before);
    }

    #[test]
    fn queue_move_and_remove_keep_entry_ids_and_fix_the_current_slot() {
        let mut queue = QueueData::default();
        queue.push_entry("a");
        queue.push_entry("b");
        queue.push_entry("c");
        queue.set_current_entry(2, 9000).expect("current lands");
        queue.move_entry(3, None).expect("move to front lands");
        assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![3, 1, 2]);
        assert_eq!(queue.current_entry_id, Some(2));
        queue.remove_entries(&[2]).expect("remove lands");
        assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![3, 1]);
        assert_eq!(queue.current_entry_id, Some(1), "the previous surviving entry takes the slot at the end");
        assert_eq!(queue.position_ms, 0);
        assert_eq!(queue.remove_entries(&[99]), Err(UserStateError::Superseded), "an unknown entry rejects whole");
        assert_eq!(queue.entries.len(), 2, "the rejected remove changed nothing");
    }

    #[test]
    fn queue_append_flush_diff_writes_one_entry_record_plus_meta() {
        let mut persisted = UserStateData::default();
        persisted.play_queue.push_entry("a");
        persisted.play_queue.bump_revision();
        let mut current = persisted.clone();
        current.version += 1;
        assert_eq!(current.play_queue.push_entry("b"), 2);
        current.play_queue.bump_revision();
        let (upserts, deletes) = diff_records(&persisted, &current);
        assert!(deletes.is_empty(), "an append deletes nothing: {deletes:?}");
        assert_eq!(upserts.len(), 2, "one queue entry plus the meta record: {upserts:?}");
        assert_eq!(upserts.iter().filter(|(key, _)| key.0 == KIND_QUEUE_ENTRY).count(), 1);
        assert_eq!(upserts.iter().filter(|(key, _)| key.0 == KIND_META).count(), 1);
        assert_eq!(
            upserts.iter().find(|(key, _)| key.0 == KIND_QUEUE_ENTRY).map(|(key, _)| key.1.clone()),
            Some(format!("{:020}", 2 * QUEUE_ORDER_STEP))
        );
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
            from_web: false,
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch: store.epoch("music:alice"),
            report_seq: 0,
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
        let playlist = |name: &str, order: u64| super::PlaylistData {
            id: format!("pl-{name}"),
            name: name.to_string(),
            comment: None,
            public: true,
            created_ms: 1,
            changed_ms: 1,
            entries: Vec::new(),
            source_url: None,
            order,
            revision: 1,
        };
        let mut bob = UserStateData { username: "bob".to_string(), version: 1, ..UserStateData::default() };
        bob.playlists.push(playlist("First", 0));
        write_state_db(&path, &bob);

        let first = store.disk_snapshots_cached().await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].playlists[0].name, "First");
        assert_eq!(store.disk_read_count(), 1);

        let mut changed = UserStateData { username: "bob".to_string(), version: 2, ..UserStateData::default() };
        changed.starred.insert("song-1".to_string(), 100);
        changed.playlists.push(playlist("Second", 0));
        write_state_db(&path, &changed);
        bump_mtime(&path);

        let second = store.disk_snapshots_cached().await;
        assert_eq!(second[0].playlists[0].name, "First");
        assert_eq!(store.disk_read_count(), 1);

        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        let third = store.disk_snapshots_cached().await;
        assert_eq!(third[0].playlists[0].name, "Second");
        assert_eq!(store.disk_read_count(), 2);
    }

    #[tokio::test]
    async fn unconfigured_key_calls_leave_no_entry_behind() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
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
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeDataLock);
        let mut pending = std::pin::pin!(store.update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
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
                data.set_starred("song-1".to_string(), 100);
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
                data.upsert_playlist(super::PlaylistData {
                    id: "pl-1".to_string(),
                    name: "Mix".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 2,
                    entries: vec!["song-1".to_string()],
                    source_url: None,
                    order: 0,
                    revision: 0,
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
    async fn disk_playlist_never_serves_a_loaded_owner() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "music:alice");
        let mut alice = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
        alice.upsert_playlist(super::PlaylistData {
            id: "pl-1".to_string(),
            name: "Mix".to_string(),
            comment: None,
            public: true,
            created_ms: 1,
            changed_ms: 1,
            entries: vec!["song-1".to_string()],
            source_url: None,
            order: 0,
            revision: 1,
        });
        write_state_db(&path, &alice);
        let (owner, playlist) = store.disk_playlist("pl-1").await.expect("the unloaded owner serves from disk");
        assert_eq!(owner, "alice");
        assert!(playlist.public);
        assert!(store.public_playlist_of("alice", "pl-1").await.is_some(), "unloaded owner");
        assert!(store.public_playlist_of("bob", "pl-1").await.is_none(), "another owner");
        store.snapshot("music:alice").await.expect("load");
        assert!(store.public_playlist_of("alice", "pl-1").await.is_some(), "the owner loaded meanwhile");
        store
            .update("music:alice", |data| {
                for playlist in &mut data.playlists {
                    if playlist.id == "pl-1" {
                        playlist.public = false;
                    }
                }
                data.touch_playlist("pl-1");
                Ok(())
            })
            .await
            .expect("turn private in memory");
        assert!(store.disk_playlist("pl-1").await.is_none(), "a loaded owner never serves its disk copy");
        assert!(store.public_playlist_of("alice", "pl-1").await.is_none(), "private in memory");
    }

    #[test]
    fn disk_cache_inserts_are_fenced_by_the_cache_generation() {
        let snapshot = || super::CachedDiskSnapshot {
            modified: std::time::SystemTime::UNIX_EPOCH,
            len: 1,
            headers: std::sync::Arc::new(Vec::new()),
        };
        let mut cache = super::DiskHeaderCache::default();
        let path = std::path::PathBuf::from("bob.db");
        let generation = cache.generation();
        assert!(cache.insert_fenced(generation, path.clone(), snapshot()), "a current capture inserts");
        cache.remove(&path);
        assert!(!cache.insert_fenced(generation, path.clone(), snapshot()), "a remove fences earlier captures");
        assert!(
            cache.get(&path, std::time::SystemTime::UNIX_EPOCH, 1).is_none(),
            "the fenced insert leaves the cache without the path"
        );
        let generation = cache.generation();
        assert!(cache.insert_fenced(generation, path.clone(), snapshot()));
        cache.retain_seen(&std::collections::HashSet::new());
        assert!(!cache.insert_fenced(generation, path.clone(), snapshot()), "a shrink fences earlier captures");
        // Eviction past the bound bumps the generation as well.
        let mut cache = super::DiskHeaderCache::default();
        for index in 0..super::MAX_DISK_LISTING_FILES {
            let generation = cache.generation();
            assert!(cache.insert_fenced(generation, std::path::PathBuf::from(format!("u{index}.db")), snapshot()));
        }
        let generation = cache.generation();
        assert!(cache.insert_fenced(generation, std::path::PathBuf::from("overflow.db"), snapshot()));
        assert_ne!(cache.generation(), generation, "the eviction bumps the generation");
        assert!(
            !cache.insert_fenced(generation, std::path::PathBuf::from("late.db"), snapshot()),
            "the eviction fences earlier captures"
        );
    }

    #[tokio::test]
    async fn removed_key_state_fails_closed() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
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
                    data.set_starred("song-2".to_string(), 200);
                    Ok(())
                })
                .await
                .is_err(),
            "unconfigured update must fail"
        );
        assert!(store.flush_user("music:alice").await.is_err(), "unconfigured flush must fail");
        let kept = read_state_db(&user_file(dir.path(), "music:alice"));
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
                    data.set_starred("song-1".to_string(), 100);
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
        write_state_db(&path, &stored);
        let store = test_store(dir.path());
        let loaded = store.snapshot("music:alice").await.expect("snapshot at max version");
        assert_eq!(loaded.version, u64::MAX);
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit past max version");
        let after = store.snapshot("music:alice").await.expect("snapshot after overflow");
        assert_eq!(after.version, 1, "overflow resets version to 1");
        store.flush_user("music:alice").await.expect("flush after overflow");
        let on_disk = read_state_db(&path);
        assert_eq!(on_disk.version, 1, "reset version reaches disk");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let after = store.snapshot("music:alice").await.expect("snapshot after second commit");
        assert_eq!(after.version, 2);
        store.flush_user("music:alice").await.expect("second flush");
        let on_disk = read_state_db(&path);
        assert_eq!(on_disk.version, 2);
        assert_eq!(on_disk.starred.get("song-2"), Some(&200));
    }

    #[tokio::test]
    async fn stale_flush_snapshot_does_not_mark_the_rollover_version_persisted() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        write_state_db(&path, &stored);
        let store = test_store(dir.path());
        let loaded = store.snapshot("music:alice").await.expect("snapshot at max version");
        assert_eq!(loaded.version, u64::MAX);
        // A flush snapshot captured before the rollover, like a
        // debounced flush captures it.
        let entry = store.entry_for("music:alice");
        let stale = FlushSnapshot {
            generation: 0,
            version: u64::MAX,
            upserts: Vec::new(),
            deletes: Vec::new(),
            dirty_keys: std::collections::BTreeSet::default(),
            removed_keys: std::collections::BTreeSet::default(),
        };
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", stale)
            .await
            .expect("stale persist");
        assert_eq!(entry.persisted_marker(), (1, 0), "pre-rollover snapshot must not mark the new version persisted");
        store.flush_user("music:alice").await.expect("flush current state");
        let on_disk = read_state_db(&path);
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
        write_state_db(&path, &stored);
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
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        drop(guard);
        flush.await.expect("flush task").expect("explicit flush persists");
        let memory = store.snapshot("music:alice").await.expect("snapshot after flush");
        let on_disk = read_state_db(&path);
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
                from_web: false,
                player_id: 0,
                started_ms: 1000,
                expires_at_ms: 4_000_000_000_000,
                epoch: store.epoch(&key),
                report_seq: 0,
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
            pending_dir_syncs: std::sync::Arc::new(super::PendingDirSyncs::default()),
            accounts: std::sync::Mutex::new(super::MusicAccounts::default()),
            now_playing: std::sync::Mutex::new(Vec::new()),
            now_playing_reports: std::sync::atomic::AtomicU64::new(0),
            web_reports: std::sync::Mutex::new(std::collections::HashMap::new()),
            web_playbacks: std::sync::Mutex::new(std::collections::HashMap::new()),
            web_claims: std::sync::atomic::AtomicU64::new(0),
            scrobble_hook: std::sync::Mutex::new(None),
            lastfm_pending: std::sync::Mutex::new(std::collections::HashMap::new()),
            shutdown: Some(token.clone()),
            disk_cache: std::sync::Arc::new(std::sync::Mutex::new(super::DiskHeaderCache::default())),
            disk_listing_cache: std::sync::Arc::new(std::sync::Mutex::new(None)),
            disk_listing_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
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
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        assert!(!user_file(dir.path(), "music:alice").exists(), "flush waits behind the delay");
        token.cancel();
        // The write runs on the blocking pool, so wait for it on
        // real time (bounded at ten seconds) instead of counting
        // paused-clock iterations a slow runner outruns. Virtual
        // time advances at most one second in total, half the
        // debounce delay, so only the cancellation branch can
        // satisfy this wait.
        let mut on_disk = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut advanced_ms = 0_u64;
        while std::time::Instant::now() < deadline {
            if let Ok(Some(data)) = super::load_user_db(&user_file(dir.path(), "music:alice")) {
                if data.version == 1 && data.starred.get("song-1") == Some(&100) {
                    on_disk = Some(data);
                    break;
                }
            }
            if advanced_ms < 1000 {
                tokio::time::advance(std::time::Duration::from_millis(1)).await;
                advanced_ms += 1;
            }
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let on_disk = on_disk.expect("token cancel wakes the debounced flush before the delay");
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
                data.set_starred("song-1".to_string(), 100);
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
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await;
        assert!(matches!(stale, Err(UserStateError::Stale)), "old epoch commit rejected: {stale:?}");
        store
            .update_if_epoch("music:alice", second_epoch, |data| {
                data.set_starred("song-3".to_string(), 300);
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
            from_web: false,
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch,
            report_seq: 0,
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
        write_state_db(&username_path, &stored);
        let stored_bytes = std::fs::read(&username_path).expect("stored db");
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
                data.set_starred("song-1".to_string(), 100);
                data.set_listenbrainz_token(Some("lb-secret".to_string()));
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
        assert_eq!(listing[0].username, "alice2", "disk listing shows the current username");
        assert_eq!(listing[0].playlists.len(), 0);
    }

    #[tokio::test]
    async fn recreated_music_id_starts_empty_and_old_file_stays_on_disk() {
        let dir = TempDir::new().expect("temp dir");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("id-1")), ("bob", Some("bob"))]);
        store
            .update("music:id-1", |data| {
                data.set_starred("song-1".to_string(), 100);
                data.set_listenbrainz_token(Some("lb-secret".to_string()));
                data.set_lastfm(Some(super::LastFmSessionData {
                    session_key: "lf-secret".to_string(),
                    username: "lfalice".to_string(),
                }));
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
        write_state_db(&username_path, &stale);
        let stale_bytes = std::fs::read(&username_path).expect("username-keyed file");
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
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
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
                name.starts_with(&format!("{}.db", super::state_stem("music:alice")))
                    || name == format!(".{}.lock", super::state_stem("music:alice"))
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
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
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
        let on_disk = read_state_db(&path);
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
                name.starts_with(&format!("{}.db", super::state_stem("music:alice")))
                    || name == format!(".{}.lock", super::state_stem("music:alice"))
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
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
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
            write_state_db(&path, &data);
        }
        let first = store.disk_snapshots_cached().await;
        let first_names: Vec<&str> = first.iter().map(|listing| listing.username.as_str()).collect();
        assert_eq!(first_names, vec!["alice"], "bob is not configured yet");

        // Bob joins without any removal or rename. The cached
        // listing must not hide his existing file until the TTL.
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        let second = store.disk_snapshots_cached().await;
        let second_names: Vec<&str> = second.iter().map(|listing| listing.username.as_str()).collect();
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
                    order: 0,
                    revision: 0,
                }],
                ..UserStateData::default()
            };
            write_state_db(&path, &data);
            path
        };
        write_file("music:alice", "alice");
        let ghost_path = write_file("ghost", "ghost");
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let listing = store.disk_snapshots().await;
        assert_eq!(listing.len(), 1, "only the configured account lists");
        assert_eq!(listing[0].username, "alice");
        assert_eq!(listing[0].playlists[0].id, "pl-alice");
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
    fn scrobble_batch_limit_rejects_only_over_the_limit() {
        assert_eq!(ensure_scrobble_batch(0), Ok(()));
        assert_eq!(ensure_scrobble_batch(500), Ok(()));
        match ensure_scrobble_batch(501) {
            Err(UserStateError::Limit(message)) => {
                assert_eq!(message, "scrobble batch limit of 500 entries exceeded");
            }
            other => panic!("501 entries must fail with the limit error, got {other:?}"),
        }
    }

    #[test]
    fn recent_plays_batch_sorts_once_and_keeps_playback_pairing() {
        let mut data = UserStateData::default();
        data.record_recent_play("seed", 500);
        data.record_recent_plays(
            &[("b".to_string(), 2000), ("a".to_string(), 1000), ("c".to_string(), 2000)],
            "pb-1",
            true,
        );
        assert_eq!(
            data.recent_plays,
            [("seed".to_string(), 500), ("a".to_string(), 1000), ("b".to_string(), 2000), ("c".to_string(), 2000)]
        );
        assert_eq!(data.recent_play_seqs, vec![0, 2, 1, 3]);
        assert!(data.recorded_playback_in("b", "pb-1"), "the batch play keeps its playback id and web source");
        assert!(!data.recorded_playback_in("seed", "pb-1"), "the seed play carries no playback id");

        let mut capped = UserStateData::default();
        for index in 0..1500_i64 {
            capped.record_recent_play(&format!("track-{index}"), index + 1000);
        }
        capped.record_recent_plays(
            &[("new-1".to_string(), 3000), ("backdated".to_string(), 1), ("new-2".to_string(), 3001)],
            "",
            false,
        );
        assert_eq!(capped.recent_plays.len(), 1500);
        assert_eq!(capped.recent_plays.first(), Some(&("track-2".to_string(), 1002)));
        assert_eq!(capped.recent_plays[1498], ("new-1".to_string(), 3000));
        assert_eq!(capped.recent_plays.last(), Some(&("new-2".to_string(), 3001)));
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
        let stored = UserStateData {
            username: "alice".to_string(),
            version: 3,
            starred: std::collections::HashMap::from([("song-9".to_string(), 900)]),
            ..UserStateData::default()
        };
        write_state_db(&path, &stored);
        let loaded = store.snapshot("music:alice").await.expect("stored state loads");
        assert_eq!(loaded.version, 3);
        assert_eq!(loaded.starred.get("song-9"), Some(&900));
        assert!(loaded.recent_plays.is_empty(), "no recent play records load empty: {:?}", loaded.recent_plays);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn full_state_round_trips_through_flush_and_reload() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 111);
                data.set_starred("song-2".to_string(), 222);
                data.set_rating("album-1".to_string(), 4);
                data.set_rating("song-1".to_string(), 5);
                data.set_play("song-1".to_string(), super::PlayStat { count: 3, last_ms: 900 });
                data.upsert_playlist(super::PlaylistData {
                    id: "pl-b".to_string(),
                    name: "Second".to_string(),
                    comment: Some("note".to_string()),
                    public: true,
                    created_ms: 10,
                    changed_ms: 20,
                    entries: vec!["song-2".to_string(), "song-1".to_string()],
                    source_url: Some("https://example.test/pl".to_string()),
                    order: 0,
                    revision: 0,
                });
                data.upsert_playlist(super::PlaylistData {
                    id: "pl-a".to_string(),
                    name: "First".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 5,
                    changed_ms: 6,
                    entries: Vec::new(),
                    source_url: None,
                    order: 1,
                    revision: 0,
                });
                let mut queue = data.play_queue.clone();
                queue.push_entry("song-1");
                queue.push_entry("song-2");
                queue.push_entry("song-9");
                queue.set_current_entry(2, 1234).expect("seed current entry");
                queue.changed_ms = 777;
                queue.changed_by = "webui".to_string();
                queue.revision = 7;
                data.replace_queue(queue);
                data.set_bookmark(
                    "song-1".to_string(),
                    super::BookmarkData {
                        position_ms: 42,
                        comment: "chorus".to_string(),
                        created_ms: 100,
                        changed_ms: 200,
                    },
                );
                data.set_listenbrainz_token(Some("lb-token".to_string()));
                data.set_lastfm(Some(super::LastFmSessionData {
                    session_key: "lf-key".to_string(),
                    username: "lfalice".to_string(),
                }));
                data.lastfm_auth_attempt = 17;
                data.record_recent_play("song-2", 500);
                data.record_recent_play("song-1", 500);
                data.record_recent_play("song-9", 900);
                Ok(())
            })
            .await
            .expect("commit full state");
        store.flush_user("music:alice").await.expect("flush full state");

        let fresh = test_store(dir.path());
        let loaded = fresh.snapshot("music:alice").await.expect("reload full state");
        assert_eq!(loaded.username, "alice");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.starred.len(), 2);
        assert_eq!(loaded.starred.get("song-1"), Some(&111));
        assert_eq!(loaded.starred.get("song-2"), Some(&222));
        assert_eq!(loaded.ratings.len(), 2);
        assert_eq!(loaded.ratings.get("album-1"), Some(&4));
        assert_eq!(loaded.ratings.get("song-1"), Some(&5));
        assert_eq!(loaded.plays.get("song-1"), Some(&super::PlayStat { count: 3, last_ms: 900 }));
        assert_eq!(loaded.playlists.len(), 2);
        assert_eq!(loaded.playlists[0].id, "pl-b", "playlist order survives the reload");
        assert_eq!(loaded.playlists[0].comment.as_deref(), Some("note"));
        assert_eq!(loaded.playlists[0].entries, ["song-2", "song-1"]);
        assert_eq!(loaded.playlists[0].source_url.as_deref(), Some("https://example.test/pl"));
        assert_eq!(loaded.playlists[1].id, "pl-a");
        assert_eq!(loaded.playlists[1].comment, None);
        assert_eq!(
            loaded
                .play_queue
                .entries
                .iter()
                .map(|entry| (entry.order, entry.entry_id, entry.track_id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (super::QUEUE_ORDER_STEP, 1, "song-1"),
                (2 * super::QUEUE_ORDER_STEP, 2, "song-2"),
                (3 * super::QUEUE_ORDER_STEP, 3, "song-9"),
            ]
        );
        assert_eq!(loaded.play_queue.current_entry_id, Some(2));
        assert_eq!(loaded.play_queue.position_ms, 1234);
        assert_eq!(loaded.play_queue.changed_ms, 777);
        assert_eq!(loaded.play_queue.changed_by, "webui");
        assert_eq!(loaded.play_queue.next_entry_id, 4);
        assert_eq!(loaded.play_queue.revision, 7);
        assert_eq!(loaded.bookmarks.get("song-1").map(|bookmark| bookmark.position_ms), Some(42));
        assert_eq!(loaded.bookmarks.get("song-1").map(|bookmark| bookmark.comment.as_str()), Some("chorus"));
        assert_eq!(loaded.listenbrainz_token.as_deref(), Some("lb-token"));
        assert_eq!(loaded.lastfm.as_ref().map(|lastfm| lastfm.username.as_str()), Some("lfalice"));
        assert_eq!(loaded.lastfm.as_ref().map(|lastfm| lastfm.session_key.as_str()), Some("lf-key"));
        assert_eq!(loaded.lastfm_auth_attempt, 17);
        assert_eq!(
            loaded.recent_plays,
            [("song-2".to_string(), 500), ("song-1".to_string(), 500), ("song-9".to_string(), 900)],
            "plays in one millisecond keep their order"
        );
    }

    /// Backdates the last access of one entry so the idle sweep
    /// reads it as idle without waiting out the bound.
    fn backdate_access(entry: &super::UserEntry, idle_secs: u64) {
        let mut access = super::lock(&entry.last_access);
        *access -= std::time::Duration::from_secs(idle_secs);
    }

    #[tokio::test]
    async fn idle_unload_after_five_minutes_and_reload_gives_identical_data() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.username = "alice".to_string();
                data.set_starred("song-1".to_string(), 100);
                data.set_rating("song-2".to_string(), 4);
                data.record_play("song-1", 1000);
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(super::PlaylistData {
                    id: "pl-1".to_string(),
                    name: "Mix".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec!["song-1".to_string(), "song-2".to_string()],
                    source_url: None,
                    order,
                    revision: 1,
                });
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let before = store.snapshot("music:alice").await.expect("snapshot");
        assert!(store.is_loaded("music:alice"));
        store.unload_idle_entries().await;
        assert!(store.is_loaded("music:alice"), "a fresh state stays loaded");
        let entry = store.entry_for("music:alice");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:alice"), "the idle state unloads");
        let after = store.snapshot("music:alice").await.expect("reload");
        assert_eq!(after, before, "the reloaded state matches the unloaded one");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_sweep_task_unloads_after_five_minutes() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let mut alice = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
        alice.starred.insert("song-1".to_string(), 100);
        write_state_db(&path, &alice);
        store.snapshot("music:alice").await.expect("load");
        assert!(store.is_loaded("music:alice"));
        store.spawn_idle_sweep();
        // Let the sweep task register its timer before the clock
        // moves, or the interval would start from the advanced time.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_secs(300)).await;
        for _ in 0..500 {
            if !store.is_loaded("music:alice") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!store.is_loaded("music:alice"), "the sweep task unloaded the idle state");
        let after = store.snapshot("music:alice").await.expect("reload");
        assert_eq!(after.starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn dirty_entry_flushes_before_unload() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:alice"), "the idle state unloads");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.version, 1);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the unload flushed the dirty record");
    }

    #[tokio::test]
    async fn write_racing_unload_is_not_lost() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("seed commit");
        store.flush_user("music:alice").await.expect("seed flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 100);
                Ok(())
            })
            .await
            .expect("dirty commit");
        // Park the unload inside its flush write, with the write
        // gate held by the blocking write. A writer committing
        // meanwhile touches access, so the drop recheck keeps the
        // state loaded and the racing write survives.
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::DuringAtomicWrite);
        let _release = HoldReleaseGuard(Arc::clone(&hold));
        let entry = store.entry_for("music:alice");
        backdate_access(&entry, 301);
        let unload_store = Arc::clone(&store);
        let unload = tokio::spawn(async move { unload_store.unload_idle_entries().await });
        for _ in 0..1000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the unload flush parked inside its write");
        store
            .update("music:alice", |data| {
                data.set_starred("song-3".to_string(), 300);
                Ok(())
            })
            .await
            .expect("racing write commits");
        hold.release();
        unload.await.expect("unload task");
        assert!(store.is_loaded("music:alice"), "the racing write refreshed access, so the state stays loaded");
        let data = store.snapshot("music:alice").await.expect("snapshot");
        assert_eq!(data.starred.get("song-1"), Some(&100));
        assert_eq!(data.starred.get("song-2"), Some(&100));
        assert_eq!(data.starred.get("song-3"), Some(&300), "the racing write is not lost");
        store.flush_user("music:alice").await.expect("flush");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.starred.get("song-3"), Some(&300), "the racing write reaches disk");
    }

    #[tokio::test]
    async fn stale_writer_after_unload_is_fenced() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("seed commit");
        store.flush_user("music:alice").await.expect("seed flush");
        let epoch = store.epoch("music:alice");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeCommit);
        let _release = HoldReleaseGuard(Arc::clone(&hold));
        let writer_store = Arc::clone(&store);
        let writer = tokio::spawn(async move {
            writer_store
                .update_if_epoch("music:alice", epoch, |data| {
                    data.set_starred("song-2".to_string(), 200);
                    Ok(())
                })
                .await
        });
        for _ in 0..1000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the writer parked before its commit");
        let entry = store.entry_for("music:alice");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:alice"), "the idle state unloads under the parked writer");
        hold.release();
        let result = writer.await.expect("writer task");
        assert!(matches!(result, Err(UserStateError::Stale)), "the stale writer fences: {result:?}");
        let after = store.snapshot("music:alice").await.expect("reload");
        assert_eq!(after.starred.get("song-1"), Some(&100));
        assert_eq!(after.starred.get("song-2"), None, "the fenced write never lands");
        assert_eq!(after.starred.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn debounced_flush_waiting_on_the_capture_lock_never_captures_an_unloaded_state() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("seed commit");
        store.flush_user("music:alice").await.expect("seed flush");
        let entry = store.entry_for("music:alice");
        // Hold the capture lock so the debounced flush reaches its
        // recheck only after the unload drop simulated below.
        let capture_hold = entry.capture_lock.lock().await;
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("dirty commit");
        // Let the debounced flush register its timer before the
        // clock moves, then let it wake and queue on the hold.
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        // A cancelled flush left the baseline unknown and the
        // unload drop cleared the loaded copy while the debounced
        // flush waited on the capture lock.
        entry.mark_baseline_unknown();
        entry.loaded.store(false, std::sync::atomic::Ordering::SeqCst);
        *super::lock(&entry.data) = UserStateData::default();
        drop(capture_hold);
        // FIFO: taking the capture lock again proves the waiting
        // flush ran to its end (skip or persist) before the read.
        let _settle = entry.capture_lock.lock().await;
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.version, 1);
        assert_eq!(
            on_disk.starred.get("song-1"),
            Some(&100),
            "the waiting flush never captures the dropped copy over the disk state"
        );
    }

    #[tokio::test]
    async fn reload_after_the_file_vanished_persists_the_next_commits() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for index in 1..=5_u64 {
            store
                .update("music:alice", |data| {
                    data.set_starred(format!("song-{index}"), 100);
                    Ok(())
                })
                .await
                .expect("commit");
            store.flush_user("music:alice").await.expect("flush");
        }
        let entry = store.entry_for("music:alice");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:alice"), "the idle state unloads");
        // The file vanishes outside the store, sidecars included.
        let path = user_file(dir.path(), "music:alice");
        let stem = path.file_stem().expect("stem").to_string_lossy().into_owned();
        for sidecar in std::fs::read_dir(path.parent().expect("parent")).expect("users dir") {
            let sidecar = sidecar.expect("dir entry");
            if sidecar.file_name().to_string_lossy().starts_with(&stem) {
                std::fs::remove_file(sidecar.path()).expect("state file removed");
            }
        }
        for index in 6..=10_u64 {
            store
                .update("music:alice", |data| {
                    data.set_starred(format!("song-{index}"), 100);
                    Ok(())
                })
                .await
                .expect("commit after vanish");
            store.flush_user("music:alice").await.expect("flush after vanish");
        }
        let on_disk = read_state_db(&path);
        assert_eq!(on_disk.version, 5);
        assert_eq!(on_disk.starred.len(), 5, "every commit after the vanish reaches disk: {:?}", on_disk.starred);
        for index in 6..=10_u64 {
            assert_eq!(on_disk.starred.get(&format!("song-{index}")), Some(&100));
        }
    }

    #[tokio::test]
    async fn listing_after_unload_includes_the_unloaded_user() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:bob", |data| {
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(super::PlaylistData {
                    id: "pl-bob".to_string(),
                    name: "BobPublic".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec!["song-1".to_string()],
                    source_url: None,
                    order,
                    revision: 1,
                });
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:bob").await.expect("flush");
        // Prime the listing cache while bob is loaded: a loaded
        // owner stays out of the disk listing.
        let primed = store.disk_snapshots_cached().await;
        assert!(primed.iter().all(|listing| listing.username != "bob"), "loaded bob stays out: {primed:?}");
        let entry = store.entry_for("music:bob");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:bob"), "bob unloads");
        let listing = store.disk_snapshots_cached().await;
        let bob = listing.iter().find(|listing| listing.username == "bob").expect("bob lists after unload");
        assert_eq!(bob.playlists.len(), 1);
        assert_eq!(bob.playlists[0].id, "pl-bob");
        assert!(bob.playlists[0].public);
    }

    #[tokio::test]
    async fn flush_all_skips_unloaded_users_and_retries_only_their_pending_sync() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for (key, song) in [("music:alice", "song-1"), ("music:bob", "song-2")] {
            store
                .update(key, |data| {
                    data.set_starred(song.to_string(), 100);
                    Ok(())
                })
                .await
                .expect("commit");
            store.flush_user(key).await.expect("flush");
        }
        let entry = store.entry_for("music:bob");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:bob"), "bob unloads");
        let bob_path = user_file(dir.path(), "music:bob");
        store.pending_dir_syncs.mark_pending(&bob_path);
        store.flush_all().await;
        assert!(!store.is_loaded("music:bob"), "the shutdown flush does not load bob");
        assert!(!store.pending_dir_syncs.is_pending(&bob_path), "the pending sync retries without loading");
        assert_eq!(read_state_db(&bob_path).starred.get("song-2"), Some(&100));
    }

    #[tokio::test]
    async fn idle_unload_never_unloads_with_a_pending_directory_sync() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        assert!(entry.baseline_is_unknown(), "the sync failure leaves the baseline unknown");
        // The reconciled flush clears the baseline and the dirty
        // keys, then fails the chain sync retry: only the pending
        // sync obligation remains.
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the retry failure surfaces: {failed:?}");
        assert!(!entry.baseline_is_unknown(), "the reconciled flush clears the unknown baseline");
        let path = user_file(dir.path(), "music:alice");
        assert!(store.pending_dir_syncs.is_pending(&path), "the chain sync stays pending");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(store.is_loaded("music:alice"), "a pending directory sync keeps the state loaded");
        entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:alice"), "the cleared sync lets the state unload");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the unload flush cleared the pending sync");
    }

    #[tokio::test]
    async fn flush_of_unloaded_entry_with_pending_sync_returns_the_retry_error() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:bob", |data| {
                data.set_starred("song-2".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:bob").await.expect("flush");
        let entry = store.entry_for("music:bob");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:bob"), "bob unloads");
        let path = user_file(dir.path(), "music:bob");
        store.pending_dir_syncs.mark_pending(&path);
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:bob").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the pending sync failure surfaces: {failed:?}");
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed retry keeps the sync pending");
        assert!(!store.is_loaded("music:bob"), "the flush does not load the unloaded state");
        entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush_user("music:bob").await.expect("the cleared retry flushes");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the retry clears the pending sync");
        assert!(!store.is_loaded("music:bob"), "the flush stays unloaded");
    }

    #[tokio::test]
    async fn unload_reload_flush_creates_no_file_for_a_read_only_user() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "music:alice");
        store.snapshot("music:alice").await.expect("load without a database");
        assert!(!path.exists(), "the load creates no file");
        let entry = store.entry_for("music:alice");
        backdate_access(&entry, 301);
        store.unload_idle_entries().await;
        assert!(!store.is_loaded("music:alice"), "the idle state unloads");
        store.snapshot("music:alice").await.expect("reload without a database");
        store.flush_user("music:alice").await.expect("flush after reload");
        assert!(!path.exists(), "the flush of an empty reloaded state creates no file");
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush after commit");
        assert!(path.exists(), "the first real commit creates the file");
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn idle_sweep_prunes_empty_web_evidence_shells() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        super::lock(&store.web_reports).insert("music:alice".to_string(), std::collections::VecDeque::new());
        super::lock(&store.web_reports)
            .insert("music:bob".to_string(), std::collections::VecDeque::from([std::time::Instant::now()]));
        super::lock(&store.web_playbacks).insert("music:alice".to_string(), Vec::new());
        super::lock(&store.web_playbacks).insert("music:bob".to_string(), Vec::new());
        store.unload_idle_entries().await;
        assert!(!super::lock(&store.web_reports).contains_key("music:alice"), "empty report deque prunes");
        assert!(super::lock(&store.web_reports).contains_key("music:bob"), "a live report deque stays");
        assert!(!super::lock(&store.web_playbacks).contains_key("music:alice"), "empty playback vec prunes");
        assert!(!super::lock(&store.web_playbacks).contains_key("music:bob"), "empty playback vec prunes");
    }

    #[tokio::test]
    async fn playlist_edit_writes_only_the_touched_entry_records_and_header() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(super::PlaylistData {
                    id: "pl-1".to_string(),
                    name: "Mix".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec!["a".to_string(), "b".to_string(), "c".to_string(), "d".to_string()],
                    source_url: None,
                    order,
                    revision: 1,
                });
                Ok(())
            })
            .await
            .expect("seed commit");
        store.flush_user("music:alice").await.expect("seed flush");
        let entry = store.entry_for("music:alice");
        store
            .update("music:alice", |data| {
                let playlist = data.playlists.iter_mut().find(|playlist| playlist.id == "pl-1").expect("playlist");
                playlist.entries[1] = "x".to_string();
                playlist.changed_ms = 2;
                playlist.bump_revision();
                data.touch_playlist("pl-1");
                Ok(())
            })
            .await
            .expect("edit commit");
        let snapshot = entry.capture("alice");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST), 1, "the header is rewritten");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST_ENTRY), 1, "only the touched entry writes");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_META), 1);
        assert_eq!(snapshot.upserts.len(), 3);
        assert_eq!(snapshot.deletes.len(), 0);
        let header = snapshot
            .upserts
            .iter()
            .find(|(key, _)| key.0 == super::KIND_PLAYLIST)
            .map(|(_, record)| record)
            .expect("header upsert");
        match header {
            super::StateRecord::Playlist(stored) => assert_eq!(stored.entry_count, 4),
            other => panic!("expected a header record, got {other:?}"),
        }
        match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
            .await
            .expect("persist")
        {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(upserts, 3);
                assert_eq!(deletes, 0);
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        store
            .update("music:alice", |data| {
                let playlist = data.playlists.iter_mut().find(|playlist| playlist.id == "pl-1").expect("playlist");
                playlist.entries.pop();
                playlist.bump_revision();
                data.touch_playlist("pl-1");
                Ok(())
            })
            .await
            .expect("tail edit commit");
        let snapshot = entry.capture("alice");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST_ENTRY), 0, "no entry writes on a tail pop");
        assert_eq!(count_delete_kind(&snapshot.deletes, super::KIND_PLAYLIST_ENTRY), 1, "the tail entry deletes");
        assert_eq!(snapshot.deletes.len(), 1);
        match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
            .await
            .expect("persist")
        {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(upserts, 2, "header and meta");
                assert_eq!(deletes, 1);
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        let fresh = test_store(dir.path());
        let loaded = fresh.snapshot("music:alice").await.expect("reload");
        assert_eq!(loaded.playlists.len(), 1);
        assert_eq!(loaded.playlists[0].entries, ["a".to_string(), "x".to_string(), "c".to_string()]);
    }

    #[tokio::test]
    async fn header_listing_of_unloaded_user_reads_no_entry_records() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let path = user_file(dir.path(), "music:bob");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let bob = UserStateData {
            username: "bob".to_string(),
            version: 1,
            playlists: vec![super::PlaylistData {
                id: "pl-bob".to_string(),
                name: "BobList".to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 1,
                entries: vec!["song-1".to_string(), "song-2".to_string()],
                source_url: None,
                order: 0,
                revision: 1,
            }],
            ..UserStateData::default()
        };
        write_state_db(&path, &bob);
        // Remove every entry record: the listing must still answer
        // the header with its stored count, which only the header
        // record carries.
        {
            let mut tree =
                tuliprox_repository::BPlusTreeUpdate::<super::StateKey, super::StateRecord>::try_new_with_backoff(
                    &path,
                )
                .expect("open state db");
            let deletes = [super::playlist_entry_key("pl-bob", 0), super::playlist_entry_key("pl-bob", 1)];
            let refs: Vec<&super::StateKey> = deletes.iter().collect();
            tree.delete_batch(&refs).expect("delete entry records");
            tree.commit().expect("commit deletes");
        }
        bump_mtime(&path);
        let listing = store.disk_snapshots().await;
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].username, "bob");
        assert_eq!(listing[0].playlists.len(), 1);
        assert_eq!(listing[0].playlists[0].id, "pl-bob");
        assert_eq!(listing[0].playlists[0].entry_count, 2, "the count comes from the header record alone");
        assert!(!store.is_loaded("music:bob"), "the listing loads no state");
    }

    #[tokio::test]
    async fn disk_listing_lru_drops_the_oldest_file_at_257() {
        let dir = TempDir::new().expect("temp dir");
        let names: Vec<String> = (0..257).map(|index| format!("user-{index}")).collect();
        let accounts: Vec<(&str, Option<&str>)> =
            names.iter().map(|name| (name.as_str(), Some(name.as_str()))).collect();
        let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
        store.seed_accounts_for_test(&accounts);
        for name in &names {
            let path = user_file_for_key(dir.path(), &format!("music:{name}"));
            std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
            let data = UserStateData { username: name.clone(), version: 1, ..UserStateData::default() };
            write_state_db(&path, &data);
        }
        let first = store.disk_snapshots().await;
        assert_eq!(first.len(), 257);
        assert_eq!(store.disk_read_count(), 257);
        assert_eq!(super::lock(&store.disk_cache).by_path.len(), 256, "the listing cache holds at most 256 files");
        let second = store.disk_snapshots().await;
        assert_eq!(second.len(), 257);
        assert_eq!(store.disk_read_count(), 258, "only the evicted file reads again");
    }

    /// Counts the records of one kind in a diff batch.
    fn count_kind(records: &[(super::StateKey, super::StateRecord)], kind: u8) -> usize {
        records.iter().filter(|((record_kind, _), _)| *record_kind == kind).count()
    }

    /// Counts the deletes of one kind in a diff batch.
    fn count_delete_kind(deletes: &[super::StateKey], kind: u8) -> usize {
        deletes.iter().filter(|(record_kind, _)| *record_kind == kind).count()
    }

    /// Flushes the captured entry state through the internal
    /// persist seam and returns its outcome.
    async fn persist_current(store: &SubsonicUserState, key: &str, username: &str) -> PersistOutcome {
        let entry = store.entry_for(key);
        let snapshot = entry.capture(username);
        persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, key, username, snapshot)
            .await
            .expect("persist")
    }

    #[tokio::test]
    async fn single_star_change_after_flush_writes_star_and_meta() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        let entry = store.entry_for("music:alice");

        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("star commit");
        let snapshot = entry.capture("alice");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_STAR), 1, "only the new star record is written");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_META), 1, "the meta record carries the new version");
        assert_eq!(snapshot.deletes.len(), 0, "nothing is deleted");
        match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
            .await
            .expect("persist")
        {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(upserts, 2, "the star and meta records are written");
                assert_eq!(deletes, 0);
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.version, 2, "the flushed version reaches disk");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        assert_eq!(on_disk.starred.get("song-2"), Some(&200));
    }

    #[tokio::test]
    async fn playlist_removal_and_unstar_delete_one_record_each() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                data.set_starred("song-2".to_string(), 200);
                for id in ["pl-1", "pl-2"] {
                    let order = data.next_playlist_order;
                    data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                    data.upsert_playlist(super::PlaylistData {
                        id: id.to_string(),
                        name: id.to_string(),
                        comment: None,
                        public: false,
                        created_ms: 1,
                        changed_ms: 1,
                        entries: Vec::new(),
                        source_url: None,
                        order,
                        revision: 0,
                    });
                }
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");

        store
            .update("music:alice", |data| {
                data.remove_playlist("pl-2");
                Ok(())
            })
            .await
            .expect("playlist removal commit");
        match persist_current(&store, "music:alice", "alice").await {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(deletes, 1, "only the removed playlist record is deleted");
                assert_eq!(upserts, 1, "only the meta record is written");
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }

        store
            .update("music:alice", |data| {
                data.remove_starred("song-1");
                Ok(())
            })
            .await
            .expect("unstar commit");
        match persist_current(&store, "music:alice", "alice").await {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(deletes, 1, "only the unstarred record is deleted");
                assert_eq!(upserts, 1, "only the meta record is written");
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.playlists.len(), 1);
        assert_eq!(on_disk.playlists[0].id, "pl-1");
        assert!(!on_disk.starred.contains_key("song-1"));
        assert_eq!(on_disk.starred.get("song-2"), Some(&200));
    }

    #[tokio::test]
    async fn playlist_removal_of_first_of_three_deletes_one_record() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                for id in ["pl-1", "pl-2", "pl-3"] {
                    let order = data.next_playlist_order;
                    data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                    data.upsert_playlist(super::PlaylistData {
                        id: id.to_string(),
                        name: id.to_string(),
                        comment: None,
                        public: false,
                        created_ms: 1,
                        changed_ms: 1,
                        entries: vec!["song-1".to_string(), "song-2".to_string()],
                        source_url: None,
                        order,
                        revision: 0,
                    });
                }
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let entry = store.entry_for("music:alice");

        store
            .update("music:alice", |data| {
                data.remove_playlist("pl-1");
                Ok(())
            })
            .await
            .expect("removal commit");
        let snapshot = entry.capture("alice");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST), 0, "surviving playlists keep their records");
        assert_eq!(
            count_delete_kind(&snapshot.deletes, super::KIND_PLAYLIST),
            1,
            "only the removed playlist record is deleted"
        );
        match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
            .await
            .expect("persist")
        {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(upserts, 1, "only the meta record is written");
                assert_eq!(deletes, 3, "the header plus its two entry records are deleted");
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        let fresh = test_store(dir.path());
        let loaded = fresh.snapshot("music:alice").await.expect("reload");
        let ids: Vec<&str> = loaded.playlists.iter().map(|playlist| playlist.id.as_str()).collect();
        assert_eq!(ids, ["pl-2", "pl-3"]);
        assert_eq!(loaded.playlists[0].entries, ["song-1", "song-2"]);
    }

    #[tokio::test]
    async fn recent_play_at_cap_writes_one_upsert_and_one_delete() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                for index in 0..1500_i64 {
                    data.record_recent_play(&format!("track-{index}"), index + 1000);
                }
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let entry = store.entry_for("music:alice");

        store
            .update("music:alice", |data| {
                data.record_recent_play("track-new", 3000);
                Ok(())
            })
            .await
            .expect("play commit");
        let snapshot = entry.capture("alice");
        assert_eq!(count_kind(&snapshot.upserts, super::KIND_RECENT_PLAY), 1, "only the new play record is written");
        assert_eq!(
            count_delete_kind(&snapshot.deletes, super::KIND_RECENT_PLAY),
            1,
            "only the oldest play record is deleted"
        );
        match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
            .await
            .expect("persist")
        {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(upserts, 2, "the meta record and the new play record are written");
                assert_eq!(deletes, 1);
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        let fresh = test_store(dir.path());
        let loaded = fresh.snapshot("music:alice").await.expect("reload");
        assert_eq!(loaded.recent_plays.len(), 1500);
        assert_eq!(loaded.recent_plays.first(), Some(&("track-1".to_string(), 1001)));
        assert_eq!(loaded.recent_plays.last(), Some(&("track-new".to_string(), 3000)));
    }

    #[tokio::test]
    async fn uncommitted_wal_recovers_on_load() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let path = user_file(dir.path(), "music:alice");
        tuliprox_btree::test_support::leave_committed_test_wal(&path).expect("leave wal");
        assert!(tuliprox_repository::wal_path(&path).exists(), "the wal is pending before the load");

        let fresh = test_store(dir.path());
        let loaded = fresh.snapshot("music:alice").await.expect("load recovers the wal");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.starred.get("song-1"), Some(&100));
        assert!(!tuliprox_repository::wal_path(&path).exists(), "recovery consumes the wal");
    }

    #[tokio::test]
    async fn delete_state_removes_db_wal_and_sidecar_files() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for key in ["music:alice", "music:bob"] {
            store
                .update(key, |data| {
                    data.set_starred("song-1".to_string(), 100);
                    Ok(())
                })
                .await
                .expect("commit");
            store.flush_user(key).await.expect("flush");
        }
        let path = user_file(dir.path(), "music:alice");
        let wal = tuliprox_repository::wal_path(&path);
        let wal_tmp = tuliprox_repository::wal_temporary_path(&path);
        let index = tuliprox_repository::get_file_path_for_db_index(&path);
        let lock = tuliprox_repository::sidecar_lock_path(&path);
        for sidecar in [&wal, &wal_tmp, &index] {
            std::fs::write(sidecar, b"sidecar").expect("sidecar file");
        }
        let _ = std::fs::File::create(&lock).expect("lock file");
        assert!(lock.exists(), "the lock sidecar is there before the delete");

        store.delete_state_for_key("music:alice").await;

        assert!(!path.exists(), "the database file is gone");
        assert!(!wal.exists(), "the wal file is gone");
        assert!(!wal_tmp.exists(), "the wal temp file is gone");
        assert!(!index.exists(), "the index sidecar is gone");
        assert!(!lock.exists(), "the lock sidecar is gone");
        assert!(user_file(dir.path(), "music:bob").exists(), "the other user file stays");
    }

    #[tokio::test]
    async fn legacy_json_state_file_is_ignored() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let legacy =
            dir.path().join("subsonic").join("users").join(format!("{}.json", super::state_stem("music:alice")));
        std::fs::create_dir_all(legacy.parent().expect("parent")).expect("users dir");
        let stored = UserStateData {
            username: "alice".to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            ..UserStateData::default()
        };
        std::fs::write(&legacy, serde_json::to_vec(&stored).expect("legacy json")).expect("legacy file");
        let loaded = store.snapshot("music:alice").await.expect("loads empty beside the legacy file");
        assert_eq!(loaded.version, 0);
        assert!(loaded.starred.is_empty(), "the legacy JSON state is not read");
        assert!(legacy.exists(), "the legacy file stays on disk");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn io_error_on_load_keeps_entry_unloaded_and_db_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let path = user_file(dir.path(), "music:alice");
        let saved_mode = std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
        if std::fs::File::open(&path).is_ok() {
            // Permission bits do not block this process (root): the
            // case cannot be exercised, so restore and stop.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(saved_mode)).expect("restore mode");
            return;
        }
        let fresh = test_store(dir.path());
        let result = fresh.snapshot("music:alice").await;
        assert!(matches!(result, Err(UserStateError::Io(_))), "an io error surfaces as Io: {result:?}");
        assert!(path.exists(), "the database stays in place");
        let mut siblings: Vec<String> = Vec::new();
        let listing = std::fs::read_dir(path.parent().expect("parent")).expect("users dir listing");
        for entry in listing {
            siblings.push(entry.expect("listing entry").file_name().to_string_lossy().into_owned());
        }
        assert!(
            !siblings.iter().any(|name| name.contains(".corrupt-")),
            "no quarantine file was created: {siblings:?}"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(saved_mode)).expect("restore mode");
        let loaded = fresh.snapshot("music:alice").await.expect("the next call retries and loads");
        assert_eq!(loaded.starred.get("song-1"), Some(&100));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn users_dir_and_db_are_owner_only_after_first_flush() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let users_dir = dir.path().join("subsonic").join("users");
        assert_eq!(
            std::fs::metadata(&users_dir).expect("users dir metadata").permissions().mode() & 0o777,
            0o700,
            "the users directory is owner-only"
        );
        assert_eq!(
            std::fs::metadata(user_file(dir.path(), "music:alice")).expect("db metadata").permissions().mode() & 0o777,
            0o600,
            "the database file is owner-only"
        );
    }

    #[tokio::test]
    async fn ambiguous_commit_error_reloads_baseline_before_next_diff() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");

        let entry = store.entry_for("music:alice");
        entry.test_fail_after_write.store(true, std::sync::atomic::Ordering::SeqCst);
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the injected error surfaces: {failed:?}");
        assert_eq!(
            read_state_db(&user_file(dir.path(), "music:alice")).starred.get("song-1"),
            Some(&200),
            "the batch landed on disk despite the error"
        );

        // Reverting to the pre-error value must still reach the disk:
        // the next diff runs against the reloaded baseline, not the
        // snapshot from before the ambiguous write.
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("revert commit");
        store.flush_user("music:alice").await.expect("flush after revert");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        assert_eq!(on_disk.version, 3);
    }

    #[tokio::test]
    async fn invalid_wal_fails_as_io_and_keeps_the_main_database() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        store.flush_user("music:alice").await.expect("flush");
        let db_bytes = std::fs::read(&path).expect("db bytes");
        std::fs::write(tuliprox_repository::wal_path(&path), vec![0xff_u8; 128]).expect("wal written");

        let fresh = test_store(dir.path());
        let failed = fresh.snapshot("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "wal failure is Io: {failed:?}");
        assert_eq!(std::fs::read(&path).expect("db still there"), db_bytes, "main database untouched");
        let siblings: Vec<String> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("users dir")
            .filter_map(std::result::Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!siblings.iter().any(|name| name.contains(".corrupt-")), "no quarantine file: {siblings:?}");

        std::fs::remove_file(tuliprox_repository::wal_path(&path)).expect("wal removed");
        let loaded = fresh.snapshot("music:alice").await.expect("retry after wal removal");
        assert_eq!(loaded.starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn rollover_reload_does_not_mark_the_unwritten_version_persisted() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let stored = UserStateData { username: "alice".to_string(), version: u64::MAX, ..UserStateData::default() };
        write_state_db(&path, &stored);
        let store = test_store(dir.path());
        assert_eq!(store.snapshot("music:alice").await.expect("snapshot at max").version, u64::MAX);
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("rollover commit");
        let entry = store.entry_for("music:alice");
        assert_eq!(entry.persisted_marker(), (1, 0), "rollover reset the marker");

        // The first flush of the new generation fails before its
        // batch lands: a directory takes the database place, so the
        // disk still holds the pre-rollover version u64::MAX.
        let held = PathBuf::from(format!("{}-held", path.display()));
        std::fs::rename(&path, &held).expect("db held aside");
        std::fs::create_dir(&path).expect("directory in place of db");
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "blocked flush is Io: {failed:?}");
        std::fs::remove_dir(&path).expect("directory removed");
        std::fs::rename(&held, &path).expect("db restored");

        store.flush_user("music:alice").await.expect("flush after restore");
        let on_disk = read_state_db(&path);
        assert_eq!(on_disk.version, 1, "the new generation version reaches disk");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the rollover edit reaches disk");
        assert_eq!(entry.persisted_marker(), (1, 1));
    }

    #[tokio::test]
    async fn wal_without_main_database_fails_as_io_instead_of_loading_empty() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(tuliprox_repository::wal_path(&path), vec![0xff_u8; 128]).expect("wal written");
        let store = test_store(dir.path());
        let failed = store.snapshot("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "wal-only state is Io: {failed:?}");
        assert!(!path.exists(), "no empty database is created over the pending wal");
        assert!(!store.is_loaded("music:alice"), "entry stays unloaded after wal-only failure");
        std::fs::remove_file(tuliprox_repository::wal_path(&path)).expect("wal removed");
        let loaded = store.snapshot("music:alice").await.expect("retry after wal removal");
        assert_eq!(loaded.version, 0);
        assert!(loaded.starred.is_empty());
    }

    #[tokio::test]
    async fn temporary_wal_without_main_database_loads_empty() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(tuliprox_repository::wal_temporary_path(&path), vec![0xff_u8; 128]).expect("temp wal written");
        let store = test_store(dir.path());
        let loaded = store.snapshot("music:alice").await.expect("temp-only wal loads empty");
        assert_eq!(loaded.version, 0);
        assert!(!tuliprox_repository::wal_temporary_path(&path).exists(), "recovery consumes the temp wal");
    }

    #[tokio::test]
    async fn position_save_writes_only_the_meta_record_without_state_records() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                let mut queue = data.play_queue.clone();
                queue.push_entry("song-1");
                queue.push_entry("song-2");
                queue.set_current_entry(1, 0).expect("seed current entry");
                data.replace_queue(queue);
                Ok(())
            })
            .await
            .expect("seed commit");
        store.flush_user("music:alice").await.expect("seed flush");
        super::reset_state_records_calls_for_test();

        store
            .update("music:alice", |data| data.set_queue_position(1, 42_000, 5_000, "webui"))
            .await
            .expect("position commit");
        let entry = store.entry_for("music:alice");
        let snapshot = entry.capture("alice");
        assert_eq!(snapshot.upserts.len(), 1, "only the meta record is written: {:?}", snapshot.upserts);
        assert_eq!(snapshot.upserts[0].0, (super::KIND_META, String::new()));
        assert_eq!(snapshot.deletes.len(), 0, "nothing is deleted");
        match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
            .await
            .expect("persist")
        {
            PersistOutcome::Written { upserts, deletes } => {
                assert_eq!(upserts, 1);
                assert_eq!(deletes, 0);
            }
            outcome => panic!("expected a written flush, got {outcome:?}"),
        }
        assert_eq!(super::state_records_calls_for_test(), 0, "the normal flush path builds no whole-state records");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.version, 2);
        assert_eq!(on_disk.play_queue.position_ms, 42_000);
        assert_eq!(on_disk.play_queue.current_entry_id, Some(1));
        assert_eq!(on_disk.play_queue.entries.len(), 2, "queue entries stay stored");
        assert_eq!(on_disk.starred.get("song-1"), Some(&100), "seeded star stays stored");
    }

    #[test]
    fn now_playing_superseded_report_is_not_current() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let entry = |track: &str, epoch: u64, from_web: bool| NowPlayingEntry {
            key: "music:alice".to_string(),
            username: "alice".to_string(),
            track_id: track.to_string(),
            client: "phone".to_string(),
            from_web,
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch,
            report_seq: 0,
        };
        let epoch = store.epoch("music:alice");
        let first = store.set_now_playing(entry("song-1", epoch, false));
        assert_eq!(first, 1, "the first accepted report takes sequence one");
        assert!(store.now_playing_is_current("music:alice", false, "phone", first), "the only report is current");
        let second = store.set_now_playing(entry("song-2", epoch, false));
        assert_eq!(second, 2, "the replacement report takes the next sequence");
        assert!(
            !store.now_playing_is_current("music:alice", false, "phone", first),
            "the replaced report is superseded"
        );
        assert!(
            store.now_playing_is_current("music:alice", false, "phone", second),
            "the replacement report is current"
        );
        assert!(
            !store.now_playing_is_current("music:alice", false, "desktop", second),
            "another client does not match"
        );
        assert!(
            !store.now_playing_is_current("music:alice", true, "phone", second),
            "the Web origin does not match a REST row"
        );
        assert!(!store.now_playing_is_current("music:alice", false, "phone", 0), "an unassigned report never forwards");
        let web = store.set_now_playing(entry("song-3", epoch, true));
        assert_eq!(web, 3, "a Web report of the same client name takes the next sequence");
        assert!(
            store.now_playing_is_current("music:alice", true, "phone", web),
            "the Web report is current in its origin"
        );
        assert!(
            store.now_playing_is_current("music:alice", false, "phone", second),
            "the Web report leaves the REST row current"
        );
        assert_eq!(store.now_playing_entries().len(), 2, "both origins keep a row for the same client name");
        let dropped = store.set_now_playing(entry("song-4", epoch + 99, false));
        assert_eq!(dropped, 0, "a stale-epoch report is dropped at insert");
        assert!(!store.now_playing_is_current("music:alice", false, "phone", dropped));
        assert!(
            store.now_playing_is_current("music:alice", false, "phone", second),
            "the dropped report replaces nothing"
        );
    }

    #[test]
    fn web_playback_attempts_bind_submissions_and_refresh_on_resume() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        assert_eq!(store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 10_000), "tab-a");
        assert_eq!(store.register_web_playback(key, "song-2", Some("tab-b"), Some(100), 11_000), "tab-b");
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 20_000).0,
            WebPlayAdmission::Admitted,
            "tab A counts after tab B"
        );
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-b"), 20_000).0,
            WebPlayAdmission::Dropped,
            "tab B cannot count tab A track"
        );
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("unknown"), 20_000).0,
            WebPlayAdmission::Dropped
        );
        let minted = store.register_web_playback(key, "song-3", None, Some(100), 21_000);
        assert!(minted.starts_with("web-"), "an unset id gets minted: {minted}");
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-3", true, Some(&minted), 22_000).0,
            WebPlayAdmission::Admitted
        );
        let overlong = "x".repeat(super::MAX_PLAYBACK_ID_CHARS + 1);
        let reminted = store.register_web_playback(key, "song-4", Some(&overlong), Some(100), 23_000);
        assert_ne!(reminted, overlong, "an overlong id gets minted instead");
        store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 200_000);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 200_000).0,
            WebPlayAdmission::Admitted,
            "resume refresh re-evidences"
        );
        for index in 0..super::MAX_WEB_PLAYBACKS_PER_USER + 2 {
            store.register_web_playback(
                key,
                &format!("filler-{index}"),
                Some(&format!("fill-{index}")),
                Some(10_000),
                300_000,
            );
        }
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 301_000).0,
            WebPlayAdmission::Dropped,
            "the oldest attempt is evicted past the cap"
        );
    }

    #[test]
    fn minted_playback_id_never_replaces_a_live_attempt() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        assert_eq!(store.register_web_playback(key, "song-1", Some("web-1"), Some(100), 10_000), "web-1");
        let minted = store.register_web_playback(key, "song-2", None, Some(100), 11_000);
        assert_ne!(minted, "web-1", "a minted id skips the live client id");
        let (admission, web_claim) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("web-1"), 12_000);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the first attempt still counts");
        assert_ne!(web_claim, 0, "admission holds a claim token");
        store.confirm_web_playback_recorded(key, "song-1", Some("web-1"), web_claim);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-2", true, Some(&minted), 12_000).0,
            WebPlayAdmission::Admitted,
            "the minted attempt counts"
        );
        assert_eq!(
            store.register_web_playback(key, "song-1", Some("web-1"), Some(100), 13_000),
            "web-1",
            "an explicit refresh reuses its id"
        );
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("web-1"), 14_000).0,
            WebPlayAdmission::AlreadyRecorded,
            "a refresh keeps the consumed attempt consumed"
        );
    }

    #[test]
    fn recorded_playback_attempts_consume_until_they_expire() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 10_000);
        let (admission, claim_alpha) =
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 20_000);
        assert_eq!(admission, WebPlayAdmission::Admitted);
        // A duplicate while the first submission is in flight drops
        // and spends no budget; its retry after landing answers
        // already recorded.
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 20_500).0,
            WebPlayAdmission::Dropped,
            "a concurrent duplicate drops"
        );
        assert_ne!(claim_alpha, 0, "admission holds a claim token");
        store.confirm_web_playback_recorded(key, "song-1", Some("tab-a"), claim_alpha);
        for index in 0..super::MAX_WEB_REPORTS_PER_MINUTE {
            let now_ms = 21_000 + i64::try_from(index).expect("loop index fits");
            assert_eq!(
                store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), now_ms).0,
                WebPlayAdmission::AlreadyRecorded,
                "retries answer already recorded past the budget"
            );
        }
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-a"), 22_000).0,
            WebPlayAdmission::Dropped,
            "the consumed attempt stays bound to its track"
        );
        // A failed submission releases its claim and counts on retry.
        store.register_web_playback(key, "song-2", Some("tab-b"), Some(100), 23_000);
        let (admission, claim_beta) =
            store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-b"), 24_000);
        assert_eq!(admission, WebPlayAdmission::Admitted);
        assert_ne!(claim_beta, 0, "admission holds a claim token");
        store.release_web_playback_recording(key, "song-2", Some("tab-b"), claim_beta);
        let (admission, claim_retry) =
            store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-b"), 25_000);
        assert_eq!(admission, WebPlayAdmission::Admitted, "a released claim counts on retry");
        assert_ne!(claim_retry, 0, "the retry holds a fresh claim token");
        assert_ne!(claim_retry, claim_beta, "each claim takes a new token");
        store.confirm_web_playback_recorded(key, "song-2", Some("tab-b"), claim_retry);
        // A refresh of the same track keeps the consumption.
        store.register_web_playback(key, "song-2", Some("tab-b"), Some(100), 26_000);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-b"), 27_000).0,
            WebPlayAdmission::AlreadyRecorded,
            "a resume refresh does not free a consumed attempt"
        );
        // tab-a expires at 170_000 (10_000 + 100s + 60s slack).
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 170_000).0,
            WebPlayAdmission::Dropped,
            "after expiry the attempt must register again"
        );
        store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 171_000);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-3", true, Some("tab-a"), 172_000).0,
            WebPlayAdmission::Dropped,
            "a fresh attempt binds to its new track"
        );
    }

    #[test]
    fn only_the_exact_claim_token_releases_or_confirms_a_claim() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        store.register_web_playback(key, "song-1", Some("tok-1"), Some(100), 10_000);
        let (admission, claim) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 11_000);
        assert_eq!(admission, WebPlayAdmission::Admitted);
        assert_ne!(claim, 0, "admission holds a claim token");
        store.release_web_playback_recording(key, "song-1", Some("tok-1"), claim + 1);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 11_500).0,
            WebPlayAdmission::Dropped,
            "a wrong-token release keeps the claim held"
        );
        store.confirm_web_playback_recorded(key, "song-1", Some("tok-1"), claim + 1);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 11_750).0,
            WebPlayAdmission::Dropped,
            "a wrong-token confirm records nothing"
        );
        store.release_web_playback_recording(key, "song-1", Some("tok-1"), claim);
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 12_000).0,
            WebPlayAdmission::Admitted,
            "the exact token releases for the retry"
        );
    }

    #[test]
    fn unnamed_admission_stays_tokenless() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        let (admission, token) = store.admit_web_play_report_with_claim(key, "song-1", false, None, 10_000);
        assert_eq!(admission, WebPlayAdmission::Admitted);
        assert_eq!(token, 0, "an unnamed now-playing report carries no claim token");
        let (admission, token) = store.admit_web_play_report_with_claim(key, "song-1", true, None, 11_000);
        assert_eq!(admission, WebPlayAdmission::Dropped, "an unnamed submission without evidence drops");
        assert_eq!(token, 0, "a dropped unnamed report carries no claim token");
        let (admission, token) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("unknown"), 12_000);
        assert_eq!(admission, WebPlayAdmission::Dropped);
        assert_eq!(token, 0, "a dropped named report carries no claim token");
    }

    #[test]
    fn live_playback_id_registration_for_another_track_is_rejected() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        assert_eq!(store.register_web_playback(key, "song-1", Some("tab-x"), Some(100), 10_000), "tab-x");
        assert_eq!(
            store.register_web_playback(key, "song-2", Some("tab-x"), Some(100), 11_000),
            "",
            "a live id stays bound to its track"
        );
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-x"), 12_000).0,
            WebPlayAdmission::Admitted,
            "the original binding still counts"
        );
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-x"), 12_000).0,
            WebPlayAdmission::Dropped,
            "the other track never claimed the id"
        );
    }

    #[test]
    fn web_report_budget_ignores_a_wall_clock_jump() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let key = "music:alice";
        for _ in 0..super::MAX_WEB_REPORTS_PER_MINUTE {
            assert_eq!(
                store.admit_web_play_report_with_claim(key, "song-1", false, None, 0).0,
                WebPlayAdmission::Admitted
            );
        }
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", false, None, 10_000_000_000).0,
            WebPlayAdmission::Dropped,
            "a wall clock jump does not refill the spent budget"
        );
    }

    #[tokio::test]
    async fn flush_after_database_loss_writes_the_complete_state() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        let path = user_file(dir.path(), "music:alice");
        std::fs::remove_file(&path).expect("database removed");
        let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
        let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        store.flush_user("music:alice").await.expect("flush after loss");
        let reopened = test_store(dir.path());
        let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
        assert_eq!(loaded.starred.get("song-1"), Some(&100), "the earlier star survives the loss");
        assert_eq!(loaded.starred.get("song-2"), Some(&200), "the later star lands");
    }

    #[tokio::test]
    async fn explicit_flush_after_database_loss_without_edit_recreates_database() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store.flush_user("music:bob").await.expect("empty flush");
        assert!(!user_file(dir.path(), "music:bob").exists(), "a new account without state creates no database");
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        let path = user_file(dir.path(), "music:alice");
        std::fs::remove_file(&path).expect("database removed");
        let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
        let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
        store.flush_user("music:alice").await.expect("flush after loss without edit");
        assert!(path.exists(), "the explicit flush recreates the lost database instead of skipping the write");
        let reopened = test_store(dir.path());
        let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
        assert_eq!(loaded.starred.get("song-1"), Some(&100), "the complete state lands after the loss");
    }

    fn dir_names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("users dir reads")
            .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn complete_records(data: &UserStateData) -> Vec<(super::StateKey, super::StateRecord)> {
        super::state_records(data).into_iter().collect()
    }

    #[test]
    fn creation_publish_writes_the_complete_state_and_leaves_no_staging() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        let records = complete_records(&data);
        super::write_user_diff(&path, dir.path(), &records, &[], true, &super::PendingDirSyncs::default())
            .expect("creation write publishes");
        let loaded = read_state_db(&path);
        assert_eq!(loaded.starred.len(), 1);
        assert_eq!(loaded.starred.get("song-1"), Some(&100));
        let names = dir_names(path.parent().expect("users dir"));
        assert!(names.iter().all(|name| !name.contains("staging")), "no staging file survives publication: {names:?}");
        // A second creation write never replaces the published file.
        let mut other = UserStateData { username: "alice".to_string(), ..Default::default() };
        other.set_starred("song-2".to_string(), 200);
        let err = super::write_user_diff(
            &path,
            dir.path(),
            &complete_records(&other),
            &[],
            true,
            &super::PendingDirSyncs::default(),
        )
        .expect_err("creation over an existing database fails");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        let loaded = read_state_db(&path);
        assert_eq!(loaded.starred.len(), 1, "the published state stays exact");
        assert_eq!(loaded.starred.get("song-1"), Some(&100));
        assert!(!loaded.starred.contains_key("song-2"), "no creation record lands in the published tree");
    }

    #[test]
    fn creation_publish_never_writes_into_a_restored_database() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        let mut restored = UserStateData { username: "alice".to_string(), ..Default::default() };
        restored.set_starred("removed-star".to_string(), 100);
        write_state_db(&path, &restored);
        let names_before = dir_names(path.parent().expect("users dir"));
        let mut current = UserStateData { username: "alice".to_string(), ..Default::default() };
        current.set_starred("song-9".to_string(), 900);
        let err = super::write_user_diff(
            &path,
            dir.path(),
            &complete_records(&current),
            &[],
            true,
            &super::PendingDirSyncs::default(),
        )
        .expect_err("creation over a restored database fails");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        let loaded = read_state_db(&path);
        assert_eq!(loaded.starred.len(), 1, "the restored tree keeps its exact records");
        assert_eq!(loaded.starred.get("removed-star"), Some(&100));
        assert!(!loaded.starred.contains_key("song-9"), "the creation batch never lands in the restored tree");
        assert_eq!(dir_names(path.parent().expect("users dir")), names_before, "no staging file remains");
    }

    #[test]
    fn creation_publish_refuses_a_wal_directory_at_the_destination() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        std::fs::create_dir_all(path.parent().expect("users dir")).expect("users dir");
        // Anything at the destination WAL path blocks publication:
        // a database published beside it would fail its next cold
        // load while recovering that WAL.
        let wal = tuliprox_repository::wal_path(&path);
        std::fs::create_dir(&wal).expect("wal directory");
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        let err = super::write_user_diff(
            &path,
            dir.path(),
            &complete_records(&data),
            &[],
            true,
            &super::PendingDirSyncs::default(),
        )
        .expect_err("creation beside a destination wal fails");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(err.to_string(), format!("destination write-ahead log exists: {}", wal.display()));
        assert!(!path.exists(), "no database is published beside the wal");
        assert!(wal.is_dir(), "the wal stays in place");
        let names = dir_names(path.parent().expect("users dir"));
        assert!(names.iter().all(|name| !name.contains("staging")), "no staging file survives: {names:?}");
    }

    #[test]
    fn creation_publish_refuses_an_existing_destination_wal() {
        for wal_temporary in [false, true] {
            let dir = TempDir::new().expect("temp dir");
            let path = user_file(dir.path(), "music:alice");
            std::fs::create_dir_all(path.parent().expect("users dir")).expect("users dir");
            let wal = if wal_temporary {
                tuliprox_repository::wal_temporary_path(&path)
            } else {
                tuliprox_repository::wal_path(&path)
            };
            std::fs::write(&wal, b"wal-bytes").expect("wal written");
            let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
            data.set_starred("song-1".to_string(), 100);
            let err = super::write_user_diff(
                &path,
                dir.path(),
                &complete_records(&data),
                &[],
                true,
                &super::PendingDirSyncs::default(),
            )
            .expect_err("creation beside a destination wal fails");
            assert_eq!(err.kind(), std::io::ErrorKind::Other);
            assert_eq!(err.to_string(), format!("destination write-ahead log exists: {}", wal.display()));
            assert!(!path.exists(), "no database is published beside the wal");
            assert_eq!(std::fs::read(&wal).expect("wal still there"), b"wal-bytes", "the wal stays in place");
            let names = dir_names(path.parent().expect("users dir"));
            assert!(names.iter().all(|name| !name.contains("staging")), "no staging file survives: {names:?}");
        }
    }

    #[test]
    fn publication_syncs_the_bounded_chain_once() {
        let dir = TempDir::new().expect("temp dir");
        let staging = dir.path().join("state.db.staging-1-0");
        std::fs::write(&staging, b"staged").expect("staging written");
        let dest = dir.path().join("state.db");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            move |path: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(path.to_path_buf());
                Ok(())
            }
        };
        super::publish_db_staging(&staging, &dest, dir.path(), &sync, &super::PendingDirSyncs::default())
            .expect("publication publishes");
        assert_eq!(
            *synced.lock().expect("sync log"),
            bounded_sync_chain(&dest, dir.path()),
            "the publication syncs the bounded chain once"
        );
        assert_eq!(std::fs::read(&dest).expect("dest read"), b"staged");
    }

    #[test]
    fn publication_sync_failure_surfaces_and_the_linked_database_stays() {
        let dir = TempDir::new().expect("temp dir");
        let staging = dir.path().join("state.db.staging-1-0");
        std::fs::write(&staging, b"staged").expect("staging written");
        let dest = dir.path().join("state.db");
        let pending = super::PendingDirSyncs::default();
        let err = super::publish_db_staging(
            &staging,
            &dest,
            dir.path(),
            &|_| Err(std::io::Error::other("injected directory sync failure")),
            &pending,
        )
        .expect_err("the sync failure surfaces");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(err.to_string(), "injected directory sync failure");
        assert!(pending.is_pending(&dest), "the failed chain sync stays pending for the database");
        assert_eq!(std::fs::read(&dest).expect("dest read"), b"staged", "the linked database stays published");
    }

    #[test]
    fn fresh_install_creation_syncs_the_bounded_chain() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        let subsonic_dir = dir.path().join("subsonic");
        let users_dir = subsonic_dir.join("users");
        assert!(!subsonic_dir.exists(), "subsonic starts missing");
        assert!(!users_dir.exists(), "users starts missing");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            move |path: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(path.to_path_buf());
                Ok(())
            }
        };
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        super::write_user_diff_inner(
            &path,
            dir.path(),
            &complete_records(&data),
            &[],
            true,
            &sync,
            &|| Ok(()),
            &super::PendingDirSyncs::default(),
        )
        .expect("fresh creation publishes");
        assert_eq!(
            *synced.lock().expect("sync log"),
            bounded_sync_chain(&path, dir.path()),
            "a fresh creation syncs every containing directory from the storage directory down to the database"
        );
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[test]
    fn publication_across_directories_fails_without_creating_the_final_file() {
        let dir = TempDir::new().expect("temp dir");
        let staging_dir = dir.path().join("staging");
        let dest_dir = dir.path().join("dest");
        std::fs::create_dir_all(&staging_dir).expect("staging dir");
        std::fs::create_dir_all(&dest_dir).expect("dest dir");
        let staging = staging_dir.join("state.db.staging-1-0");
        std::fs::write(&staging, b"staged").expect("staging written");
        let dest = dest_dir.join("state.db");
        let err =
            super::publish_db_staging(&staging, &dest, dir.path(), &|_| Ok(()), &super::PendingDirSyncs::default())
                .expect_err("a cross-directory publication cannot move atomically");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "the move refusal surfaces directly: {err}");
        assert!(!dest.exists(), "no final file is created");
        assert_eq!(std::fs::read(&staging).expect("staging read"), b"staged", "the staging file stays exact");
    }

    #[test]
    fn failed_staging_write_surfaces_the_injected_error_and_removes_the_artifact() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        let mut current = UserStateData { username: "alice".to_string(), ..Default::default() };
        current.set_starred("song-2".to_string(), 200);
        // The hook runs after the staging writer created its
        // artifact and before publication, so the failure is a
        // staging failure, not a publication refusal.
        let err = super::write_user_diff_inner(
            &path,
            dir.path(),
            &complete_records(&current),
            &[],
            true,
            &|path| tuliprox_repository::sync_parent_directory(path),
            &|| Err(std::io::Error::other("injected staging failure")),
            &super::PendingDirSyncs::default(),
        )
        .expect_err("the injected staging error reaches the caller");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(err.to_string(), "injected staging failure");
        assert!(!path.exists(), "nothing is published");
        let names = dir_names(path.parent().expect("users dir"));
        assert!(names.iter().all(|name| !name.contains("staging")), "the staging artifact is removed: {names:?}");
    }

    #[tokio::test]
    async fn directory_sync_failure_after_publication_marks_the_baseline_unknown() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        assert!(entry.baseline_is_unknown(), "the sync failure leaves the baseline unknown");
        let path = user_file(dir.path(), "music:alice");
        assert!(
            store.pending_dir_syncs.is_pending(&path),
            "the sync failure leaves the chain sync pending for the database"
        );
        assert!(path.exists(), "the database was published before the sync failed");
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
        entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush_user("music:alice").await.expect("next flush reconciles");
        assert!(!entry.baseline_is_unknown(), "the reconciled flush clears the unknown baseline");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the reconciled flush syncs and clears the pending flag");
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn failed_directory_sync_retries_on_the_next_unchanged_flush() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        assert_eq!(entry.persisted_marker(), (0, 0), "the failed flush marks nothing persisted");
        let path = user_file(dir.path(), "music:alice");
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
        assert!(path.exists(), "the database was published before the sync failed");
        let still_failing = store.flush_user("music:alice").await;
        assert!(
            matches!(still_failing, Err(UserStateError::Io(_))),
            "the unchanged flush retries the sync instead of acknowledging: {still_failing:?}"
        );
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed retry keeps the chain sync pending");
        entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush_user("music:alice").await.expect("the next flush retries the sync and succeeds");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the successful retry clears the pending flag");
        assert_eq!(entry.persisted_marker(), (0, 1), "the retried flush marks the version persisted");
        assert!(!entry.baseline_is_unknown(), "the retried flush clears the unknown baseline");
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[test]
    fn preexisting_hierarchy_creation_syncs_the_bounded_chain() {
        let dir = TempDir::new().expect("temp dir");
        let path = user_file(dir.path(), "music:alice");
        let subsonic_dir = dir.path().join("subsonic");
        let users_dir = subsonic_dir.join("users");
        std::fs::create_dir_all(&users_dir).expect("hierarchy exists before creation");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            move |target: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(target.to_path_buf());
                Ok(())
            }
        };
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        super::write_user_diff_inner(
            &path,
            dir.path(),
            &complete_records(&data),
            &[],
            true,
            &sync,
            &|| Ok(()),
            &super::PendingDirSyncs::default(),
        )
        .expect("creation publishes");
        assert_eq!(
            *synced.lock().expect("sync log"),
            bounded_sync_chain(&path, dir.path()),
            "an existing hierarchy syncs the same bounded chain"
        );
    }

    #[test]
    fn second_account_creation_syncs_the_bounded_chain() {
        let dir = TempDir::new().expect("temp dir");
        let alice_path = user_file(dir.path(), "music:alice");
        let recorder = || {
            let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
            let logged = Arc::clone(&synced);
            let sync = move |target: &std::path::Path| -> std::io::Result<()> {
                logged.lock().expect("sync log").push(target.to_path_buf());
                Ok(())
            };
            (synced, sync)
        };
        let mut alice = UserStateData { username: "alice".to_string(), ..Default::default() };
        alice.set_starred("song-1".to_string(), 100);
        let (_, alice_sync) = recorder();
        super::write_user_diff_inner(
            &alice_path,
            dir.path(),
            &complete_records(&alice),
            &[],
            true,
            &alice_sync,
            &|| Ok(()),
            &super::PendingDirSyncs::default(),
        )
        .expect("first creation publishes");
        let bob_path = user_file(dir.path(), "music:bob");
        let mut bob = UserStateData { username: "bob".to_string(), ..Default::default() };
        bob.set_starred("song-2".to_string(), 200);
        let (bob_synced, bob_sync) = recorder();
        super::write_user_diff_inner(
            &bob_path,
            dir.path(),
            &complete_records(&bob),
            &[],
            true,
            &bob_sync,
            &|| Ok(()),
            &super::PendingDirSyncs::default(),
        )
        .expect("second creation publishes");
        assert_eq!(
            *bob_synced.lock().expect("sync log"),
            bounded_sync_chain(&bob_path, dir.path()),
            "the second creation syncs the same bounded chain"
        );
    }

    #[test]
    fn creation_syncs_the_bounded_chain_for_a_nested_storage_dir() {
        let dir = TempDir::new().expect("temp dir");
        let storage = dir.path().join("a").join("b").join("storage");
        let path = user_file(&storage, "music:alice");
        assert!(!storage.exists(), "the storage directory starts missing");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            move |target: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(target.to_path_buf());
                Ok(())
            }
        };
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        super::write_user_diff_inner(
            &path,
            &storage,
            &complete_records(&data),
            &[],
            true,
            &sync,
            &|| Ok(()),
            &super::PendingDirSyncs::default(),
        )
        .expect("creation publishes");
        assert_eq!(
            *synced.lock().expect("sync log"),
            bounded_sync_chain(&path, &storage),
            "a nested fresh creation syncs from the storage directory down, ancestor first"
        );
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[test]
    fn creation_chain_ends_at_the_storage_directory() {
        let dir = TempDir::new().expect("temp dir");
        let storage = dir.path().join("a").join("b").join("storage");
        let path = user_file(&storage, "music:alice");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            move |target: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(target.to_path_buf());
                Ok(())
            }
        };
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        super::write_user_diff_inner(
            &path,
            &storage,
            &complete_records(&data),
            &[],
            true,
            &sync,
            &|| Ok(()),
            &super::PendingDirSyncs::default(),
        )
        .expect("creation publishes");
        assert_eq!(
            *synced.lock().expect("sync log"),
            vec![storage.clone(), storage.join("subsonic"), storage.join("subsonic").join("users"), path.clone(),],
            "only the storage directory down to the database syncs; ancestors above it do not"
        );
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[test]
    fn storage_parent_permission_denied_does_not_fail_creation() {
        let dir = TempDir::new().expect("temp dir");
        let storage = dir.path().join("storage");
        let path = user_file(&storage, "music:alice");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            let storage_parent_step = storage.clone();
            move |target: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(target.to_path_buf());
                if target == storage_parent_step {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected storage parent permission denied",
                    ));
                }
                Ok(())
            }
        };
        let pending = super::PendingDirSyncs::default();
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        super::write_user_diff_inner(&path, &storage, &complete_records(&data), &[], true, &sync, &|| Ok(()), &pending)
            .expect("a denied storage parent sync does not fail the creation");
        assert_eq!(
            *synced.lock().expect("sync log"),
            vec![storage.clone(), storage.join("subsonic"), storage.join("subsonic").join("users"), path.clone(),],
            "the pass continues past the denied storage parent step"
        );
        assert!(!pending.is_pending(&path), "the denied storage parent step keeps no pending flag");
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[test]
    fn storage_parent_other_error_keeps_the_pending_flag() {
        let dir = TempDir::new().expect("temp dir");
        let storage = dir.path().join("storage");
        let path = user_file(&storage, "music:alice");
        let synced = Arc::new(std::sync::Mutex::new(Vec::<PathBuf>::new()));
        let sync = {
            let synced = Arc::clone(&synced);
            let storage_parent_step = storage.clone();
            move |target: &std::path::Path| -> std::io::Result<()> {
                synced.lock().expect("sync log").push(target.to_path_buf());
                if target == storage_parent_step {
                    return Err(std::io::Error::other("injected storage parent sync failure"));
                }
                Ok(())
            }
        };
        let pending = super::PendingDirSyncs::default();
        let mut data = UserStateData { username: "alice".to_string(), ..Default::default() };
        data.set_starred("song-1".to_string(), 100);
        let err = super::write_user_diff_inner(
            &path,
            &storage,
            &complete_records(&data),
            &[],
            true,
            &sync,
            &|| Ok(()),
            &pending,
        )
        .expect_err("a non-permission storage parent failure surfaces");
        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert_eq!(*synced.lock().expect("sync log"), vec![storage.clone()], "the pass stops at the failed step");
        assert!(pending.is_pending(&path), "the failed storage parent sync keeps the pending flag");
    }

    #[test]
    fn stale_retry_does_not_clear_a_newer_pending_flag() {
        let dir = TempDir::new().expect("temp dir");
        let storage = dir.path().join("storage");
        let path = user_file(&storage, "music:alice");
        let pending = Arc::new(super::PendingDirSyncs::default());
        assert_eq!(pending.mark_pending(&path), 1, "the first failed publication owns generation 1");
        let newer = Arc::clone(&pending);
        let newer_path = path.clone();
        let sync = move |target: &std::path::Path| -> std::io::Result<()> {
            if target == newer_path {
                // A newer publication fails and marks the database
                // pending again while this retry still runs.
                assert_eq!(newer.mark_pending(&newer_path), 2, "the newer publication owns generation 2");
            }
            Ok(())
        };
        pending.sync_chain(&path, &storage, &sync, None).expect("the stale retry sync itself succeeds");
        assert!(pending.is_pending(&path), "the newer pending flag survives the stale retry");
        assert_eq!(pending.pending_generation(&path), Some(2));
        pending.sync_chain(&path, &storage, &|_| Ok(()), Some(1)).expect("the stale generation retry syncs");
        assert_eq!(pending.pending_generation(&path), Some(2), "a stale generation clears nothing");
        pending.sync_chain(&path, &storage, &|_| Ok(()), Some(2)).expect("the current generation retry syncs");
        assert_eq!(pending.pending_generation(&path), None, "the current generation clears its flag");
    }

    #[tokio::test]
    async fn epoch_bound_flush_rejects_a_replaced_entry() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_lastfm(Some(super::LastFmSessionData {
                    session_key: "lf-secret-key".to_string(),
                    username: "lfuser".to_string(),
                }));
                Ok(())
            })
            .await
            .expect("credential commit");
        store.flush_user("music:alice").await.expect("credential on disk");
        let epoch = store.epoch("music:alice");
        store
            .update_if_epoch("music:alice", epoch, |data| {
                data.set_lastfm(None);
                Ok(())
            })
            .await
            .expect("disconnect commit");
        // A reload removes and re-adds the same music id before
        // the flush selects its entry.
        store.seed_accounts_for_test(&[]);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let err = store.flush_user_if_epoch("music:alice", epoch).await.expect_err("the replaced entry must not flush");
        assert!(matches!(err, UserStateError::Stale), "the stale epoch answers Stale: {err:?}");
        let stored = store.snapshot("music:alice").await.expect("successor snapshot");
        assert!(stored.lastfm.is_some(), "the successor still sees the on-disk credential");
        let current = store.epoch("music:alice");
        assert_ne!(current, epoch, "the re-added account owns a new epoch");
        store.flush_user_if_epoch("music:alice", current).await.expect("the current epoch flushes");
    }

    #[tokio::test]
    async fn failed_sync_flags_stay_per_database() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        let path = user_file(dir.path(), "music:alice");
        assert!(store.pending_dir_syncs.is_pending(&path), "the first failure keeps the chain sync pending");
        std::fs::remove_file(&path).expect("database vanishes");
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the recreation sync failure surfaces: {failed:?}");
        assert!(store.pending_dir_syncs.is_pending(&path), "the recreation failure keeps the chain sync pending");
        // A second account publication failure sets its own
        // flag without dropping the first account flag.
        store
            .update("music:bob", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("bob commit");
        let bob_entry = store.entry_for("music:bob");
        bob_entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let bob_path = user_file(dir.path(), "music:bob");
        let failed = store.flush_user("music:bob").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the bob sync failure surfaces: {failed:?}");
        assert!(store.pending_dir_syncs.is_pending(&path), "the alice flag survives the bob failure");
        assert!(store.pending_dir_syncs.is_pending(&bob_path), "the bob flag joins the set");
        entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        bob_entry.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush_user("music:alice").await.expect("the alice flush retries its pending targets");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the alice retry clears only the alice flag");
        assert!(store.pending_dir_syncs.is_pending(&bob_path), "the alice retry keeps the bob flag");
        store.flush_user("music:bob").await.expect("the bob flush retries its pending target");
        assert!(
            !store.pending_dir_syncs.is_pending(&path) && !store.pending_dir_syncs.is_pending(&bob_path),
            "both retries clear their flags"
        );
    }

    #[tokio::test]
    async fn pending_sync_survives_entry_replacement() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        store.seed_accounts_for_test(&[]);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let replacement = store.entry_for("music:alice");
        assert!(!Arc::ptr_eq(&entry, &replacement), "the reload replaces the account entry");
        replacement.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        store.read("music:alice", |_| ()).await.expect("the replacement loads the published file");
        let failed = store.flush_user("music:alice").await;
        assert!(
            matches!(failed, Err(UserStateError::Io(_))),
            "the unchanged flush retries the pending sync instead of acknowledging: {failed:?}"
        );
        let path = user_file(dir.path(), "music:alice");
        assert!(store.pending_dir_syncs.is_pending(&path), "the pending flag survives the entry replacement");
        replacement.test_fail_dir_sync.store(false, std::sync::atomic::Ordering::SeqCst);
        store.flush_user("music:alice").await.expect("the retry syncs the pending chain");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the retry clears the pending flag");
    }

    #[tokio::test]
    async fn flush_all_retries_pending_syncs_of_a_restored_account_without_a_request() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        let path = user_file(dir.path(), "music:alice");
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
        store.seed_accounts_for_test(&[]);
        store.flush_all().await;
        assert!(store.pending_dir_syncs.is_pending(&path), "the shutdown flush leaves a retired account pending");
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        // No music request loads the restored account before this
        // shutdown flush; the flush alone must retry the sync.
        store.flush_all().await;
        assert!(
            !store.pending_dir_syncs.is_pending(&path),
            "the shutdown flush retries the pending sync without a loaded entry"
        );
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn flush_all_waits_for_an_admitted_writer_that_records_a_pending_flag() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let path = user_file(dir.path(), "music:alice");
        assert!(!path.exists(), "no database exists before the admitted writer");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::DuringAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let _release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let writer_store = Arc::clone(&store);
        let writer = tokio::spawn(async move { writer_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the admitted writer parks inside the batch commit");
        // The writer outlives a removal and a restoration of its
        // account, so the restored key has no loaded entry and no
        // pending target until the writer publishes and its sync
        // fails.
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        let flush_store = Arc::clone(&store);
        let mut shutdown = tokio::spawn(async move { flush_store.flush_all().await });
        let waited = tokio::time::timeout(std::time::Duration::from_millis(150), &mut shutdown).await;
        // Release before asserting: a broken wait must not hang the
        // parked writer with the test process.
        hold.release();
        assert!(waited.is_err(), "the shutdown flush waits for the admitted writer before its final scan");
        let written = writer.await.expect("writer task");
        assert!(matches!(written, Err(UserStateError::Io(_))), "the sync failure surfaces: {written:?}");
        shutdown.await.expect("shutdown flush task");
        assert!(
            !store.pending_dir_syncs.is_pending(&path),
            "the shutdown flush retries the flag the waited-for writer recorded"
        );
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100));
    }

    #[tokio::test]
    async fn flush_all_does_not_wait_for_a_blocked_retired_writer() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:bob", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("bob commit");
        let hold = store.arm_test_hold("music:bob", super::TestGatePoint::DuringAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let bob_store = Arc::clone(&store);
        let bob_writer = tokio::spawn(async move { bob_store.flush_user("music:bob").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the retired writer parks inside the batch commit");
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("alice commit");
        let flush_store = Arc::clone(&store);
        let flushed =
            tokio::time::timeout(std::time::Duration::from_secs(3), async move { flush_store.flush_all().await }).await;
        assert!(flushed.is_ok(), "the shutdown flush must not wait for the blocked retired writer");
        let alice_path = user_file(dir.path(), "music:alice");
        assert_eq!(read_state_db(&alice_path).starred.get("song-1"), Some(&100), "the configured account flushes");
        drop(release_guard);
        let _ = bob_writer.await.expect("bob writer task");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_keeps_pending_sync_until_the_database_is_confirmed_gone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        let path = user_file(dir.path(), "music:alice");
        let users_dir = dir.path().join("subsonic").join("users");
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
        // Listing needs read permission, stating a child also needs
        // search permission: with read only, enumeration succeeds
        // while every stat answers PermissionDenied.
        std::fs::set_permissions(&users_dir, std::fs::Permissions::from_mode(0o400)).expect("chmod users dir");
        if std::fs::metadata(&path).is_ok() {
            // Permission bits do not block this process (root): the
            // case cannot be exercised, so restore and stop.
            std::fs::set_permissions(&users_dir, std::fs::Permissions::from_mode(0o700)).expect("restore mode");
            return;
        }
        store.delete_state_for_key("music:alice").await;
        std::fs::set_permissions(&users_dir, std::fs::Permissions::from_mode(0o700)).expect("restore mode");
        assert!(path.exists(), "the database stays in place behind the denied stat");
        assert!(store.pending_dir_syncs.is_pending(&path), "an unconfirmed database keeps its pending flag");
        store.delete_state_for_key("music:alice").await;
        assert!(!path.exists(), "the second delete unlinks the database");
        assert!(!store.pending_dir_syncs.is_pending(&path), "a successful unlink clears the flag");
        store.pending_dir_syncs.mark_pending(&path);
        store.delete_state_for_key("music:alice").await;
        assert!(!store.pending_dir_syncs.is_pending(&path), "a NotFound result clears the flag");
    }

    #[tokio::test]
    async fn delete_with_a_gone_users_dir_clears_the_pending_flag() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        let path = user_file(dir.path(), "music:alice");
        let users_dir = dir.path().join("subsonic").join("users");
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
        std::fs::remove_dir_all(&users_dir).expect("users dir removed");
        store.delete_state_for_key("music:alice").await;
        assert!(
            !store.pending_dir_syncs.is_pending(&path),
            "a gone users dir confirms the absence and clears the flag"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn flush_retries_directory_sync_when_the_cold_database_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let entry = store.entry_for("music:alice");
        entry.test_fail_dir_sync.store(true, std::sync::atomic::Ordering::SeqCst);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the sync failure surfaces: {failed:?}");
        let path = user_file(dir.path(), "music:alice");
        assert!(store.pending_dir_syncs.is_pending(&path), "the failed flush keeps the chain sync pending");
        // The database file refuses reads while its parent
        // directories still open and sync.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod database");
        if std::fs::File::open(&path).is_ok() {
            // Permission bits do not block this process (root): the
            // case cannot be exercised, so restore and stop.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore mode");
            return;
        }
        store.seed_accounts_for_test(&[]);
        store.seed_accounts_for_test(&[("alice", Some("alice"))]);
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the unreadable database fails the load: {failed:?}");
        assert!(!store.pending_dir_syncs.is_pending(&path), "the chain sync retries without loading the cold database");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore mode");
        assert_eq!(read_state_db(&path).starred.get("song-1"), Some(&100), "the database stays exact");
    }

    #[test]
    fn web_report_budget_spending_stops_at_the_limit() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        for _ in 0..super::MAX_WEB_REPORTS_PER_MINUTE {
            assert!(store.spend_web_report_budget("music:alice"), "each report within the limit spends");
        }
        assert!(!store.spend_web_report_budget("music:alice"), "the budget is spent at the limit");
        assert!(store.spend_web_report_budget("music:bob"), "another key keeps its own budget");
    }

    #[tokio::test]
    async fn database_loss_after_the_flush_check_reconciles_instead_of_an_incremental_write() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks after its database check");
        let path = user_file(dir.path(), "music:alice");
        std::fs::remove_file(&path).expect("database removed while the flush parks");
        let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
        let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
        drop(release_guard);
        flush.await.expect("flush task").expect("flush after loss");
        let reopened = test_store(dir.path());
        let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
        assert_eq!(loaded.starred.get("song-1"), Some(&100), "the earlier star survives an incremental-looking write");
        assert_eq!(loaded.starred.get("song-2"), Some(&200), "the later star lands");
    }

    #[tokio::test]
    async fn reconciled_diff_against_existing_database_never_creates_after_loss() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        // Land one batch on disk behind an ambiguous commit error, so
        // the next flush reconciles against the existing database
        // instead of trusting its tracked record keys.
        let entry = store.entry_for("music:alice");
        entry.test_fail_after_write.store(true, std::sync::atomic::Ordering::SeqCst);
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let failed = store.flush_user("music:alice").await;
        assert!(matches!(failed, Err(UserStateError::Io(_))), "the injected error surfaces: {failed:?}");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 300);
                Ok(())
            })
            .await
            .expect("third commit");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks after reconciling against the existing database");
        let path = user_file(dir.path(), "music:alice");
        std::fs::remove_file(&path).expect("database removed while the flush parks");
        let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
        let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
        drop(release_guard);
        flush.await.expect("flush task").expect("flush after loss");
        let reopened = test_store(dir.path());
        let loaded = reopened.snapshot("music:alice").await.expect("reopened snapshot");
        assert_eq!(loaded.starred.get("song-1"), Some(&200), "the reconciled star survives the loss");
        assert_eq!(loaded.starred.get("song-2"), Some(&300), "the later star lands after the loss");
        assert_eq!(loaded.version, 3);
    }

    #[tokio::test]
    async fn missing_database_retry_keeps_the_write_gate_through_reconciliation() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let path = user_file(dir.path(), "music:alice");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks before its write");
        let retry_hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeRetryReconcile);
        std::fs::remove_file(&path).expect("database removed while the flush parks");
        let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
        let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
        drop(release_guard);
        for _ in 0..5000 {
            if retry_hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(retry_hold.entered_count(), 1, "the retry parks before reconciling");
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        let delete_store = Arc::clone(&store);
        let delete = tokio::spawn(async move { delete_store.delete_state_for_key("music:alice").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!delete.is_finished(), "the delete waits while the retry reconciles");
        retry_hold.release();
        flush.await.expect("flush task").expect("flush after loss");
        delete.await.expect("delete task");
        assert!(!path.exists(), "the retry never recreates a deleted account state");
    }

    #[tokio::test]
    async fn failed_retry_reload_marks_baseline_unknown_and_next_flush_reconciles() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let path = user_file(dir.path(), "music:alice");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks before its write");
        let retry_hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeRetryReconcile);
        std::fs::remove_file(&path).expect("database removed while the flush parks");
        let _ = std::fs::remove_file(tuliprox_repository::wal_path(&path));
        let _ = std::fs::remove_file(tuliprox_repository::wal_temporary_path(&path));
        drop(release_guard);
        for _ in 0..5000 {
            if retry_hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(retry_hold.entered_count(), 1, "the retry parks before reconciling");
        std::fs::write(&path, b"not json").expect("corrupt database");
        retry_hold.release();
        let failed = flush.await.expect("flush task");
        assert!(matches!(failed, Err(UserStateError::Io(_))), "reload failure surfaces: {failed:?}");
        let entry = store.entry_for("music:alice");
        assert!(entry.baseline_is_unknown(), "failed reload leaves the baseline unknown");
        // An older database that never held song-1: only a full
        // reconcile on the next flush can restore it.
        let mut older = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
        older.starred.insert("song-9".to_string(), 900);
        write_state_db(&path, &older);
        store.flush_user("music:alice").await.expect("next flush reconciles");
        let on_disk = read_state_db(&path);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the reconciled flush restores song-1");
        assert_eq!(on_disk.starred.get("song-2"), Some(&200), "the pending edit lands");
        assert!(!on_disk.starred.contains_key("song-9"), "the stale record leaves with the reconcile");
        assert_eq!(on_disk.version, 2);
    }

    #[tokio::test]
    async fn creation_plan_reconciles_when_a_database_appears_before_dispatch() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("commit");
        let path = user_file(dir.path(), "music:alice");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks before its write");
        // A database appears before dispatch holding a record the
        // live state removed: the creation plan must not land on it.
        let mut appeared = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
        appeared.starred.insert("song-1".to_string(), 100);
        appeared.starred.insert("song-2".to_string(), 200);
        write_state_db(&path, &appeared);
        drop(release_guard);
        flush.await.expect("flush task").expect("flush reconciles against the appeared database");
        let on_disk = read_state_db(&path);
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        assert!(!on_disk.starred.contains_key("song-2"), "the removed record stays removed");
        assert_eq!(on_disk.version, 1);
    }

    #[test]
    fn minted_playback_ids_do_not_repeat_after_restart() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        let first = store.register_web_playback("music:alice", "song-1", None, Some(100), 10_000);
        assert!(first.starts_with("web-"), "an unset id gets minted: {first}");
        let reopened = test_store(dir.path());
        let second = reopened.register_web_playback("music:alice", "song-1", None, Some(100), 20_000);
        assert_ne!(first, second, "a restarted process mints a fresh id instead of repeating the first one");
        assert_eq!(
            reopened.register_web_playback("music:alice", "song-1", Some(&second), Some(100), 21_000),
            second,
            "refreshing an attempt keeps its minted id"
        );
    }

    #[test]
    fn rest_recorded_playback_id_does_not_answer_the_web_receipt() {
        let mut data = UserStateData::default();
        data.record_recent_play_with_playback_source("song-1", 5_000, "pb-rest", false);
        assert!(
            !data.recorded_playback_in("song-1", "pb-rest"),
            "a play recorded outside the Web adapter never satisfies the Web receipt lookup"
        );
        data.record_recent_play_with_playback("song-1", 6_000, "pb-rest");
        assert!(
            data.recorded_playback_in("song-1", "pb-rest"),
            "the same id recorded through the Web adapter answers the receipt"
        );
    }

    #[tokio::test]
    async fn timed_out_dispatched_write_keeps_the_gate_until_it_commits() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::DuringAtomicWrite);
        let _release_keepalive = hold.released.subscribe();
        let release_guard = HoldReleaseGuard(Arc::clone(&hold));
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the dispatched write parks inside the batch commit");
        // Drop the waiting flush as a shutdown timeout would: the
        // blocking write keeps running and must keep the gate.
        flush.abort();
        let _ = flush.await;
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("revert commit");
        let retry_store = Arc::clone(&store);
        let mut retry = tokio::spawn(async move { retry_store.flush_user("music:alice").await });
        let waited = tokio::time::timeout(std::time::Duration::from_millis(150), &mut retry).await;
        // Release before asserting: if the retry finished early,
        // the assertion panics and the parked blocking write must
        // still be let go instead of hanging the test process.
        drop(release_guard);
        assert!(waited.is_err(), "the retry waits for the dispatched write instead of reading a stale baseline");
        let retried = retry.await.expect("retry task");
        retried.expect("retry flush completes");
        store.flush_all().await;
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.starred.get("song-1"), Some(&100), "the revert wins over the timed-out write");
        assert_eq!(on_disk.version, 3, "the disk version matches the reverted state");
    }

    #[tokio::test]
    async fn recorded_playback_id_survives_restart_and_evidence_expiry() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.record_recent_play_with_playback("song-1", 5_000, "pb-1");
                data.record_recent_play("song-2", 6_000);
                Ok(())
            })
            .await
            .expect("record commit");
        store.flush_user("music:alice").await.expect("flush");
        let reopened = test_store(dir.path());
        assert!(
            reopened
                .has_recorded_web_playback("music:alice", reopened.epoch("music:alice"), "song-1", "pb-1")
                .await
                .expect("dedup lookup"),
            "the recorded id answers recorded after a restart"
        );
        assert!(
            !reopened
                .has_recorded_web_playback("music:alice", reopened.epoch("music:alice"), "song-2", "pb-1")
                .await
                .expect("dedup lookup"),
            "the id stays bound to its track"
        );
        assert!(
            !reopened
                .has_recorded_web_playback("music:alice", reopened.epoch("music:alice"), "song-1", "pb-other")
                .await
                .expect("dedup lookup"),
            "an unknown id is not recorded"
        );
        let loaded = reopened.snapshot("music:alice").await.expect("snapshot");
        assert_eq!(loaded.recent_playback_ids, vec!["pb-1".to_string(), String::new()]);
        assert_eq!(loaded.recent_playback_from_web, vec![true, false], "the stored source survives the restart");
    }

    #[tokio::test]
    async fn recorded_playback_receipt_answers_only_for_the_captured_incarnation() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                data.record_recent_play_with_playback("song-1", 5_000, "pb-1");
                Ok(())
            })
            .await
            .expect("record commit");
        store.flush_user("music:alice").await.expect("flush");
        let captured_epoch = store.epoch("music:alice");
        assert!(
            store
                .has_recorded_web_playback("music:alice", captured_epoch, "song-1", "pb-1")
                .await
                .expect("dedup lookup at the captured epoch"),
            "the captured incarnation answers the receipt"
        );
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        assert!(
            !store
                .has_recorded_web_playback("music:alice", captured_epoch, "song-1", "pb-1")
                .await
                .expect("dedup lookup while removed"),
            "a removed account answers no receipt"
        );
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        let recreated_epoch = store.epoch("music:alice");
        assert_ne!(recreated_epoch, captured_epoch, "recreation assigns a fresh incarnation");
        assert!(
            !store
                .has_recorded_web_playback("music:alice", captured_epoch, "song-1", "pb-1")
                .await
                .expect("dedup lookup at the stale epoch"),
            "a stale incarnation never answers the receipt for the recreated key"
        );
        assert!(
            store
                .has_recorded_web_playback("music:alice", recreated_epoch, "song-1", "pb-1")
                .await
                .expect("dedup lookup at the recreated epoch"),
            "the recreated incarnation answers from the same stored history"
        );
    }

    #[tokio::test]
    async fn cancelled_flush_restores_taken_record_keys() {
        let dir = TempDir::new().expect("temp dir");
        let store = Arc::new(test_store(dir.path()));
        store
            .update("music:alice", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .expect("first commit");
        store.flush_user("music:alice").await.expect("first flush");
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .expect("second commit");
        let entry = store.entry_for("music:alice");
        let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
        // Keeps one receiver alive so the release below still
        // stores its value after the aborted flush drops its own.
        let _release_keepalive = hold.released.subscribe();
        let flush_store = Arc::clone(&store);
        let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the flush parks before the atomic write");
        flush.abort();
        let _ = flush.await;
        let pending = store.snapshot("music:alice").await.expect("snapshot after abort");
        assert!(
            pending.dirty_records.contains(&(super::KIND_STAR, "song-2".to_string())),
            "the taken star key is pending again: {:?}",
            pending.dirty_records
        );
        assert!(entry.baseline_is_unknown(), "the cancelled write leaves the disk baseline uncertain");
        hold.release();
        store.flush_user("music:alice").await.expect("flush after abort");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        assert_eq!(on_disk.starred.get("song-1"), Some(&100));
        assert_eq!(on_disk.starred.get("song-2"), Some(&200), "the later flush still saves the edit");
    }

    #[test]
    fn queue_mutators_track_changed_orders_for_replace() {
        let mut queue = QueueData::default();
        queue.push_entry("song-1");
        queue.push_entry("song-2");
        let first_key = super::queue_entry_key(super::QUEUE_ORDER_STEP);
        let second_key = super::queue_entry_key(2 * super::QUEUE_ORDER_STEP);
        let mut data = UserStateData::default();
        data.replace_queue(queue);
        assert_eq!(data.dirty_records.len(), 2, "both inserted entries are pending: {:?}", data.dirty_records);
        assert!(data.dirty_records.contains(&first_key));
        assert!(data.dirty_records.contains(&second_key));
        assert!(data.removed_records.is_empty(), "nothing vanished: {:?}", data.removed_records);

        let mut next = data.play_queue.clone();
        next.remove_entries(&[1]).expect("entry one present");
        data.replace_queue(next);
        assert_eq!(data.dirty_records.len(), 1, "only the surviving entry stays pending");
        assert!(data.dirty_records.contains(&second_key));
        assert_eq!(data.removed_records.len(), 1, "the removed entry is pending deletion");
        assert!(data.removed_records.contains(&first_key));

        // A directly built queue carries no tracking, so the
        // replace falls back to the reference diff.
        let direct = QueueData {
            entries: vec![QueueEntryData {
                order: 9 * super::QUEUE_ORDER_STEP,
                entry_id: 7,
                track_id: "song-9".to_string(),
            }],
            next_entry_id: 8,
            ..QueueData::default()
        };
        data.replace_queue(direct);
        assert!(data.dirty_records.contains(&super::queue_entry_key(9 * super::QUEUE_ORDER_STEP)));
        assert!(data.removed_records.contains(&second_key), "the vanished entry is pending deletion");
        assert_eq!(data.play_queue.entries.len(), 1);
        assert_eq!(data.play_queue.entries[0].track_id, "song-9");
    }

    #[tokio::test]
    async fn fresh_queue_replacement_deletes_vanished_entry_records() {
        let dir = TempDir::new().expect("temp dir");
        let store = test_store(dir.path());
        store
            .update("music:alice", |data| {
                let mut queue = QueueData::default();
                queue.push_entry("song-1");
                queue.push_entry("song-2");
                data.replace_queue(queue);
                Ok(())
            })
            .await
            .expect("seed queue");
        store.flush_user("music:alice").await.expect("seed flush");
        // A fresh replacement built like the Subsonic save: the
        // counters carry over and every entry is minted anew, so
        // the tracked sets name only the new orders.
        store
            .update("music:alice", |data| {
                let mut queue = QueueData {
                    next_entry_id: data.play_queue.next_entry_id,
                    revision: data.play_queue.revision,
                    position_version: data.play_queue.position_version,
                    ..Default::default()
                };
                queue.push_entry("song-3");
                data.replace_queue(queue);
                Ok(())
            })
            .await
            .expect("replace queue");
        store.flush_user("music:alice").await.expect("replace flush");
        let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
        let tracks: Vec<&str> = on_disk.play_queue.entries.iter().map(|entry| entry.track_id.as_str()).collect();
        assert_eq!(tracks, vec!["song-3"], "the vanished entries stay deleted after a reload: {tracks:?}");
    }
}
