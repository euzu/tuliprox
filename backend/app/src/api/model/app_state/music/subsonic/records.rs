use super::{PlayStat, PlaylistData, QueueEntryData, UserStateData};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

// One record kind per item of the persisted state. The key of a
// record is its kind byte plus the item id. Queue entries carry a
// zero-padded order key as their id and recent plays carry play time
// plus sequence, so the sorted record order is the state order.
// Playlist order lives in the stored value, assigned once at
// creation, so a removal never rewrites the surviving playlists.
pub(super) const KIND_META: u8 = 0;
pub(super) const KIND_STAR: u8 = 1;
pub(super) const KIND_RATING: u8 = 2;
pub(super) const KIND_PLAY: u8 = 3;
pub(super) const KIND_PLAYLIST: u8 = 4;
pub(super) const KIND_QUEUE_ENTRY: u8 = 5;
pub(super) const KIND_BOOKMARK: u8 = 6;
pub(super) const KIND_LISTENBRAINZ: u8 = 7;
pub(super) const KIND_LASTFM: u8 = 8;
pub(super) const KIND_RECENT_PLAY: u8 = 9;
pub(super) const KIND_PLAYLIST_ENTRY: u8 = 10;

pub(super) type StateKey = (u8, String);

/// The scalar part of the state: identity, version and the queue
/// fields that are not entries. Stored values serialize positionally,
/// so no field ever carries a skip attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct MetaRecord {
    pub(super) username: String,
    pub(super) version: u64,
    pub(super) lastfm_auth_attempt: u64,
    pub(super) queue_current: Option<String>,
    pub(super) queue_current_index: Option<usize>,
    pub(super) queue_position_ms: i64,
    pub(super) queue_changed_ms: i64,
    pub(super) queue_changed_by: String,
    /// Legacy per-client queue sequences. Kept for the stored
    /// field order; writes store it empty and reads ignore it.
    pub(super) queue_client_seqs: Vec<(String, u64)>,
    /// Next playlist order to hand out. Appended last; a removal
    /// leaves a gap in the stored orders instead of shifting them.
    #[serde(default)]
    pub(super) next_playlist_order: u64,
    /// Next recent-play sequence to hand out. Appended last; each
    /// play record carries the sequence it was assigned.
    #[serde(default)]
    pub(super) next_play_seq: u64,
    /// The current queue entry id. Appended last with the queue
    /// counters; the legacy current fields above stay written
    /// from the same entry for older readers.
    #[serde(default)]
    pub(super) queue_current_entry_id: Option<u64>,
    /// Next queue entry id to hand out, appended last. Entry ids
    /// only ever grow, so a removed entry id never comes back.
    #[serde(default)]
    pub(super) queue_next_entry_id: u64,
    /// Queue content revision, appended last. Grows on every
    /// queue content change; position writes leave it alone.
    #[serde(default)]
    pub(super) queue_revision: u64,
    /// Scrobble connection generations, appended last. They grow
    /// whenever the matching credential changes, so queued jobs
    /// can drop instead of sending under a replacement credential.
    #[serde(default)]
    pub(super) listenbrainz_connection_id: u64,
    #[serde(default)]
    pub(super) lastfm_connection_id: u64,
    /// Queue position write version, appended last. Grows on every
    /// accepted position write; content edits return it unchanged.
    #[serde(default)]
    pub(super) queue_position_version: u64,
}

/// One queue entry as stored: the stable entry id and the track
/// id. The record key carries the order key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredQueueEntry {
    pub(super) entry_id: u64,
    pub(super) track_id: String,
}

/// One playlist header as stored, without its entries. `order`
/// keeps the playlist list order across a reload; the record key
/// alone would sort by playlist id. The entries live in their own
/// records keyed by playlist id and position, so a header read
/// never touches them. `entry_count` counts those records and
/// rides every header write, so listings answer counts from the
/// header alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredPlaylistHeader {
    pub(super) order: u64,
    pub(super) id: String,
    pub(super) name: String,
    pub(super) comment: Option<String>,
    pub(super) public: bool,
    pub(super) created_ms: i64,
    pub(super) changed_ms: i64,
    pub(super) source_url: Option<String>,
    /// Edit revision, appended last so older records decode at zero.
    #[serde(default)]
    pub(super) revision: u64,
    /// Entry record count, appended last with the header split.
    #[serde(default)]
    pub(super) entry_count: usize,
}

/// The record key of one playlist entry: playlist id, a NUL
/// separator, and the zero-padded position, so the sorted record
/// order is the playlist order inside one playlist.
pub(super) fn playlist_entry_key(playlist_id: &str, position: usize) -> StateKey {
    (KIND_PLAYLIST_ENTRY, format!("{playlist_id}\u{0}{position:020}"))
}

/// One bookmark as stored, without serialization skips.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredBookmark {
    pub(super) position_ms: i64,
    pub(super) comment: String,
    pub(super) created_ms: i64,
    pub(super) changed_ms: i64,
}

/// The connected `Last.fm` account as stored. The session key is a
/// secret and stays out of debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StoredLastFm {
    pub(super) session_key: String,
    pub(super) username: String,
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
pub(super) struct StoredRecentPlay {
    pub(super) track_id: String,
    pub(super) played_at_ms: i64,
    #[serde(default)]
    pub(super) seq: u64,
    /// Web playback id of the submission that counted this play,
    /// empty when it named none. Appended last: stored values are
    /// positional, so older records decode with an empty id.
    #[serde(default)]
    pub(super) playback_id: String,
    /// Whether the Web adapter recorded this play. Appended
    /// after the id for the same positional reason: older
    /// records decode as not from the Web adapter.
    #[serde(default)]
    pub(super) from_web: bool,
}

/// One stored record value. The variant must match the kind byte of
/// its key. Secrets never appear in debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum StateRecord {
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

/// The record key of one queue entry order. The zero-padded
/// order keeps the sorted record order equal to the queue order.
pub(super) fn queue_entry_key(order: u64) -> StateKey { (KIND_QUEUE_ENTRY, format!("{order:020}")) }

/// The record key of one recent play. The sign-bit flip keeps
/// signed play times in key order, and the sequence breaks ties
/// between plays in one millisecond while older plays leave.
pub(super) fn recent_play_key(played_at_ms: i64, seq: u64) -> StateKey {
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
pub(super) fn recent_records_index(
    data: &UserStateData,
    dirty: &BTreeSet<StateKey>,
) -> Option<BTreeMap<StateKey, StateRecord>> {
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
pub(super) fn record_value(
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
pub(super) fn state_records(data: &UserStateData) -> BTreeMap<StateKey, StateRecord> {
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
pub(super) fn diff_records(
    stored: &UserStateData,
    current: &UserStateData,
) -> (Vec<(StateKey, StateRecord)>, Vec<StateKey>) {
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
