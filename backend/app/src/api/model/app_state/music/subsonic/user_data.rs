use super::{
    records::{
        playlist_entry_key, queue_entry_key, recent_play_key, StateKey, KIND_BOOKMARK, KIND_LASTFM, KIND_LISTENBRAINZ,
        KIND_PLAY, KIND_PLAYLIST, KIND_RATING, KIND_STAR,
    },
    BookmarkData, LastFmSessionData, PlayStat, PlaylistData, QueueData, UserStateError, MAX_RECENT_PLAYS,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
};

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
    pub(super) fn mark_dirty(&mut self, key: StateKey) {
        self.removed_records.remove(&key);
        self.dirty_records.insert(key);
    }

    /// Records one removed record key for the next flush.
    pub(super) fn mark_removed(&mut self, key: StateKey) {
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
