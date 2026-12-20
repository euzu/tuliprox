use shared::model::{MusicQueueOp, MusicQueuePageDto, MusicQueueSourceDto, MusicTrackDto};
use std::collections::{HashMap, HashSet, VecDeque};

/// Seconds of playback after which a play counts as a scrobble.
pub const SCROBBLE_MAX_SECS: u64 = 240;
/// Delay before a changed queue is written to the server.
pub const QUEUE_SYNC_DEBOUNCE_MS: i64 = 2000;
/// Window in which repeated keyboard seeks add up into one seek.
pub const SEEK_COALESCE_MS: i64 = 400;
/// Seconds before the end of a track at which the next track loads.
pub const PRELOAD_REMAINING_SECS: f64 = 12.0;
/// Most entries the server play queue accepts; a save over the cap
/// is rejected as a whole, so edits stop at the same limit.
pub const MAX_QUEUE_ENTRIES: usize = 5000;
/// Largest step between two position readings that still counts as
/// continuous playback. The player ticks four times a second, so a
/// bigger step is a seek (or a long stall) and adds no heard time.
pub const MAX_CONTINUOUS_DELTA_SECS: f64 = 2.0;

/// Accumulates the actually heard playback time of the current
/// track. Ticks feed the effective position; only continuous
/// forward movement while playing counts, so seek jumps and paused
/// or previewed movement never reach the scrobble threshold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeardTracker {
    heard_secs: f64,
    last_position: Option<f64>,
}

impl HeardTracker {
    pub fn new() -> Self { Self::default() }

    pub fn reset(&mut self) {
        self.heard_secs = 0.0;
        self.last_position = None;
    }

    /// Anchors the tracker at a seek target without counting the
    /// jump that got there.
    pub fn sync(&mut self, position_secs: f64) {
        if position_secs.is_finite() {
            self.last_position = Some(position_secs);
        }
    }

    /// Feeds one position reading and returns the heard total.
    pub fn observe(&mut self, position_secs: f64, playing: bool, preview: bool) -> f64 {
        if !position_secs.is_finite() {
            return self.heard_secs;
        }
        let delta = self.last_position.map(|last| position_secs - last);
        self.last_position = Some(position_secs);
        if playing && !preview {
            if let Some(delta) = delta {
                if (0.0..=MAX_CONTINUOUS_DELTA_SECS).contains(&delta) {
                    self.heard_secs += delta;
                }
            }
        }
        self.heard_secs
    }

    #[must_use]
    pub fn heard_secs(&self) -> f64 { self.heard_secs }
}

/// The scrobble threshold of one track: half of its duration, capped
/// at 240 seconds. An unknown duration uses the cap, so a track
/// without metadata still scrobbles after four minutes.
pub fn scrobble_threshold_secs(duration_secs: Option<u64>) -> u64 {
    match duration_secs {
        Some(duration) if duration > 0 => SCROBBLE_MAX_SECS.min(duration.div_ceil(2)),
        _ => SCROBBLE_MAX_SECS,
    }
}

/// Whether the played part of a track reaches its scrobble threshold.
pub fn should_scrobble(played_secs: f64, duration_secs: Option<u64>) -> bool {
    played_secs.is_finite() && played_secs >= scrobble_threshold_secs(duration_secs) as f64
}

/// One keyboard action of the music player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerKeyAction {
    TogglePlay,
    PreviousTrack,
    NextTrack,
    SeekBySecs(i32),
    ToggleMute,
}

/// Maps a key press to a player action with its modifiers and the
/// loaded-track state. Alt, Ctrl, and Meta chords stay with the
/// browser, and playback keys stay unhandled while no track is
/// loaded, so neither blocks scrolling or browser navigation.
/// Mute needs no track. Shift turns the arrow keys into track
/// changes; plain arrows seek by five seconds.
pub fn player_key_action_with_modifiers(
    key: &str,
    shift: bool,
    alt: bool,
    ctrl: bool,
    meta: bool,
    has_track: bool,
) -> Option<PlayerKeyAction> {
    if alt || ctrl || meta {
        return None;
    }
    match key {
        " " | "Spacebar" if has_track => Some(PlayerKeyAction::TogglePlay),
        "ArrowLeft" if shift && has_track => Some(PlayerKeyAction::PreviousTrack),
        "ArrowRight" if shift && has_track => Some(PlayerKeyAction::NextTrack),
        "ArrowLeft" if has_track => Some(PlayerKeyAction::SeekBySecs(-5)),
        "ArrowRight" if has_track => Some(PlayerKeyAction::SeekBySecs(5)),
        "m" | "M" => Some(PlayerKeyAction::ToggleMute),
        _ => None,
    }
}

/// Most failed queue restore attempts before the engine stops:
/// a transient failure retries a few times, a permanent one
/// leaves the empty queue alone instead of looping forever.
pub const MAX_RESTORE_FAILURES: u32 = 3;

/// One-shot guard of the queue restore: one attempt in flight at
/// a time, a failed attempt retryable a bounded number of times,
/// and a successful answer (empty or not) settles the guard. The
/// queue revision of the first attempt stays the revision of the
/// whole sequence: a retry compares against it, so an edit made
/// between attempts cancels the restore instead of letting a
/// later retry capture the edited revision and overwrite it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreGuard {
    generation: u64,
    in_flight: Option<u64>,
    done: bool,
    failures: u32,
    sequence_revision: Option<u64>,
    retry_armed: bool,
}

impl RestoreGuard {
    pub fn new() -> Self { Self::default() }

    /// Takes the next attempt while none runs and none settled.
    /// The first attempt of a sequence stores the queue revision;
    /// retries keep that revision and ignore the one passed in.
    pub fn begin(&mut self, queue_revision: u64) -> Option<u64> {
        if self.done || self.in_flight.is_some() {
            return None;
        }
        if self.sequence_revision.is_none() {
            self.sequence_revision = Some(queue_revision);
        }
        self.generation = self.generation.wrapping_add(1).max(1);
        self.in_flight = Some(self.generation);
        Some(self.generation)
    }

    /// The queue revision the current restore sequence started
    /// from, while the sequence is still open.
    #[must_use]
    pub fn sequence_revision(&self) -> Option<u64> { self.sequence_revision }

    /// Whether a restore read is running right now.
    #[must_use]
    pub fn in_flight(&self) -> bool { self.in_flight.is_some() }

    /// Marks the delayed retry timer of this sequence as armed.
    /// The writer waits behind it only while this is set: the
    /// timer callback clears it before the next attempt starts,
    /// and giving up or cancelling clears it too, so a fired
    /// timer can never strand the writer read forever.
    pub fn arm_retry(&mut self) { self.retry_armed = true; }

    /// Whether the delayed retry timer is still pending.
    #[must_use]
    pub fn retry_armed(&self) -> bool { self.retry_armed }

    /// Clears the armed retry because its timer fired. The
    /// caller drops the timer slot and starts the next attempt
    /// right after, so the writer read stays unblocked while
    /// that attempt runs.
    pub fn retry_fired(&mut self) { self.retry_armed = false; }

    /// Settles the guard after a successful answer.
    pub fn succeed(&mut self, generation: u64) -> bool {
        if self.in_flight == Some(generation) {
            self.in_flight = None;
            self.done = true;
            self.sequence_revision = None;
            self.retry_armed = false;
            true
        } else {
            false
        }
    }

    /// Settles one failed attempt. Returns whether another
    /// attempt may run within the failure bound. The sequence
    /// revision survives, so the retry still compares against
    /// the revision the sequence started from.
    pub fn fail(&mut self, generation: u64) -> bool {
        if self.in_flight != Some(generation) {
            return false;
        }
        self.in_flight = None;
        self.failures = self.failures.saturating_add(1);
        if self.failures >= MAX_RESTORE_FAILURES {
            self.done = true;
            self.sequence_revision = None;
            self.retry_armed = false;
            false
        } else {
            true
        }
    }

    /// Settles the open sequence without a restore, for example
    /// after a local queue edit superseded it. Returns whether a
    /// sequence was open. A late answer of the cancelled attempt
    /// settles nothing afterwards.
    pub fn cancel(&mut self, generation: u64) -> bool {
        if self.in_flight != Some(generation) {
            return false;
        }
        self.in_flight = None;
        self.done = true;
        self.sequence_revision = None;
        self.retry_armed = false;
        true
    }

    /// Cancels the open sequence from a local queue edit. Returns
    /// whether a sequence was open.
    pub fn cancel_sequence(&mut self) -> bool {
        if self.done || self.sequence_revision.is_none() {
            return false;
        }
        self.in_flight = None;
        self.done = true;
        self.sequence_revision = None;
        self.retry_armed = false;
        true
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_done(&self) -> bool { self.done }

    #[cfg(test)]
    #[must_use]
    pub fn is_in_flight(&self) -> bool { self.in_flight.is_some() }
}

/// One debounced position save: the track that is current and
/// the position inside it, in milliseconds. The entry travels
/// as its mount-local key and resolves to a server entry id at
/// send time; the track id travels with it so a recovery that
/// reuses the entry for another track never sends the old
/// track's position under the replacement's versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionSave {
    pub local_key: u64,
    pub track_id: String,
    pub position_ms: i64,
}

/// Whether a queued position save still belongs to the current
/// entry and track. A save scheduled for an entry that is no
/// longer current, or under a track a recovery replaced it
/// with, must never send: the position write names its entry
/// as current on the server, so a stale save would undo a
/// newer selection behind the client that made it. Existence
/// of the entry alone is not enough.
#[must_use]
pub fn position_save_is_current(
    save: &PositionSave,
    current_local_key: Option<u64>,
    current_track_id: Option<&str>,
) -> bool {
    current_local_key == Some(save.local_key) && current_track_id == Some(save.track_id.as_str())
}

/// The latest position save waiting for its debounced server
/// write. A new save replaces the pending one and restarts the
/// delay, so a burst of seeks produces one write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PositionSyncDebouncer {
    pending: Option<PositionSave>,
    due_at_ms: i64,
}

impl PositionSyncDebouncer {
    pub fn new() -> Self { Self::default() }

    pub fn schedule(&mut self, save: PositionSave, now_ms: i64) {
        self.pending = Some(save);
        self.due_at_ms = now_ms.saturating_add(QUEUE_SYNC_DEBOUNCE_MS);
    }

    /// Takes the pending save once its delay has passed.
    pub fn take_due(&mut self, now_ms: i64) -> Option<PositionSave> {
        if self.pending.is_some() && now_ms >= self.due_at_ms {
            self.pending.take()
        } else {
            None
        }
    }

    /// The pending save once its delay has passed, kept in place.
    /// A save whose entry id is not known yet stays pending
    /// until the creating edit lands instead of being lost.
    #[must_use]
    pub fn peek_due(&self, now_ms: i64) -> Option<PositionSave> {
        if self.pending.is_some() && now_ms >= self.due_at_ms {
            self.pending.clone()
        } else {
            None
        }
    }

    /// Drops the pending save without sending it.
    pub fn clear_pending(&mut self) { self.pending = None; }

    /// Points the pending save at the row key its entry took when
    /// the creating edit acknowledged, so the save stays sendable
    /// after the temp key mapping prunes.
    pub fn remap_local_key(&mut self, old: u64, new: u64) {
        if let Some(save) = &mut self.pending {
            if save.local_key == old {
                save.local_key = new;
            }
        }
    }

    #[must_use]
    pub fn pending(&self) -> Option<&PositionSave> { self.pending.as_ref() }

    #[must_use]
    pub fn due_at_ms(&self) -> i64 { self.due_at_ms }
}

/// Keyboard seeks waiting inside one coalesce window. The first
/// key of a burst opens the window; repeated keys add their delta
/// without extending it, so a burst seeks once after at most
/// `SEEK_COALESCE_MS`. A burst that cancels out reports zero.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeekCoalescer {
    pending_delta: f64,
    due_at_ms: i64,
    active: bool,
}

impl SeekCoalescer {
    pub fn new() -> Self { Self::default() }

    pub fn push(&mut self, delta_secs: f64, now_ms: i64) {
        if self.active {
            self.pending_delta += delta_secs;
        } else {
            self.active = true;
            self.pending_delta = delta_secs;
            self.due_at_ms = now_ms.saturating_add(SEEK_COALESCE_MS);
        }
    }

    /// Takes the accumulated delta once the window has passed. The
    /// engine timer calls this when its 400 ms timeout fires.
    pub fn take_due(&mut self, now_ms: i64) -> Option<f64> {
        if self.active && now_ms >= self.due_at_ms {
            self.active = false;
            Some(std::mem::take(&mut self.pending_delta))
        } else {
            None
        }
    }

    /// Drops a pending burst without seeking.
    pub fn cancel(&mut self) {
        self.active = false;
        self.pending_delta = 0.0;
    }

    #[must_use]
    pub fn pending_delta(&self) -> f64 {
        if self.active {
            self.pending_delta
        } else {
            0.0
        }
    }

    #[must_use]
    pub fn is_active(&self) -> bool { self.active }

    #[must_use]
    pub fn due_at_ms(&self) -> i64 { self.due_at_ms }
}

/// The move target of one queue row for Alt+ArrowUp and
/// Alt+ArrowDown. Without Alt, at both ends, and outside the
/// queue there is no move.
pub fn alt_move_target(index: usize, key: &str, alt: bool, len: usize) -> Option<usize> {
    if !alt || len == 0 || index >= len {
        return None;
    }
    match key {
        "ArrowUp" if index > 0 => Some(index - 1),
        "ArrowDown" if index + 1 < len => Some(index + 1),
        _ => None,
    }
}

/// Formats a playback position as `m:ss`, or `h:mm:ss` from one hour.
pub fn format_track_time(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".to_string();
    }
    let total = secs as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Entries kept on each side of the current entry. The player
/// window holds the current page plus one page on either side
/// and loads more pages on scroll.
pub const QUEUE_WINDOW_PAGE: usize = 100;
/// Largest span of the panel browse range: three pages around
/// the viewport. Scrolling on slides the range instead of
/// widening it, so the loaded window stays bounded.
pub const MAX_BROWSE_SPAN: usize = QUEUE_WINDOW_PAGE * 3;

/// Entries from a loaded window edge at which the next page
/// prefetches, so playback never runs out of loaded entries.
pub const WINDOW_EDGE_PREFETCH: usize = 10;

/// One window page to load because the current entry runs close
/// to a loaded edge. The value is the page offset to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFetch {
    NextPage(usize),
    PreviousPage(usize),
}

/// The page offset of one window fetch, if any. The engine
/// reads the fetch decision first, releases the queue borrow,
/// and only then starts the fetch.
#[must_use]
pub fn window_fetch_offset(fetch: Option<WindowFetch>) -> Option<usize> {
    match fetch {
        Some(WindowFetch::NextPage(offset) | WindowFetch::PreviousPage(offset)) => Some(offset),
        None => None,
    }
}

/// Whether entries after the current one exist on the server.
/// The decision uses the server total, not the loaded window,
/// so unloaded upcoming entries enable Clear Upcoming too.
#[must_use]
pub fn queue_has_upcoming(window_offset: usize, current_index: Option<usize>, total: usize) -> bool {
    current_index.is_some_and(|index| window_offset + index + 1 < total)
}

/// One entry of the player window: the server entry id (zero
/// while its creating edit is unacknowledged), a mount-local
/// key that never changes, and the track itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedTrack {
    pub entry_id: u64,
    pub local_key: u64,
    pub track: MusicTrackDto,
}

/// One queued server edit, resolved to entry ids at send time.
/// Edits name entries by their mount-local keys: by the time an
/// edit that names a fresh entry sends, the edit that created
/// it has landed and its entry id is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingEdit {
    Append {
        local_keys: Vec<u64>,
        track_ids: Vec<String>,
    },
    InsertAfter {
        after_local_key: Option<u64>,
        local_keys: Vec<u64>,
        track_ids: Vec<String>,
    },
    Remove {
        local_keys: Vec<u64>,
    },
    Move {
        local_key: u64,
        after_local_key: Option<u64>,
    },
    Play {
        local_keys: Vec<u64>,
        track_ids: Vec<String>,
        start_index: usize,
    },
    /// Plays one server-side source. No local entries exist for
    /// it until the queue refetch after the edit lands, so it
    /// creates no local keys; the intent guards the autoplay.
    PlaySource {
        source: MusicQueueSourceDto,
        intent: u64,
    },
    /// Appends one server-side source at the queue end.
    AppendSource {
        source: MusicQueueSourceDto,
    },
    RemoveAfter {
        after_local_key: Option<u64>,
    },
    ShuffleAfter {
        after_local_key: Option<u64>,
        seed: u64,
    },
}

impl PendingEdit {
    /// The mount-local keys this edit creates entries for, in
    /// creation order. Empty for edits that create nothing.
    #[must_use]
    pub fn created_local_keys(&self) -> &[u64] {
        match self {
            Self::Append { local_keys, .. } => local_keys,
            Self::InsertAfter { local_keys, .. } => local_keys,
            Self::Play { local_keys, .. } => local_keys,
            Self::Remove { .. }
            | Self::Move { .. }
            | Self::RemoveAfter { .. }
            | Self::ShuffleAfter { .. }
            | Self::PlaySource { .. }
            | Self::AppendSource { .. } => &[],
        }
    }

    /// Every mount-local key this edit names, anchors included.
    #[must_use]
    pub fn referenced_local_keys(&self) -> Vec<u64> {
        let mut keys = self.created_local_keys().to_vec();
        match self {
            Self::InsertAfter { after_local_key: Some(key), .. } => keys.push(*key),
            Self::Move { local_key, after_local_key } => {
                keys.push(*local_key);
                if let Some(key) = after_local_key {
                    keys.push(*key);
                }
            }
            Self::Remove { local_keys } => keys.extend(local_keys.iter().copied()),
            Self::RemoveAfter { after_local_key } | Self::ShuffleAfter { after_local_key, .. } => {
                if let Some(key) = after_local_key {
                    keys.push(*key);
                }
            }
            _ => {}
        }
        keys
    }
}

/// The windowed play queue of the music player. Only a window
/// of entries around the current one lives here for playback;
/// the queue panel scrolls a separate browse range inside the
/// same loaded entries, and trimming keeps both ranges. Each
/// entry knows its visible position (`window_offset` plus its
/// index) and the server total, revision and current index
/// ride along from the last page or edit answer. Local edits
/// apply at once and queue their server edit in
/// `pending_edits`. A row key belongs to one server entry id:
/// an optimistic row carries a temporary key until the edit
/// that created it acknowledges and remaps it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicQueue {
    entries: Vec<QueuedTrack>,
    window_offset: usize,
    total: usize,
    current_local_key: Option<u64>,
    server_revision: Option<u64>,
    server_position_version: Option<u64>,
    /// Bumped by every conflict-recovery clear, so a version fill
    /// captured before the clear can tell it is stale.
    version_generation: u64,
    shuffle: bool,
    pending_edits: Vec<PendingEdit>,
    resolved_ids: HashMap<u64, u64>,
    next_local_key: u64,
    local_edit_epoch: u64,
    browse: Option<(usize, usize)>,
}

impl MusicQueue {
    pub fn new() -> Self { Self::default() }

    /// Builds the queue window from one saved page.
    #[must_use]
    pub fn restore_window(page: &MusicQueuePageDto) -> Self {
        let mut queue = Self::default();
        queue.replace_window(page);
        queue
    }

    /// Whether one mount-local key still names a live entry or
    /// a remembered server entry id.
    #[must_use]
    pub fn has_local_key(&self, local_key: u64) -> bool {
        self.resolved_ids.contains_key(&local_key) || self.entries.iter().any(|entry| entry.local_key == local_key)
    }

    fn key_by_entry_id(&self) -> HashMap<u64, u64> {
        let mut by_id: HashMap<u64, u64> = HashMap::new();
        for entry in &self.entries {
            if entry.entry_id > 0 {
                by_id.insert(entry.entry_id, entry.local_key);
            }
        }
        for (local_key, entry_id) in &self.resolved_ids {
            by_id.entry(*entry_id).or_insert(*local_key);
        }
        by_id
    }

    /// Drops loaded rows past the server total.
    fn clamp_to_total(&mut self) {
        let keep = self.total.saturating_sub(self.window_offset).min(self.entries.len());
        if self.entries.len() > keep {
            self.entries.truncate(keep);
        }
        if let Some((lo, hi)) = self.browse {
            self.browse = Some((lo.min(self.total), hi.min(self.total)));
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[QueuedTrack] { &self.entries }

    #[must_use]
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    #[must_use]
    pub fn total(&self) -> usize { self.total }

    #[must_use]
    pub fn window_offset(&self) -> usize { self.window_offset }

    #[must_use]
    pub fn server_revision(&self) -> Option<u64> { self.server_revision }

    pub fn set_server_revision(&mut self, revision: u64) { self.server_revision = Some(revision); }

    /// Fills the held server revision only while none is held: a
    /// late restore answer supplies a missing prerequisite but
    /// never replaces a revision another read or write set.
    pub fn fill_missing_server_revision(&mut self, revision: u64) {
        if self.server_revision.is_none() {
            self.server_revision = Some(revision);
        }
    }

    /// Fills the held position version only while none is held:
    /// a late restore answer supplies a missing prerequisite but
    /// never replaces a version another read or write set.
    pub fn fill_missing_position_version(&mut self, version: u64) {
        if self.server_position_version.is_none() {
            self.server_position_version = Some(version);
        }
    }

    /// The position version the last accepted position write (or
    /// page or ops answer) carried. The next position write sends
    /// it back, so the server can reject a delayed older save.
    #[must_use]
    pub fn server_position_version(&self) -> Option<u64> { self.server_position_version }

    pub fn set_position_version(&mut self, version: u64) { self.reconcile_position_version(version); }

    /// The generation of the held server versions: a read
    /// captures it at its start and a missing-version fill may
    /// land only while the generation still matches.
    #[must_use]
    pub fn version_generation(&self) -> u64 { self.version_generation }

    /// Forgets the acknowledged revision and position version
    /// after a conflict: the next authoritative page applies
    /// even when the recovered server state is older than the
    /// in-memory one, and writes that need a version wait for it.
    /// The clear advances the version generation, so a fill
    /// captured before it (for example by a late restore) can
    /// never refill a slot the recovery deliberately emptied.
    pub fn clear_server_versions(&mut self) {
        self.server_revision = None;
        self.server_position_version = None;
        self.version_generation = self.version_generation.wrapping_add(1);
    }

    /// Keeps the highest acknowledged position version: a page
    /// captured before a position write acknowledged must never
    /// lower the version the next write sends back.
    fn reconcile_position_version(&mut self, page_version: u64) {
        let current = self.server_position_version.unwrap_or(0);
        self.server_position_version = Some(current.max(page_version));
    }

    #[must_use]
    pub fn current_local_key(&self) -> Option<u64> { self.current_local_key }

    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        self.entries.iter().position(|entry| Some(entry.local_key) == self.current_local_key)
    }

    #[must_use]
    pub fn current_track(&self) -> Option<&MusicTrackDto> {
        self.current_index().map(|index| &self.entries[index].track)
    }

    /// The server entry id of one mount-local key, once its
    /// creating edit has landed.
    #[must_use]
    pub fn entry_id_for_local_key(&self, local_key: u64) -> Option<u64> {
        self.resolved_ids
            .get(&local_key)
            .copied()
            .or_else(|| self.entries.iter().find(|entry| entry.local_key == local_key).map(|entry| entry.entry_id))
            .filter(|entry_id| *entry_id > 0)
    }

    /// The track id of one mount-local key, as loaded now.
    #[must_use]
    pub fn track_id_for_local_key(&self, local_key: u64) -> Option<&str> {
        self.entries.iter().find(|entry| entry.local_key == local_key).map(|entry| entry.track.id.as_str())
    }

    /// The server entry id of the current entry, once known.
    #[must_use]
    pub fn current_entry_id(&self) -> Option<u64> {
        self.current_local_key.and_then(|key| self.entry_id_for_local_key(key))
    }

    /// Selects the loaded entry with one server entry id, for
    /// keeping a local selection across a reconciled page.
    /// Returns false without a change while no loaded entry
    /// carries the id.
    pub fn select_entry_id(&mut self, entry_id: u64) -> bool {
        if entry_id == 0 {
            return false;
        }
        let Some(entry) = self.entries.iter().find(|entry| entry.entry_id == entry_id) else { return false };
        self.current_local_key = Some(entry.local_key);
        true
    }

    #[must_use]
    pub fn is_shuffle(&self) -> bool { self.shuffle }

    pub fn set_shuffle(&mut self, shuffle: bool) { self.shuffle = shuffle; }

    fn fresh_local_key(&mut self) -> u64 {
        self.next_local_key = self.next_local_key.wrapping_add(1);
        if self.next_local_key == 0 {
            1
        } else {
            self.next_local_key
        }
    }

    /// Replaces the window with a fresh queue starting at
    /// `start_index`, clamped to the last track of a shorter
    /// list. A list over the server cap is rejected whole and
    /// leaves the queue unchanged.
    pub fn play_now(&mut self, tracks: Vec<MusicTrackDto>, start_index: usize) -> Option<usize> {
        if tracks.len() > MAX_QUEUE_ENTRIES {
            return None;
        }
        let mut entries: Vec<QueuedTrack> = Vec::with_capacity(tracks.len());
        let mut local_keys: Vec<u64> = Vec::with_capacity(tracks.len());
        let mut track_ids: Vec<String> = Vec::with_capacity(tracks.len());
        for track in tracks {
            let local_key = self.fresh_local_key();
            local_keys.push(local_key);
            track_ids.push(track.id.clone());
            entries.push(QueuedTrack { entry_id: 0, local_key, track });
        }
        let start = if entries.is_empty() { 0 } else { start_index.min(entries.len() - 1) };
        self.entries = entries;
        self.window_offset = 0;
        self.browse = None;
        self.total = track_ids.len();
        self.shuffle = false;
        self.current_local_key = if self.entries.is_empty() { None } else { Some(local_keys[start]) };
        self.queue_edit(PendingEdit::Play { local_keys, track_ids, start_index: start });
        self.current_index()
    }

    /// Appends a track at the end of the queue. Returns none and
    /// leaves the queue unchanged at the server cap. When the
    /// loaded window stops before the queue tail, the server
    /// append lands past the loaded entries, so no local row is
    /// added even though the edit still queues.
    pub fn add_to_queue(&mut self, track: MusicTrackDto) -> Option<usize> {
        if self.total >= MAX_QUEUE_ENTRIES {
            return None;
        }
        let was_empty = self.total == 0;
        let local_key = self.fresh_local_key();
        let track_id = track.id.clone();
        let visible = was_empty || self.window_end() >= self.total;
        let mut index = None;
        if visible {
            index = Some(self.entries.len());
            self.entries.push(QueuedTrack { entry_id: 0, local_key, track });
        }
        self.total += 1;
        if visible && self.current_local_key.is_none() {
            self.current_local_key = Some(local_key);
        }
        if was_empty {
            self.queue_edit(PendingEdit::Play {
                local_keys: vec![local_key],
                track_ids: vec![track_id],
                start_index: 0,
            });
        } else {
            self.queue_edit(PendingEdit::Append { local_keys: vec![local_key], track_ids: vec![track_id] });
        }
        index
    }

    /// Inserts a track right after the current one, so it plays
    /// next. An empty queue starts with the inserted track.
    /// Returns none and leaves the queue unchanged at the server cap.
    pub fn play_next(&mut self, track: MusicTrackDto) -> Option<usize> {
        if self.total >= MAX_QUEUE_ENTRIES {
            return None;
        }
        let was_empty = self.total == 0;
        let local_key = self.fresh_local_key();
        let track_id = track.id.clone();
        let at = self.current_index().map_or(0, |index| index + 1).min(self.entries.len());
        let after_local_key = if at == 0 { None } else { self.current_local_key };
        self.entries.insert(at, QueuedTrack { entry_id: 0, local_key, track });
        self.total += 1;
        if self.current_local_key.is_none() {
            self.current_local_key = Some(local_key);
        }
        if was_empty {
            self.queue_edit(PendingEdit::Play {
                local_keys: vec![local_key],
                track_ids: vec![track_id],
                start_index: 0,
            });
        } else {
            self.queue_edit(PendingEdit::InsertAfter {
                after_local_key,
                local_keys: vec![local_key],
                track_ids: vec![track_id],
            });
        }
        Some(at)
    }

    /// Moves a track and lets the current key follow its entry.
    /// Out of range positions leave the queue unchanged. A move
    /// to the loaded window head is refused while entries sit
    /// before the window: its predecessor is not loaded, and a
    /// move with no predecessor would mean the absolute front.
    pub fn move_track(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.entries.len() || to >= self.entries.len() {
            return false;
        }
        if to == 0 && self.window_offset > 0 {
            return false;
        }
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
        let after_local_key = (to > 0).then(|| self.entries[to - 1].local_key);
        self.queue_edit(PendingEdit::Move { local_key: self.entries[to].local_key, after_local_key });
        true
    }

    /// Removes one track. Removing the current track makes the
    /// next one current, or the previous one at the end; an
    /// empty window ends currentless.
    pub fn remove_at(&mut self, index: usize) -> Option<MusicTrackDto> {
        let entry = self.entries.get(index)?.clone();
        let was_current = self.current_local_key == Some(entry.local_key);
        self.entries.remove(index);
        self.total = self.total.saturating_sub(1);
        self.queue_edit(PendingEdit::Remove { local_keys: vec![entry.local_key] });
        if was_current {
            self.current_local_key =
                self.entries.get(index).or_else(|| self.entries.last()).map(|entry| entry.local_key);
        }
        Some(entry.track)
    }

    /// Whether entries after the current one live outside the
    /// window, so clearing upcoming must reach the server tail.
    #[must_use]
    pub fn upcoming_beyond_window(&self) -> bool { self.current_index().is_some() && self.window_end() < self.total }

    /// Drops every entry after the current one and returns how
    /// many window entries went. Everything up to and including
    /// the current entry stays. The server edit removes the
    /// whole tail, hidden and unloaded entries included, so the
    /// total becomes the current entry's global position plus
    /// one. Without a current entry only the window clears.
    pub fn clear_upcoming(&mut self) -> usize {
        let Some(current) = self.current_index() else {
            if self.entries.is_empty() {
                return 0;
            }
            let removed_keys: Vec<u64> = self.entries.iter().map(|entry| entry.local_key).collect();
            let removed = removed_keys.len();
            self.entries.clear();
            self.total = self.total.saturating_sub(removed);
            self.queue_edit(PendingEdit::Remove { local_keys: removed_keys });
            return removed;
        };
        let after = current + 1;
        let beyond = self.window_end() < self.total;
        let removed = self.entries.len() - after;
        let anchor = self.current_local_key;
        self.entries.truncate(after);
        self.total = self.window_offset + self.entries.len();
        if removed > 0 || beyond {
            self.queue_edit(PendingEdit::RemoveAfter { after_local_key: anchor });
        }
        removed
    }

    /// The index after the current track, without moving to it.
    #[must_use]
    pub fn next_index(&self) -> Option<usize> {
        self.current_index().and_then(|index| self.entries.get(index + 1).map(|_| index + 1))
    }

    /// The index before the current track, without moving to it.
    #[must_use]
    pub fn previous_index(&self) -> Option<usize> {
        self.current_index().and_then(|index| if index > 0 { Some(index - 1) } else { None })
    }

    /// The global position just past the last loaded entry.
    #[must_use]
    pub fn window_end(&self) -> usize { self.window_offset + self.entries.len() }

    /// The page to prefetch because the current entry sits within
    /// `WINDOW_EDGE_PREFETCH` entries of a loaded window edge
    /// while more entries exist on that side. The next side wins
    /// when both edges are close. `None` keeps the window as is.
    #[must_use]
    pub fn edge_prefetch(&self) -> Option<WindowFetch> {
        let current = self.current_index()?;
        let after = self.entries.len() - 1 - current;
        if after < WINDOW_EDGE_PREFETCH && self.window_end() < self.total {
            return Some(WindowFetch::NextPage(self.window_end()));
        }
        if current < WINDOW_EDGE_PREFETCH && self.window_offset > 0 {
            return Some(WindowFetch::PreviousPage(self.window_offset.saturating_sub(QUEUE_WINDOW_PAGE)));
        }
        None
    }

    /// Whether advancing runs past the loaded window while the
    /// server queue holds more entries after it.
    #[must_use]
    pub fn can_advance_past_window(&self) -> bool {
        self.current_index().is_some_and(|index| index + 1 == self.entries.len()) && self.window_end() < self.total
    }

    /// Whether retreating runs past the loaded window while
    /// entries before it stay stored server side.
    #[must_use]
    pub fn can_retreat_past_window(&self) -> bool { self.current_index() == Some(0) && self.window_offset > 0 }

    fn jump_to_key(&mut self, index: usize) -> Option<usize> {
        let key = self.entries.get(index)?.local_key;
        self.current_local_key = Some(key);
        Some(index)
    }

    /// Moves to the next track. The last track stays current.
    pub fn advance_next(&mut self) -> Option<usize> {
        let next = self.next_index()?;
        self.jump_to_key(next)
    }

    /// Moves to the previous track. The first track stays current.
    pub fn retreat_previous(&mut self) -> Option<usize> {
        let previous = self.previous_index()?;
        self.jump_to_key(previous)
    }

    /// Jumps to a track of the queue window.
    pub fn jump_to(&mut self, index: usize) -> Option<usize> { self.jump_to_key(index) }

    /// Shuffles the window entries after the current one; the
    /// current entry and everything before it stay in place. The
    /// server edit shuffles the whole tail, hidden and unloaded
    /// entries included, and the seed keeps shuffles of the same
    /// tail reproducible. Without a current entry the whole
    /// window shuffles.
    pub fn shuffle_upcoming(&mut self, seed: u64) {
        self.shuffle = true;
        let anchor = self.current_local_key;
        match self.current_index() {
            Some(current) => shuffle_tracks(&mut self.entries[current + 1..], seed),
            None => shuffle_tracks(&mut self.entries, seed),
        }
        self.queue_edit(PendingEdit::ShuffleAfter { after_local_key: anchor, seed });
    }

    /// Sets the star flag of every copy of one track in the window.
    pub fn set_starred(&mut self, track_id: &str, starred: bool) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.track.id == track_id {
                entry.track.starred = starred;
                changed = true;
            }
        }
        changed
    }

    /// Queues one local edit and counts it in the edit epoch
    /// queue reads capture: a read that started before this edit
    /// must not merge its page into the edited window.
    fn queue_edit(&mut self, edit: PendingEdit) {
        self.pending_edits.push(edit);
        self.local_edit_epoch = self.local_edit_epoch.wrapping_add(1);
    }

    /// How many local edits this queue has made since it was
    /// built. Reads and acknowledgements never count.
    #[must_use]
    pub fn local_edit_epoch(&self) -> u64 { self.local_edit_epoch }

    /// Queues one server edit behind every edit made before it.
    pub fn push_edit(&mut self, edit: PendingEdit) { self.queue_edit(edit); }

    /// Takes the queued server edits in the order they were made.
    pub fn drain_pending_edits(&mut self) -> Vec<PendingEdit> { std::mem::take(&mut self.pending_edits) }

    #[must_use]
    pub fn has_pending_edits(&self) -> bool { !self.pending_edits.is_empty() }

    /// Drops queued source edits without touching plain track edits.
    /// Entering live mode retires them: a source play or append the
    /// user queued before the station started must not land in the
    /// queue after the radio session ends.
    pub fn retire_source_edits(&mut self) {
        self.pending_edits
            .retain(|edit| !matches!(edit, PendingEdit::PlaySource { .. } | PendingEdit::AppendSource { .. }));
    }

    /// Records the server entry ids an acknowledged edit
    /// created, by their mount-local keys. Only the matching
    /// creation remaps an optimistic row key: the row takes
    /// the key of its server entry id, and the temporary key
    /// stays mapped for edits that still name it. Returns the
    /// row remaps (temp key, row key) for rows that changed,
    /// so a pending position save can follow its entry.
    pub fn apply_created_ids(&mut self, local_keys: &[u64], created_entry_ids: &[u64]) -> Vec<(u64, u64)> {
        // One map pass over the window and the remembered ids
        // serves every created id; a scan per id is quadratic
        // on a batch that appends a whole source.
        let mut key_by_entry: HashMap<u64, u64> = HashMap::new();
        for entry in &self.entries {
            if entry.entry_id > 0 {
                key_by_entry.entry(entry.entry_id).or_insert(entry.local_key);
            }
        }
        for (local_key, entry_id) in &self.resolved_ids {
            key_by_entry.entry(*entry_id).or_insert(*local_key);
        }
        let mut index_by_local: HashMap<u64, usize> = HashMap::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter().enumerate() {
            index_by_local.entry(entry.local_key).or_insert(index);
        }
        let mut remaps: Vec<(u64, u64)> = Vec::new();
        for (local_key, entry_id) in local_keys.iter().zip(created_entry_ids.iter()) {
            let key = if let Some(key) = key_by_entry.get(entry_id) {
                *key
            } else {
                let key = self.fresh_local_key();
                key_by_entry.insert(*entry_id, key);
                key
            };
            self.resolved_ids.insert(*local_key, *entry_id);
            self.resolved_ids.insert(key, *entry_id);
            if let Some(index) = index_by_local.remove(local_key) {
                let entry = &mut self.entries[index];
                entry.local_key = key;
                entry.entry_id = *entry_id;
                index_by_local.insert(key, index);
                if key != *local_key {
                    remaps.push((*local_key, key));
                }
            }
            if self.current_local_key == Some(*local_key) {
                self.current_local_key = Some(key);
            }
        }
        remaps
    }

    /// Drops remembered entry ids that no live entry and no
    /// pending edit names any more.
    pub fn prune_resolved_ids(&mut self) {
        let mut keep: HashSet<u64> = self.entries.iter().map(|entry| entry.local_key).collect();
        for edit in &self.pending_edits {
            keep.extend(edit.referenced_local_keys());
        }
        self.resolved_ids.retain(|local_key, _| keep.contains(local_key));
    }

    /// Replaces the window with one authoritative page: a
    /// recovery read or the answer to a replacing edit. Rows
    /// outside the page leave, and no row stays past the
    /// server total. Keys follow server entry ids only.
    pub fn replace_window(&mut self, page: &MusicQueuePageDto) {
        // A page older than the acknowledged position version was
        // captured before that acknowledgement landed: its current
        // entry predates the acknowledged selection, so adopting
        // it would pair the newer held version with the older
        // entry and persist the rollback on the next save. Such a
        // page keeps the acknowledged current while its rows hold
        // it. Only a conflict recovery (versions cleared first)
        // holds no acknowledged version and adopts any page.
        let page_older = self.server_position_version.is_some_and(|held| page.position_version < held);
        self.server_revision = Some(page.revision);
        // Ordinary replacement reads reconcile monotonically: a
        // page captured before a position write acknowledged must
        // not discard that acknowledgement. Only a conflict
        // recovery (versions cleared first) adopts a lower one.
        self.reconcile_position_version(page.position_version);
        self.total = page.total;
        let by_id = self.key_by_entry_id();
        let previous_current = self.current_local_key;
        self.entries = page
            .entries
            .iter()
            .map(|queued| {
                let local_key = by_id.get(&queued.entry_id).copied().unwrap_or_else(|| self.fresh_local_key());
                QueuedTrack { entry_id: queued.entry_id, local_key, track: queued.track.clone() }
            })
            .collect();
        self.window_offset = page.offset;
        self.browse = None;
        for entry in &self.entries {
            if entry.entry_id > 0 {
                self.resolved_ids.insert(entry.local_key, entry.entry_id);
            }
        }
        let page_current = page.current_entry_id.and_then(|entry_id| {
            self.entries.iter().find(|entry| entry.entry_id == entry_id).map(|entry| entry.local_key)
        });
        let kept_current = previous_current.filter(|key| self.entries.iter().any(|entry| entry.local_key == *key));
        self.current_local_key = if page_older {
            kept_current.or(page_current).or_else(|| self.entries.first().map(|entry| entry.local_key))
        } else {
            page_current.or(kept_current).or_else(|| self.entries.first().map(|entry| entry.local_key))
        };
        if self.entries.is_empty() {
            self.current_local_key = None;
        }
        self.clamp_to_total();
        self.trim_window();
    }

    /// Unions one adjacent or overlapping page of the known
    /// revision into the window. Returns false without any
    /// change for a page of another revision or a disjoint
    /// page. The current entry stays current.
    pub fn merge_extend(&mut self, page: &MusicQueuePageDto) -> bool {
        if !self.union_page(page) {
            return false;
        }
        self.trim_window();
        true
    }

    /// Like `merge_extend`, and keeps the joined tail as part
    /// of the panel browse range. The range slides with the
    /// viewport: its span never exceeds [`MAX_BROWSE_SPAN`].
    pub fn merge_extend_down(&mut self, page: &MusicQueuePageDto) -> bool {
        if !self.union_page(page) {
            return false;
        }
        let hi = self.window_end();
        let lo = (hi.saturating_sub(MAX_BROWSE_SPAN)).max(self.window_offset);
        self.browse = Some((lo, hi));
        self.trim_window();
        true
    }

    /// Like `merge_extend`, and keeps the joined head as part
    /// of the panel browse range. The range slides with the
    /// viewport: its span never exceeds [`MAX_BROWSE_SPAN`].
    pub fn merge_extend_up(&mut self, page: &MusicQueuePageDto) -> bool {
        if !self.union_page(page) {
            return false;
        }
        let lo = self.window_offset;
        let hi = (lo + MAX_BROWSE_SPAN).min(self.window_end());
        self.browse = Some((lo, hi));
        self.trim_window();
        true
    }

    fn union_page(&mut self, page: &MusicQueuePageDto) -> bool {
        if self.server_revision != Some(page.revision) || self.entries.is_empty() {
            return false;
        }
        let page_start = page.offset;
        let page_end = page.offset + page.entries.len();
        let win_start = self.window_offset;
        let win_end = win_start + self.entries.len();
        if page_end < win_start || page_start > win_end {
            return false;
        }
        let by_id = self.key_by_entry_id();
        // Overlapping rows update in place and only the page
        // rows before or after the window enter the vec, so an
        // append never reclones the rows already loaded.
        let mut head: Vec<QueuedTrack> = Vec::new();
        let mut tail: Vec<QueuedTrack> = Vec::new();
        let mut page_keys: Vec<(u64, u64)> = Vec::with_capacity(page.entries.len());
        for (index, queued) in page.entries.iter().enumerate() {
            let position = page_start + index;
            let slot_key = if position >= win_start {
                match self.entries.get(position - win_start) {
                    Some(entry) if entry.entry_id == queued.entry_id => Some(entry.local_key),
                    _ => None,
                }
            } else {
                None
            };
            let local_key = by_id.get(&queued.entry_id).copied().or(slot_key).unwrap_or_else(|| self.fresh_local_key());
            page_keys.push((local_key, queued.entry_id));
            if position < win_start {
                head.push(QueuedTrack { entry_id: queued.entry_id, local_key, track: queued.track.clone() });
            } else if let Some(entry) = self.entries.get_mut(position - win_start) {
                entry.entry_id = queued.entry_id;
                entry.local_key = local_key;
                entry.track = queued.track.clone();
            } else {
                tail.push(QueuedTrack { entry_id: queued.entry_id, local_key, track: queued.track.clone() });
            }
        }
        if !head.is_empty() {
            let mut merged = head;
            merged.extend(std::mem::take(&mut self.entries));
            self.entries = merged;
            self.window_offset = page_start;
        }
        self.entries.extend(tail);
        // Same version fence as the replacing read: an older page
        // names a current from before the acknowledged selection,
        // so it joins rows and total only, never the current.
        let page_older = self.server_position_version.is_some_and(|held| page.position_version < held);
        self.reconcile_position_version(page.position_version);
        self.total = page.total;
        for (local_key, entry_id) in page_keys {
            if entry_id > 0 {
                self.resolved_ids.insert(local_key, entry_id);
            }
        }
        if self.current_local_key.is_none_or(|key| !self.entries.iter().any(|entry| entry.local_key == key)) {
            let page_current = if page_older {
                None
            } else {
                page.current_entry_id.and_then(|entry_id| {
                    self.entries.iter().find(|entry| entry.entry_id == entry_id).map(|entry| entry.local_key)
                })
            };
            self.current_local_key = page_current.or_else(|| self.entries.first().map(|entry| entry.local_key));
        }
        if self.entries.is_empty() {
            self.current_local_key = None;
        }
        self.clamp_to_total();
        true
    }

    /// Keeps the current entry plus one page on either side
    /// and drops the rest of the window at the far end.
    /// Entries inside the browse range stay loaded.
    fn trim_window(&mut self) {
        self.clamp_to_total();
        let Some(current) = self.current_index().map(|index| self.window_offset + index) else { return };
        let lo = current.saturating_sub(QUEUE_WINDOW_PAGE);
        let hi = current + QUEUE_WINDOW_PAGE + 1;
        let (keep_lo, keep_hi) = match self.browse {
            Some((browse_lo, browse_hi)) => (lo.min(browse_lo), hi.max(browse_hi)),
            None => (lo, hi),
        };
        let drop_front = keep_lo.saturating_sub(self.window_offset).min(self.entries.len());
        if drop_front > 0 {
            self.entries.drain(0..drop_front);
            self.window_offset += drop_front;
        }
        let keep = keep_hi.saturating_sub(self.window_offset).min(self.entries.len());
        if self.entries.len() > keep {
            self.entries.truncate(keep);
        }
        self.clamp_to_total();
    }
}

/// Resolves one queued edit to its server form. Returns none
/// while an entry it names has no server id yet.
#[must_use]
pub fn resolve_edit(edit: &PendingEdit, queue: &MusicQueue) -> Option<MusicQueueOp> {
    let entry_id = |local_key: u64| queue.entry_id_for_local_key(local_key);
    match edit {
        PendingEdit::Append { track_ids, .. } => Some(MusicQueueOp::Append { track_ids: track_ids.clone() }),
        PendingEdit::InsertAfter { after_local_key, track_ids, .. } => {
            let resolved_after = match after_local_key {
                None => None,
                Some(key) => Some(entry_id(*key)?),
            };
            Some(MusicQueueOp::InsertAfter { entry_id: resolved_after, track_ids: track_ids.clone() })
        }
        PendingEdit::Remove { local_keys } => {
            let mut entry_ids = Vec::with_capacity(local_keys.len());
            for key in local_keys {
                entry_ids.push(entry_id(*key)?);
            }
            Some(MusicQueueOp::Remove { entry_ids })
        }
        PendingEdit::Move { local_key, after_local_key } => {
            let resolved_after = match after_local_key {
                None => None,
                Some(key) => Some(entry_id(*key)?),
            };
            Some(MusicQueueOp::Move { entry_id: entry_id(*local_key)?, after: resolved_after })
        }
        PendingEdit::Play { track_ids, start_index, .. } => {
            Some(MusicQueueOp::Play { track_ids: track_ids.clone(), start_index: *start_index })
        }
        PendingEdit::PlaySource { source, .. } => Some(MusicQueueOp::PlaySource { source: source.clone() }),
        PendingEdit::AppendSource { source } => Some(MusicQueueOp::AppendSource { source: source.clone() }),
        PendingEdit::RemoveAfter { after_local_key } => {
            let resolved_after = match after_local_key {
                None => None,
                Some(key) => Some(entry_id(*key)?),
            };
            resolved_after.map(|resolved| MusicQueueOp::RemoveAfter { entry_id: resolved })
        }
        PendingEdit::ShuffleAfter { after_local_key, seed } => match after_local_key {
            None => Some(MusicQueueOp::ShuffleAfter { entry_id: None, seed: *seed }),
            Some(key) => {
                entry_id(*key).map(|resolved| MusicQueueOp::ShuffleAfter { entry_id: Some(resolved), seed: *seed })
            }
        },
    }
}

/// Whether one queued edit may ride in a shared ops batch with
/// the independent edits behind it. A move binds the batch
/// revision, and a play or source play writes the current entry
/// through its own intent flow, so those always send alone. A
/// source append also sends alone: it creates server entries
/// without contributing created local keys, so a shared
/// acknowledgement would hand its entry ids to later edits.
#[must_use]
pub fn edit_can_batch(edit: &PendingEdit) -> bool {
    matches!(
        edit,
        PendingEdit::Append { .. }
            | PendingEdit::InsertAfter { .. }
            | PendingEdit::Remove { .. }
            | PendingEdit::RemoveAfter { .. }
            | PendingEdit::ShuffleAfter { .. }
    )
}

/// Whether one edit can change the server current entry or its
/// saved position, so the server checks it against the held
/// position version. Plays always can. Removals and tail edits
/// count conservatively: they are classified after the local
/// edit already moved the local selection, so asking whether
/// they name the local current entry would miss the server
/// current entry they actually take or clear past.
#[must_use]
pub fn edit_may_write_current(edit: &PendingEdit, queue: &MusicQueue) -> bool {
    match edit {
        PendingEdit::Play { .. }
        | PendingEdit::PlaySource { .. }
        | PendingEdit::Move { .. }
        | PendingEdit::Remove { .. }
        | PendingEdit::RemoveAfter { .. }
        | PendingEdit::ShuffleAfter { .. } => true,
        PendingEdit::Append { .. } | PendingEdit::InsertAfter { .. } => false,
        PendingEdit::AppendSource { .. } => queue.total() == 0,
    }
}

/// Takes the next sendable batch from the head of the queued
/// edits. A head that cannot batch sends alone. Batchable edits
/// ride together while each one still resolves against the
/// queue as it stands: an edit naming a fresh entry stops the
/// batch, because its entry id only exists once the creating
/// edit lands. Edits that may write the current entry never
/// share a batch with independent appends, so a rejected
/// position check cannot discard an append behind them. An
/// empty return with a non-empty queue means the head resolves
/// to nothing yet.
#[must_use]
pub fn take_edit_batch(edits: &mut VecDeque<PendingEdit>, queue: &MusicQueue, max: usize) -> Vec<PendingEdit> {
    let mut batch = Vec::new();
    let mut batch_writes_current: Option<bool> = None;
    while batch.len() < max.max(1) {
        let Some(head) = edits.front() else { break };
        if !edit_can_batch(head) {
            if batch.is_empty() {
                if let Some(edit) = edits.pop_front() {
                    batch.push(edit);
                }
            }
            break;
        }
        let writes_current = edit_may_write_current(head, queue);
        if batch_writes_current.is_some_and(|writes| writes != writes_current) {
            break;
        }
        if resolve_edit(head, queue).is_none() {
            break;
        }
        batch_writes_current = Some(writes_current);
        if let Some(edit) = edits.pop_front() {
            batch.push(edit);
        }
    }
    batch
}

/// Fisher-Yates shuffle with a small linear generator. The player
/// only needs a varied order, not a sortable one.
fn shuffle_tracks<T>(tracks: &mut [T], seed: u64) {
    let mut state = if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed };
    for index in (1..tracks.len()).rev() {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let other = ((state >> 33) as usize) % (index + 1);
        tracks.swap(index, other);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> MusicTrackDto {
        MusicTrackDto {
            id: id.to_string(),
            title: format!("Title {id}"),
            artist: Some("Artist".to_string()),
            album: None,
            album_id: None,
            artist_id: None,
            duration_secs: Some(100),
            track_no: None,
            disc_no: None,
            year: None,
            genre: None,
            starred: false,
            rating: 0,
            play_count: 0,
            cover_id: None,
            suffix: Some("mp3".to_string()),
            content_type: Some("audio/mpeg".to_string()),
            bitrate: None,
            cover_url: None,
        }
    }

    fn ids(queue: &MusicQueue) -> Vec<String> { queue.entries().iter().map(|entry| entry.track.id.clone()).collect() }

    #[test]
    fn clearing_server_versions_advances_the_version_generation() {
        let mut queue = MusicQueue::new();
        let at_start = queue.version_generation();
        assert_eq!(at_start, 0);
        queue.fill_missing_server_revision(4);
        queue.fill_missing_position_version(3);
        assert_eq!(queue.server_revision(), Some(4), "an initial fill supplies the missing revision");
        queue.clear_server_versions();
        assert_eq!(queue.version_generation(), at_start + 1, "conflict recovery invalidates older captures");
        assert_eq!(queue.server_revision(), None);
        assert_eq!(queue.server_position_version(), None);
        queue.clear_server_versions();
        assert_eq!(queue.version_generation(), at_start + 2, "every clear advances the generation");
    }

    fn queue_with(list: &[&str], current: usize) -> MusicQueue {
        let mut queue = MusicQueue::new();
        queue.play_now(list.iter().map(|id| track(id)).collect(), current);
        queue
    }

    #[test]
    fn play_next_inserts_after_current_and_starts_an_empty_queue() {
        let mut queue = MusicQueue::new();
        assert_eq!(queue.play_next(track("a")), Some(0));
        assert_eq!(ids(&queue), ["a"]);
        assert_eq!(queue.current_index(), Some(0));

        let mut queue = queue_with(&["a", "b", "c"], 0);
        assert_eq!(queue.play_next(track("x")), Some(1));
        assert_eq!(ids(&queue), ["a", "x", "b", "c"]);
        assert_eq!(queue.current_index(), Some(0));

        let mut queue = queue_with(&["a", "b", "c"], 2);
        assert_eq!(queue.play_next(track("x")), Some(3));
        assert_eq!(ids(&queue), ["a", "b", "c", "x"]);
    }

    #[test]
    fn add_to_queue_appends_and_play_now_clamps_the_current_index() {
        let mut queue = MusicQueue::new();
        assert_eq!(queue.add_to_queue(track("a")), Some(0));
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.add_to_queue(track("b")), Some(1));
        assert_eq!(ids(&queue), ["a", "b"]);
        assert_eq!(queue.current_index(), Some(0));

        let mut queue = queue_with(&["a", "b", "c"], 1);
        assert_eq!(queue.play_now(vec![track("x")], 9), Some(0));
        assert_eq!(queue.play_now(Vec::new(), 0), None);

        let mut queue = queue_with(&["a", "b", "c"], 2);
        assert_eq!(queue.play_now(vec![track("x"), track("y")], 9), Some(1));
        assert_eq!(ids(&queue), ["x", "y"]);
    }

    #[test]
    fn move_track_reorders_and_the_current_index_follows_its_track() {
        let mut queue = queue_with(&["a", "b", "c", "d"], 2);
        assert!(queue.move_track(0, 2));
        assert_eq!(ids(&queue), ["b", "c", "a", "d"]);
        assert_eq!(queue.current_index(), Some(1));

        let mut queue = queue_with(&["a", "b", "c", "d"], 1);
        assert!(queue.move_track(3, 0));
        assert_eq!(ids(&queue), ["d", "a", "b", "c"]);
        assert_eq!(queue.current_index(), Some(2));

        let mut queue = queue_with(&["a", "b", "c"], 1);
        assert!(queue.move_track(1, 0));
        assert_eq!(queue.current_index(), Some(0));
        assert!(!queue.move_track(0, 0));
        assert!(!queue.move_track(0, 3));
        assert!(!queue.move_track(9, 0));
        assert_eq!(ids(&queue), ["b", "a", "c"]);
    }

    #[test]
    fn move_track_to_both_ends_keeps_the_current_index_on_its_track() {
        let mut queue = queue_with(&["a", "b", "c", "d"], 1);
        assert!(queue.move_track(0, 3), "move the head to the tail");
        assert_eq!(ids(&queue), ["b", "c", "d", "a"]);
        assert_eq!(queue.current_index(), Some(0), "current b slid down one");

        let mut queue = queue_with(&["a", "b", "c", "d"], 2);
        assert!(queue.move_track(3, 0), "move the tail to the head");
        assert_eq!(ids(&queue), ["d", "a", "b", "c"]);
        assert_eq!(queue.current_index(), Some(3), "current c slid up one");

        let mut queue = queue_with(&["a", "b", "c", "d"], 0);
        assert!(queue.move_track(0, 3), "move the current track itself");
        assert_eq!(ids(&queue), ["b", "c", "d", "a"]);
        assert_eq!(queue.current_index(), Some(3), "the current index follows its track");

        let mut queue = queue_with(&["a", "b", "c", "d"], 3);
        assert!(queue.move_track(3, 0));
        assert_eq!(queue.current_index(), Some(0));
    }

    #[test]
    fn remove_at_keeps_the_current_track_or_advances_past_it() {
        let mut queue = queue_with(&["a", "b", "c", "d"], 1);
        assert_eq!(queue.remove_at(0).map(|track| track.id), Some("a".to_string()));
        assert_eq!(ids(&queue), ["b", "c", "d"]);
        assert_eq!(queue.current_index(), Some(0), "current b shifted down");

        let mut queue = queue_with(&["a", "b", "c", "d"], 1);
        assert_eq!(queue.remove_at(1).map(|track| track.id), Some("b".to_string()));
        assert_eq!(ids(&queue), ["a", "c", "d"]);
        assert_eq!(queue.current_index(), Some(1), "next track c becomes current");
        assert_eq!(queue.current_track().map(|track| track.id.as_str()), Some("c"));

        let mut queue = queue_with(&["a", "b", "c", "d"], 3);
        assert!(queue.remove_at(3).is_some());
        assert_eq!(queue.current_index(), Some(2), "removing the last current falls back to the previous");

        let mut queue = queue_with(&["a", "b", "c"], 0);
        assert!(queue.remove_at(2).is_some());
        assert_eq!(queue.current_index(), Some(0), "removing after the current leaves it in place");
        assert_eq!(queue.remove_at(9), None, "out of range removes nothing");
        assert_eq!(ids(&queue), ["a", "b"]);

        let mut queue = queue_with(&["a"], 0);
        assert!(queue.remove_at(0).is_some());
        assert_eq!(queue.current_index(), None, "the only track removed ends currentless");
        assert!(queue.is_empty());
    }

    #[test]
    fn clear_upcoming_drops_only_tracks_after_the_current_one() {
        let mut queue = queue_with(&["a", "b", "c", "d"], 1);
        assert_eq!(queue.clear_upcoming(), 2);
        assert_eq!(ids(&queue), ["a", "b"], "played and current tracks stay");
        assert_eq!(queue.current_index(), Some(1));
        assert_eq!(queue.clear_upcoming(), 0, "nothing upcoming left to drop");

        let mut queue = queue_with(&["a", "b"], 1);
        assert_eq!(queue.clear_upcoming(), 0, "the last track has nothing after it");
        assert_eq!(ids(&queue), ["a", "b"]);

        let mut empty = MusicQueue::new();
        assert_eq!(empty.clear_upcoming(), 0);
    }

    #[test]
    fn alt_move_target_only_moves_inside_the_queue_with_alt() {
        assert_eq!(alt_move_target(2, "ArrowUp", true, 5), Some(1));
        assert_eq!(alt_move_target(2, "ArrowDown", true, 5), Some(3));
        assert_eq!(alt_move_target(0, "ArrowUp", true, 5), None, "the head cannot move up");
        assert_eq!(alt_move_target(4, "ArrowDown", true, 5), None, "the tail cannot move down");
        assert_eq!(alt_move_target(2, "ArrowUp", false, 5), None, "plain arrows do not reorder");
        assert_eq!(alt_move_target(2, "ArrowLeft", true, 5), None);
        assert_eq!(alt_move_target(5, "ArrowDown", true, 5), None, "outside the queue");
        assert_eq!(alt_move_target(0, "ArrowDown", true, 0), None, "empty queue");
    }

    #[test]
    fn next_and_previous_stay_put_at_both_ends() {
        let mut queue = queue_with(&["a", "b"], 0);
        assert_eq!(queue.previous_index(), None);
        assert_eq!(queue.retreat_previous(), None);
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.next_index(), Some(1));
        assert_eq!(queue.advance_next(), Some(1));
        assert_eq!(queue.next_index(), None);
        assert_eq!(queue.advance_next(), None);
        assert_eq!(queue.current_index(), Some(1));
        assert_eq!(queue.retreat_previous(), Some(0));

        let mut empty = MusicQueue::new();
        assert_eq!(empty.advance_next(), None);
        assert_eq!(empty.retreat_previous(), None);
        assert_eq!(empty.jump_to(0), None);
        assert_eq!(queue.jump_to(9), None);
        assert_eq!(queue.jump_to(1), Some(1));
    }

    #[test]
    fn shuffle_upcoming_shuffles_only_the_tail_for_a_fixed_seed() {
        let mut queue = queue_with(&["a", "b", "c", "d", "e"], 2);
        queue.shuffle_upcoming(42);
        assert_eq!(ids(&queue), ["a", "b", "c", "e", "d"], "seed 42 turns the tail [d, e] into [e, d]");
        assert_eq!(queue.current_index(), Some(2), "the current entry stays in place");
        assert_eq!(queue.current_track().map(|track| track.id.as_str()), Some("c"));
        assert!(queue.is_shuffle());

        let mut again = queue_with(&["a", "b", "c", "d", "e"], 2);
        again.shuffle_upcoming(42);
        assert_eq!(ids(&again), ids(&queue), "the same seed shuffles the same tail the same way");
    }

    #[test]
    fn shuffle_after_resolves_to_the_server_op_on_the_current_entry() {
        let page = MusicQueuePageDto {
            revision: 4,
            total: 5,
            current_entry_id: Some(13),
            current_index: Some(2),
            position_ms: 0,
            offset: 0,
            limit: 100,
            entries: [11, 12, 13, 14, 15]
                .iter()
                .zip(["a", "b", "c", "d", "e"])
                .map(|(entry_id, id)| shared::model::MusicQueueEntryDto { entry_id: *entry_id, track: track(id) })
                .collect(),
            position_version: 0,
        };
        let mut queue = MusicQueue::restore_window(&page);
        queue.shuffle_upcoming(42);
        assert_eq!(ids(&queue), ["a", "b", "c", "e", "d"]);
        let edits = queue.drain_pending_edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(resolve_edit(&edits[0], &queue), Some(MusicQueueOp::ShuffleAfter { entry_id: Some(13), seed: 42 }));
    }

    #[test]
    fn clear_upcoming_reaches_entries_outside_the_window() {
        let page = MusicQueuePageDto {
            revision: 1,
            total: 250,
            current_entry_id: Some(51),
            current_index: Some(50),
            position_ms: 0,
            offset: 0,
            limit: 100,
            entries: (1..=100u64)
                .map(|entry_id| shared::model::MusicQueueEntryDto { entry_id, track: track(&format!("t{entry_id}")) })
                .collect(),
            position_version: 0,
        };
        let mut queue = MusicQueue::restore_window(&page);
        assert!(queue.upcoming_beyond_window(), "150 entries sit past the loaded window");
        assert_eq!(queue.clear_upcoming(), 49, "only the loaded tail leaves the window");
        assert_eq!(queue.entries().len(), 51);
        assert_eq!(queue.total(), 51, "the server tail is gone, so the total is exact");
        assert!(!queue.upcoming_beyond_window());
        let edits = queue.drain_pending_edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(resolve_edit(&edits[0], &queue), Some(MusicQueueOp::RemoveAfter { entry_id: 51 }));
    }

    #[test]
    fn window_edge_prefetch_and_past_window_moves_report_exact_pages() {
        let page = |offset: usize, count: usize, total: usize, current_entry_id: u64| MusicQueuePageDto {
            revision: 1,
            total,
            current_entry_id: Some(current_entry_id),
            current_index: Some((current_entry_id as usize - 1).saturating_sub(offset)),
            position_ms: 0,
            offset,
            limit: 100,
            entries: (0..count)
                .map(|index| shared::model::MusicQueueEntryDto {
                    entry_id: (offset + index + 1) as u64,
                    track: track(&format!("t{}", offset + index + 1)),
                })
                .collect(),
            position_version: 0,
        };

        let near_end = MusicQueue::restore_window(&page(0, 100, 250, 96));
        assert_eq!(near_end.edge_prefetch(), Some(WindowFetch::NextPage(100)));
        assert!(!near_end.can_advance_past_window());

        let mut at_end = MusicQueue::restore_window(&page(0, 100, 250, 100));
        assert_eq!(at_end.current_index(), Some(99));
        assert!(at_end.can_advance_past_window());
        assert_eq!(at_end.advance_next(), None, "the next entry is not loaded yet");
        assert!(at_end.merge_extend(&page(100, 100, 250, 100)));
        assert_eq!(at_end.window_offset(), 0);
        assert_eq!(at_end.entries().len(), 200, "the adjacent page joins the window");
        assert_eq!(at_end.advance_next(), Some(100));
        assert_eq!(at_end.current_entry_id(), Some(101));
        assert_eq!(at_end.edge_prefetch(), None);

        let near_start = MusicQueue::restore_window(&page(100, 100, 250, 106));
        assert_eq!(near_start.edge_prefetch(), Some(WindowFetch::PreviousPage(0)));
        assert!(!near_start.can_retreat_past_window());

        let mut at_start = MusicQueue::restore_window(&page(100, 100, 250, 101));
        assert!(at_start.can_retreat_past_window());
        assert_eq!(at_start.retreat_previous(), None, "the previous entry is not loaded yet");
        assert!(at_start.merge_extend(&page(0, 100, 250, 101)));
        assert_eq!(at_start.window_offset(), 0);
        assert_eq!(at_start.retreat_previous(), Some(99));
        assert_eq!(at_start.current_entry_id(), Some(100));

        let middle = MusicQueue::restore_window(&page(0, 100, 250, 51));
        assert_eq!(middle.edge_prefetch(), None, "a current entry far from both edges fetches nothing");

        let last = MusicQueue::restore_window(&page(150, 100, 250, 250));
        assert_eq!(last.edge_prefetch(), None, "the queue end has no next page");
        assert!(!last.can_advance_past_window());
    }

    #[test]
    fn scrobble_threshold_is_half_the_duration_capped_at_240_seconds() {
        assert_eq!(scrobble_threshold_secs(Some(0)), 240);
        assert_eq!(scrobble_threshold_secs(None), 240);
        assert_eq!(scrobble_threshold_secs(Some(100)), 50);
        assert_eq!(scrobble_threshold_secs(Some(480)), 240);
        assert_eq!(scrobble_threshold_secs(Some(600)), 240);
        assert_eq!(scrobble_threshold_secs(Some(101)), 51);
        assert!(!should_scrobble(49.0, Some(100)));
        assert!(should_scrobble(50.0, Some(100)));
        assert!(!should_scrobble(239.0, Some(600)));
        assert!(should_scrobble(240.0, Some(600)));
        assert!(!should_scrobble(239.0, Some(0)));
        assert!(should_scrobble(240.0, Some(0)));
        assert!(!should_scrobble(f64::NAN, Some(100)));
    }

    #[test]
    fn position_debouncer_coalesces_burst_saves_into_the_latest_one() {
        let mut debouncer = PositionSyncDebouncer::new();
        let first = PositionSave { local_key: 3, track_id: "song-3".to_string(), position_ms: 0 };
        let second = PositionSave { local_key: 3, track_id: "song-3".to_string(), position_ms: 5000 };
        debouncer.schedule(first.clone(), 1000);
        assert_eq!(debouncer.pending(), Some(&first));
        assert_eq!(debouncer.take_due(2999), None);
        debouncer.schedule(second.clone(), 2000);
        assert_eq!(debouncer.due_at_ms(), 4000);
        assert_eq!(debouncer.take_due(3000), None);
        assert_eq!(debouncer.take_due(4000), Some(second.clone()));
        assert_eq!(debouncer.take_due(9000), None);
        assert_eq!(debouncer.pending(), None);
    }

    #[test]
    fn restore_window_takes_the_page_tracks_the_current_entry_and_the_revision() {
        let saved = MusicQueuePageDto {
            revision: 3,
            total: 2,
            current_entry_id: Some(20),
            current_index: Some(1),
            position_ms: 12000,
            offset: 0,
            limit: 100,
            entries: vec![
                shared::model::MusicQueueEntryDto { entry_id: 10, track: track("b") },
                shared::model::MusicQueueEntryDto { entry_id: 20, track: track("a") },
            ],
            position_version: 0,
        };
        let queue = MusicQueue::restore_window(&saved);
        assert_eq!(ids(&queue), ["b", "a"]);
        assert_eq!(queue.current_index(), Some(1));
        assert_eq!(queue.current_track().map(|track| track.id.as_str()), Some("a"));
        assert_eq!(queue.current_entry_id(), Some(20));
        assert_eq!(queue.server_revision(), Some(3));
        assert_eq!(queue.total(), 2);
        assert_eq!(queue.window_offset(), 0);
        assert!(!queue.has_pending_edits(), "a restored page queues no edits");

        let no_current = MusicQueue::restore_window(&MusicQueuePageDto {
            entries: vec![shared::model::MusicQueueEntryDto { entry_id: 7, track: track("a") }],
            total: 1,
            limit: 100,
            ..Default::default()
        });
        assert_eq!(ids(&no_current), ["a"]);
        assert_eq!(no_current.current_index(), Some(0));

        let empty = MusicQueue::restore_window(&MusicQueuePageDto::default());
        assert!(empty.is_empty());
        assert_eq!(empty.current_index(), None);
        assert_eq!(empty.current_track(), None);
    }

    #[test]
    fn window_merge_joins_adjacent_pages_keeps_local_keys_and_trims_far_entries() {
        let page_of = |offset: usize, specs: &[(u64, &str)], total: usize, current: Option<u64>| MusicQueuePageDto {
            revision: 1,
            total,
            current_entry_id: current,
            current_index: current.map(|_| offset),
            position_ms: 0,
            offset,
            limit: 100,
            entries: specs
                .iter()
                .map(|(entry_id, id)| shared::model::MusicQueueEntryDto { entry_id: *entry_id, track: track(id) })
                .collect(),
            position_version: 0,
        };
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b"), (3, "c")], 10, Some(2)));
        assert_eq!(ids(&queue), ["a", "b", "c"]);
        assert_eq!(queue.current_index(), Some(1));
        let key_b = queue.entries()[1].local_key;

        assert!(queue.merge_extend(&page_of(3, &[(4, "d"), (5, "e"), (6, "f")], 10, Some(2))));
        assert_eq!(ids(&queue), ["a", "b", "c", "d", "e", "f"], "an adjacent page extends the window");
        assert_eq!(queue.window_offset(), 0);
        assert_eq!(queue.entries()[1].local_key, key_b, "known entries keep their local keys");
        assert_eq!(queue.current_entry_id(), Some(2));

        let mut overlapping = page_of(2, &[(3, "c2"), (4, "d")], 10, Some(2));
        overlapping.entries[0].track.title = "Renamed C".to_string();
        assert!(queue.merge_extend(&overlapping));
        assert_eq!(ids(&queue), ["a", "b", "c2", "d", "e", "f"], "an overlapping page replaces its tracks in place");
        assert_eq!(queue.entries()[2].track.title, "Renamed C");

        queue.replace_window(&page_of(20, &[(21, "z")], 30, Some(21)));
        assert_eq!(ids(&queue), ["z"], "a disjoint page replaces the window");
        assert_eq!(queue.window_offset(), 20);

        let specs: Vec<(u64, String)> = (1..=250).map(|id| (id, format!("t{id}"))).collect();
        let mut wide = MusicQueuePageDto {
            revision: 2,
            total: 250,
            current_entry_id: Some(200),
            current_index: Some(199),
            position_ms: 0,
            offset: 0,
            limit: 500,
            entries: specs
                .iter()
                .map(|(entry_id, id)| shared::model::MusicQueueEntryDto { entry_id: *entry_id, track: track(id) })
                .collect(),
            position_version: 0,
        };
        wide.limit = 500;
        let queue = MusicQueue::restore_window(&wide);
        assert_eq!(queue.window_offset(), 99, "the window starts one page before the current entry");
        assert_eq!(queue.entries().len(), 151, "entries past one page after the current entry trim away");
        assert_eq!(queue.entries()[0].entry_id, 100);
        assert_eq!(queue.entries()[150].entry_id, 250);
        assert_eq!(queue.current_index(), Some(100));
        assert_eq!(queue.current_entry_id(), Some(200));
    }

    #[test]
    fn seek_coalescer_adds_burst_deltas_into_one_due_seek() {
        let mut coalescer = SeekCoalescer::new();
        assert!(!coalescer.is_active());
        assert_eq!(coalescer.pending_delta(), 0.0);
        assert_eq!(coalescer.take_due(1000), None);

        coalescer.push(5.0, 1000);
        assert!(coalescer.is_active());
        assert_eq!(coalescer.pending_delta(), 5.0);
        assert_eq!(coalescer.due_at_ms(), 1400);
        coalescer.push(5.0, 1200);
        coalescer.push(-5.0, 1300);
        assert_eq!(coalescer.pending_delta(), 5.0);
        assert_eq!(coalescer.due_at_ms(), 1400, "repeated keys do not extend the window");
        assert_eq!(coalescer.take_due(1399), None);
        assert_eq!(coalescer.take_due(1400), Some(5.0));
        assert!(!coalescer.is_active());
        assert_eq!(coalescer.pending_delta(), 0.0);
        assert_eq!(coalescer.take_due(5000), None);

        coalescer.push(-5.0, 5000);
        assert_eq!(coalescer.due_at_ms(), 5400, "a later burst opens a fresh window");
        assert_eq!(coalescer.take_due(5400), Some(-5.0));

        coalescer.push(5.0, 6000);
        coalescer.push(-5.0, 6100);
        assert_eq!(coalescer.take_due(6400), Some(0.0), "a cancelling burst reports zero");

        coalescer.push(5.0, 7000);
        coalescer.cancel();
        assert!(!coalescer.is_active());
        assert_eq!(coalescer.take_due(7400), None);
    }

    #[test]
    fn keyboard_actions_and_time_format_use_exact_values() {
        let plain = |key: &str, shift: bool| player_key_action_with_modifiers(key, shift, false, false, false, true);
        assert_eq!(plain(" ", false), Some(PlayerKeyAction::TogglePlay));
        assert_eq!(plain("ArrowLeft", true), Some(PlayerKeyAction::PreviousTrack));
        assert_eq!(plain("ArrowRight", true), Some(PlayerKeyAction::NextTrack));
        assert_eq!(plain("ArrowLeft", false), Some(PlayerKeyAction::SeekBySecs(-5)));
        assert_eq!(plain("ArrowRight", false), Some(PlayerKeyAction::SeekBySecs(5)));
        assert_eq!(plain("m", false), Some(PlayerKeyAction::ToggleMute));
        assert_eq!(plain("M", true), Some(PlayerKeyAction::ToggleMute));
        assert_eq!(plain("x", false), None);

        assert_eq!(format_track_time(0.0), "0:00");
        assert_eq!(format_track_time(-3.0), "0:00");
        assert_eq!(format_track_time(f64::INFINITY), "0:00");
        assert_eq!(format_track_time(65.9), "1:05");
        assert_eq!(format_track_time(600.0), "10:00");
        assert_eq!(format_track_time(3661.0), "1:01:01");
    }

    #[test]
    fn queue_limit_rejects_inserts_and_replacement_past_the_server_cap() {
        assert_eq!(MAX_QUEUE_ENTRIES, 5000);
        let mut queue = MusicQueue::new();
        let at_cap: Vec<MusicTrackDto> = (0..MAX_QUEUE_ENTRIES).map(|index| track(&format!("t{index}"))).collect();
        assert_eq!(queue.play_now(at_cap, 0), Some(0));
        assert_eq!(queue.entries().len(), MAX_QUEUE_ENTRIES);
        assert_eq!(queue.add_to_queue(track("overflow")), None, "insert at the cap is rejected");
        assert_eq!(queue.play_next(track("overflow")), None, "play next at the cap is rejected");
        assert_eq!(queue.entries().len(), MAX_QUEUE_ENTRIES);
        assert_eq!(
            queue.entries().last().map(|last| last.track.id.as_str()),
            Some("t4999"),
            "the queue stays untouched"
        );

        let over_cap: Vec<MusicTrackDto> = (0..=MAX_QUEUE_ENTRIES).map(|index| track(&format!("t{index}"))).collect();
        assert_eq!(queue.play_now(over_cap.clone(), 7), None, "a replacement over the cap is rejected");
        assert_eq!(queue.current_index(), Some(0), "the current index survives a rejected replacement");
        assert_eq!(queue.entries().len(), MAX_QUEUE_ENTRIES);

        let mut almost = MusicQueue::new();
        let below_cap: Vec<MusicTrackDto> =
            (0..MAX_QUEUE_ENTRIES - 1).map(|index| track(&format!("t{index}"))).collect();
        assert_eq!(almost.play_now(below_cap, 0), Some(0));
        assert_eq!(almost.add_to_queue(track("last")), Some(MAX_QUEUE_ENTRIES - 1), "one below the cap still accepts");
        assert_eq!(almost.entries().len(), MAX_QUEUE_ENTRIES);
    }

    #[test]
    fn edits_build_server_ops_with_resolved_entry_ids() {
        let mut queue = queue_with(&["a", "b", "c"], 0);
        let edits = queue.drain_pending_edits();
        assert_eq!(edits.len(), 1, "play_now queues one play edit");
        assert_eq!(
            edits[0],
            PendingEdit::Play {
                local_keys: edits[0].created_local_keys().to_vec(),
                track_ids: vec!["a".to_string(), "b".to_string(), "c".to_string()],
                start_index: 0,
            }
        );
        assert_eq!(
            resolve_edit(&edits[0], &queue),
            Some(MusicQueueOp::Play {
                track_ids: vec!["a".to_string(), "b".to_string(), "c".to_string()],
                start_index: 0,
            })
        );
        queue.apply_created_ids(edits[0].created_local_keys(), &[10, 11, 12]);
        assert_eq!(queue.entry_id_for_local_key(queue.entries()[0].local_key), Some(10));
        assert_eq!(queue.current_entry_id(), Some(10));

        assert_eq!(queue.add_to_queue(track("d")), Some(3));
        let edits = queue.drain_pending_edits();
        assert_eq!(resolve_edit(&edits[0], &queue), Some(MusicQueueOp::Append { track_ids: vec!["d".to_string()] }));
        queue.apply_created_ids(edits[0].created_local_keys(), &[13]);

        assert_eq!(queue.play_next(track("x")), Some(1));
        let edits = queue.drain_pending_edits();
        assert_eq!(
            resolve_edit(&edits[0], &queue),
            Some(MusicQueueOp::InsertAfter { entry_id: Some(10), track_ids: vec!["x".to_string()] }),
            "play next inserts after the current entry id"
        );
        queue.apply_created_ids(edits[0].created_local_keys(), &[14]);

        assert!(queue.move_track(0, 2));
        assert_eq!(ids(&queue), ["x", "b", "a", "c", "d"]);
        let edits = queue.drain_pending_edits();
        let after_key = queue.entries()[1].local_key;
        assert_eq!(
            resolve_edit(&edits[0], &queue),
            Some(MusicQueueOp::Move { entry_id: 10, after: queue.entry_id_for_local_key(after_key) }),
            "a move names the moved entry and its new predecessor"
        );

        assert!(queue.remove_at(1).is_some());
        let edits = queue.drain_pending_edits();
        assert_eq!(resolve_edit(&edits[0], &queue), Some(MusicQueueOp::Remove { entry_ids: vec![11] }));

        assert_eq!(queue.current_index(), Some(1), "the current entry a followed its move");
        assert_eq!(queue.clear_upcoming(), 2);
        assert_eq!(ids(&queue), ["x", "a"]);
        let edits = queue.drain_pending_edits();
        assert_eq!(
            resolve_edit(&edits[0], &queue),
            Some(MusicQueueOp::RemoveAfter { entry_id: 10 }),
            "clear upcoming removes every entry after the current one on the server"
        );
    }

    #[test]
    fn edits_on_an_empty_queue_play_instead_of_appending() {
        let mut queue = MusicQueue::new();
        assert_eq!(queue.add_to_queue(track("a")), Some(0));
        let edits = queue.drain_pending_edits();
        assert_eq!(edits.len(), 1);
        assert!(matches!(edits[0], PendingEdit::Play { .. }), "the first entry sets the server current");
        assert_eq!(queue.current_index(), Some(0));
    }

    #[test]
    fn heard_tracker_counts_continuous_playback_but_never_seek_jumps() {
        let mut tracker = HeardTracker::new();
        assert_eq!(tracker.heard_secs(), 0.0);
        assert_eq!(tracker.observe(0.0, true, false), 0.0, "the first reading only anchors");
        assert_eq!(tracker.observe(0.25, true, false), 0.25);
        assert_eq!(tracker.observe(0.5, true, false), 0.5);
        assert_eq!(tracker.observe(90.0, true, false), 0.5, "a seek jump adds no heard time");
        assert_eq!(tracker.observe(90.25, true, false), 0.75);
        assert!(!should_scrobble(0.75, Some(120)), "seeking near the end must not scrobble a 120 second track");
        assert_eq!(tracker.observe(95.0, false, false), 0.75, "movement while paused adds nothing");
        assert_eq!(tracker.observe(100.0, true, true), 0.75, "a position preview adds nothing");
        tracker.sync(10.0);
        assert_eq!(tracker.observe(10.25, true, false), 1.0, "playback after a synced seek counts again");
        assert_eq!(tracker.observe(5.0, true, false), 1.0, "a backwards jump adds nothing");
        tracker.reset();
        assert_eq!(tracker.heard_secs(), 0.0);
        assert_eq!(tracker.observe(5.0, true, false), 0.0, "after a reset the first reading anchors again");

        let mut full = HeardTracker::new();
        for step in 0..=16 {
            full.observe(f64::from(step) * 0.25, true, false);
        }
        assert_eq!(full.heard_secs(), 4.0, "a fully played four second track hears four seconds");
        assert!(should_scrobble(full.heard_secs(), Some(4)));
    }

    #[test]
    fn modifier_chords_and_trackless_keys_never_become_player_actions() {
        let with_track = |key: &str, shift: bool, alt: bool, ctrl: bool, meta: bool| {
            player_key_action_with_modifiers(key, shift, alt, ctrl, meta, true)
        };
        assert_eq!(with_track("ArrowLeft", false, true, false, false), None, "Alt+Left stays browser Back");
        assert_eq!(with_track("ArrowRight", true, true, false, false), None, "Alt+Shift+Right stays ignored");
        assert_eq!(with_track("ArrowLeft", false, false, true, false), None, "Ctrl+Left stays ignored");
        assert_eq!(with_track(" ", false, false, false, true), None, "Meta+Space stays ignored");
        assert_eq!(with_track("m", false, true, false, false), None, "Alt+M stays ignored");
        assert_eq!(with_track("ArrowLeft", true, false, false, false), Some(PlayerKeyAction::PreviousTrack));
        assert_eq!(with_track("ArrowRight", false, false, false, false), Some(PlayerKeyAction::SeekBySecs(5)));

        let without_track =
            |key: &str, shift: bool| player_key_action_with_modifiers(key, shift, false, false, false, false);
        assert_eq!(without_track(" ", false), None, "Space scrolls the page while no track is loaded");
        assert_eq!(without_track("ArrowLeft", false), None);
        assert_eq!(without_track("ArrowRight", true), None);
        assert_eq!(without_track("m", false), Some(PlayerKeyAction::ToggleMute), "mute needs no track");
    }

    #[test]
    fn a_clock_step_back_keeps_due_work_pending() {
        let mut debouncer = PositionSyncDebouncer::new();
        let save = PositionSave { local_key: 1, track_id: "song-1".to_string(), position_ms: 0 };
        debouncer.schedule(save.clone(), 10_000);
        assert_eq!(debouncer.take_due(5_000), None, "an early reading takes nothing");
        assert_eq!(debouncer.pending(), Some(&save), "the save stays pending for a rearm");
        assert_eq!(debouncer.due_at_ms(), 12_000);
        assert_eq!(debouncer.take_due(12_000), Some(save));

        let mut coalescer = SeekCoalescer::new();
        coalescer.push(5.0, 10_000);
        assert_eq!(coalescer.take_due(5_000), None);
        assert!(coalescer.is_active(), "the burst stays open for a rearm");
        assert_eq!(coalescer.pending_delta(), 5.0);
        assert_eq!(coalescer.take_due(10_400), Some(5.0));
    }

    #[test]
    fn restore_guard_retries_failures_and_settles_on_success() {
        let mut guard = RestoreGuard::new();
        assert!(!guard.is_done());
        assert!(!guard.is_in_flight());
        let first = guard.begin(7);
        assert_eq!(first, Some(1));
        assert_eq!(guard.begin(7), None, "one restore runs at a time");
        assert!(!guard.succeed(99), "a foreign generation settles nothing");
        assert!(guard.fail(1), "the first failure may retry");
        assert!(!guard.is_in_flight());
        assert!(!guard.is_done(), "a failed restore stays retryable");

        let second = guard.begin(7);
        assert_eq!(second, Some(2));
        assert!(guard.fail(2));
        let third = guard.begin(7);
        assert_eq!(third, Some(3));
        assert!(!guard.fail(3), "the third failure stops retrying");
        assert_eq!(guard.begin(7), None, "an exhausted guard stays closed");

        let mut empty_ok = RestoreGuard::new();
        let gen = empty_ok.begin(0);
        assert_eq!(gen, Some(1));
        assert!(empty_ok.succeed(1), "a successful empty answer settles the guard");
        assert!(empty_ok.is_done());
        assert_eq!(empty_ok.begin(0), None, "a settled guard never restarts");
    }

    #[test]
    fn restore_guard_retry_arm_clears_when_the_timer_fires_or_the_sequence_gives_up() {
        let mut guard = RestoreGuard::new();
        assert!(!guard.retry_armed(), "no retry is armed before the first failure");
        assert_eq!(guard.begin(7), Some(1));
        assert!(guard.fail(1), "the first failure may retry");
        guard.arm_retry();
        assert!(guard.retry_armed(), "the armed retry blocks the writer read");
        guard.retry_fired();
        assert!(!guard.retry_armed(), "a fired timer clears the slot before the next attempt starts");
        assert_eq!(guard.begin(7), Some(2));
        assert!(guard.fail(2), "the second failure may retry");
        guard.arm_retry();
        assert!(guard.retry_armed());
        guard.retry_fired();
        assert_eq!(guard.begin(7), Some(3));
        assert!(!guard.fail(3), "the third failure gives up");
        assert!(!guard.retry_armed(), "giving up leaves no armed retry behind");
        assert!(guard.is_done());

        let mut cancelled = RestoreGuard::new();
        assert_eq!(cancelled.begin(7), Some(1));
        assert!(cancelled.fail(1));
        cancelled.arm_retry();
        assert!(cancelled.retry_armed());
        assert!(cancelled.cancel_sequence(), "a local edit cancels the armed sequence");
        assert!(!cancelled.retry_armed(), "cancelling clears the armed retry");
    }

    #[test]
    fn a_position_save_sends_only_for_the_still_current_entry() {
        let save = PositionSave { local_key: 7, track_id: "song-7".to_string(), position_ms: 42_000 };
        assert!(position_save_is_current(&save, Some(7), Some("song-7")), "the scheduled entry and track are current");
        assert!(
            !position_save_is_current(&save, Some(7), Some("song-9")),
            "a replacement track under the same entry makes the save stale"
        );
        assert!(!position_save_is_current(&save, Some(9), Some("song-7")), "a newer selection makes the save stale");
        assert!(!position_save_is_current(&save, None, None), "no current entry sends nothing");
        assert!(!position_save_is_current(&save, Some(7), None), "no current track sends nothing");
    }

    #[test]
    fn restore_sequence_keeps_the_first_revision_across_retries() {
        let mut guard = RestoreGuard::new();
        assert_eq!(guard.sequence_revision(), None, "no sequence before the first attempt");
        let first = guard.begin(3);
        assert_eq!(first, Some(1));
        assert_eq!(guard.sequence_revision(), Some(3), "the first attempt stores its revision");
        assert!(guard.fail(1), "the first failure may retry");
        assert_eq!(guard.sequence_revision(), Some(3), "a failure keeps the sequence revision");

        // The queue was edited between attempts: the retry still
        // reports the original revision, so the engine sees the
        // edit and cancels instead of restoring over it.
        let second = guard.begin(4);
        assert_eq!(second, Some(2));
        assert_eq!(guard.sequence_revision(), Some(3), "a retry never recaptures the edited revision");
        assert!(guard.cancel(2), "the edited sequence cancels on its attempt");
        assert!(guard.is_done(), "a cancelled sequence settles the guard");
        assert_eq!(guard.sequence_revision(), None, "cancelling clears the sequence");
        assert_eq!(guard.begin(4), None, "a cancelled guard never restarts");
        assert!(!guard.succeed(2), "a late answer of the cancelled attempt settles nothing");
    }

    #[test]
    fn restore_sequence_cancels_from_a_local_edit() {
        let mut guard = RestoreGuard::new();
        assert!(!guard.cancel_sequence(), "no open sequence, nothing to cancel");
        let first = guard.begin(5);
        assert_eq!(first, Some(1));
        assert!(guard.fail(1), "the first failure may retry");
        assert!(guard.cancel_sequence(), "the edit between attempts cancels the open sequence");
        assert!(guard.is_done(), "the cancelled sequence settles the guard");
        assert_eq!(guard.sequence_revision(), None, "cancelling clears the sequence");
        assert_eq!(guard.begin(6), None, "a cancelled guard never restarts");
        assert!(!guard.cancel_sequence(), "a settled guard has no sequence left");
    }

    #[test]
    fn source_edits_resolve_without_local_entries() {
        let queue = MusicQueue::new();
        let source = MusicQueueSourceDto {
            source: "album".to_string(),
            id: "al-1".to_string(),
            start_index: Some(1),
            shuffle_seed: Some(42),
        };
        let play = PendingEdit::PlaySource { source: source.clone(), intent: 9 };
        assert!(play.created_local_keys().is_empty(), "a source play creates no local entries");
        assert_eq!(
            resolve_edit(&play, &queue),
            Some(MusicQueueOp::PlaySource { source: source.clone() }),
            "a source play resolves with no server ids known"
        );
        let append = PendingEdit::AppendSource { source: source.clone() };
        assert_eq!(
            resolve_edit(&append, &queue),
            Some(MusicQueueOp::AppendSource { source }),
            "a source append resolves with no server ids known"
        );
    }

    fn page_of(
        offset: usize,
        specs: &[(u64, &str)],
        total: usize,
        revision: u64,
        current: Option<u64>,
    ) -> MusicQueuePageDto {
        MusicQueuePageDto {
            revision,
            total,
            current_entry_id: current,
            current_index: None,
            position_ms: 0,
            offset,
            limit: 100,
            entries: specs
                .iter()
                .map(|(entry_id, id)| shared::model::MusicQueueEntryDto { entry_id: *entry_id, track: track(id) })
                .collect(),
            position_version: 0,
        }
    }

    #[test]
    fn merge_never_reuses_a_local_key_from_a_different_entry() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 2, 1, Some(1)));
        let key_a = queue.entries()[0].local_key;
        let key_b = queue.entries()[1].local_key;
        // Another client inserted X at the front; the slot A held
        // now holds X, but X must not inherit A's key.
        queue.replace_window(&page_of(0, &[(9, "x"), (1, "a"), (2, "b")], 3, 2, Some(1)));
        assert_eq!(ids(&queue), ["x", "a", "b"]);
        assert_ne!(queue.entries()[0].local_key, key_a, "X keeps its own key");
        assert_eq!(queue.entries()[1].local_key, key_a, "A keeps its key");
        assert_eq!(queue.entries()[2].local_key, key_b, "B keeps its key");
        assert_eq!(queue.current_index(), Some(1));
    }

    #[test]
    fn replacing_page_drops_rows_past_the_server_total() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 2, 1, Some(1)));
        queue.replace_window(&page_of(0, &[(7, "x")], 1, 2, Some(7)));
        assert_eq!(ids(&queue), ["x"], "B is gone with the replaced queue");
        assert_eq!(queue.entries().len(), 1);
        assert_eq!(queue.total(), 1);
        assert_eq!(queue.current_index(), Some(0));
    }

    #[test]
    fn add_to_queue_past_the_loaded_tail_stays_off_the_local_list() {
        let specs: Vec<(u64, String)> = (1..=100u64).map(|entry_id| (entry_id, format!("t{entry_id}"))).collect();
        let refs: Vec<(u64, &str)> = specs.iter().map(|(id, name)| (*id, name.as_str())).collect();
        let mut queue = MusicQueue::restore_window(&page_of(0, &refs, 250, 1, Some(51)));
        assert_eq!(queue.add_to_queue(track("z")), None, "the server appends at the unseen tail");
        assert_eq!(queue.entries().len(), 100, "no local row pretends to sit at the tail");
        assert_eq!(queue.total(), 251);
        let edits = queue.drain_pending_edits();
        assert_eq!(edits.len(), 1);
        assert!(matches!(edits[0], PendingEdit::Append { .. }), "the append still goes to the server");
    }

    #[test]
    fn move_to_the_window_head_is_refused_when_entries_precede_it() {
        let specs: Vec<(u64, String)> = (101..=200u64).map(|entry_id| (entry_id, format!("t{entry_id}"))).collect();
        let refs: Vec<(u64, &str)> = specs.iter().map(|(id, name)| (*id, name.as_str())).collect();
        let mut queue = MusicQueue::restore_window(&page_of(100, &refs, 250, 1, Some(150)));
        let before = ids(&queue);
        assert!(!queue.move_track(10, 0), "no predecessor is loaded for a move to the window head");
        assert_eq!(ids(&queue), before, "the refused move changes nothing");
        assert!(!queue.has_pending_edits(), "no move to the absolute front is queued");
        assert!(queue.move_track(10, 5), "a move inside the window still works");
    }

    fn numbered_page(
        offset: usize,
        count: usize,
        total: usize,
        revision: u64,
        current_entry: u64,
    ) -> MusicQueuePageDto {
        MusicQueuePageDto {
            revision,
            total,
            current_entry_id: Some(current_entry),
            current_index: None,
            position_ms: 0,
            offset,
            limit: QUEUE_WINDOW_PAGE,
            entries: (0..count)
                .map(|index| {
                    let entry_id = (offset + index + 1) as u64;
                    shared::model::MusicQueueEntryDto { entry_id, track: track(&format!("t{entry_id}")) }
                })
                .collect(),
            position_version: 0,
        }
    }

    #[test]
    fn browse_extend_keeps_rows_beyond_the_playback_window() {
        let mut queue = MusicQueue::restore_window(&numbered_page(0, 100, 250, 1, 51));
        assert!(queue.merge_extend_down(&numbered_page(100, 100, 250, 1, 51)));
        assert_eq!(queue.entries().len(), 200, "scroll paging retains rows past current plus one page");
        assert_eq!(queue.window_offset(), 0);
        assert_eq!(queue.current_index(), Some(50), "extending preserves the current entry");
        assert!(queue.merge_extend_down(&numbered_page(200, 50, 250, 1, 51)));
        assert_eq!(queue.entries().len(), 250, "paging reaches the queue tail at offset 200");
        assert!(
            queue_has_upcoming(queue.window_offset(), queue.current_index(), queue.total()),
            "entries follow the current one"
        );
    }

    #[test]
    fn extending_a_stale_or_disjoint_page_changes_nothing() {
        let mut queue = MusicQueue::restore_window(&numbered_page(0, 3, 10, 1, 2));
        let before = ids(&queue);
        let key_b = queue.entries()[1].local_key;
        assert!(!queue.merge_extend(&numbered_page(3, 3, 10, 2, 2)), "another revision does not extend");
        assert_eq!(ids(&queue), before);
        assert_eq!(queue.server_revision(), Some(1));
        assert!(!queue.merge_extend(&numbered_page(20, 3, 30, 1, 21)), "a disjoint page does not extend");
        assert_eq!(ids(&queue), before);
        assert!(queue.merge_extend(&numbered_page(3, 3, 10, 1, 2)));
        assert_eq!(ids(&queue), ["t1", "t2", "t3", "t4", "t5", "t6"]);
        assert_eq!(queue.entries()[1].local_key, key_b, "extended rows keep entry keys");
        assert_eq!(queue.current_index(), Some(1), "the current entry survives an extending read");
    }

    #[test]
    fn replace_window_keeps_entry_keys_and_drops_optimistic_rows() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 2, 1, Some(1)));
        let key_b = queue.entries()[1].local_key;
        assert_eq!(queue.add_to_queue(track("z")), Some(2));
        let temp_key = queue.entries()[2].local_key;
        queue.replace_window(&page_of(0, &[(2, "b"), (3, "c")], 2, 2, Some(2)));
        assert_eq!(ids(&queue), ["b", "c"], "the optimistic row leaves with the old window");
        assert_eq!(queue.entries()[0].local_key, key_b, "B keeps its key across a replace");
        assert_ne!(queue.entries()[1].local_key, temp_key, "C never carries the optimistic key");
        assert_eq!(queue.current_entry_id(), Some(2));
    }

    #[test]
    fn created_ids_remap_only_the_creating_edit_rows() {
        let mut queue = queue_with(&["a", "b"], 0);
        queue.drain_pending_edits();
        assert_eq!(queue.add_to_queue(track("c")), Some(2));
        assert_eq!(queue.add_to_queue(track("d")), Some(3));
        let temp_c = queue.entries()[2].local_key;
        let temp_d = queue.entries()[3].local_key;
        let edits = queue.drain_pending_edits();
        queue.apply_created_ids(edits[0].created_local_keys(), &[30]);
        assert_eq!(queue.entry_id_for_local_key(temp_c), Some(30), "the temp key resolves after its ack");
        assert_eq!(queue.entries()[2].entry_id, 30);
        assert_ne!(queue.entries()[2].local_key, temp_c, "the acked row takes its entry key");
        assert_eq!(queue.entry_id_for_local_key(temp_d), None, "the other optimistic row is untouched");
        assert_eq!(queue.entries()[3].local_key, temp_d);
        assert!(queue.has_local_key(temp_c), "pending edits still resolve the temp key");
    }

    #[test]
    fn position_save_peek_keeps_the_save_until_taken_or_cleared() {
        let mut debouncer = PositionSyncDebouncer::new();
        let save = PositionSave { local_key: 7, track_id: "song-7".to_string(), position_ms: 42_000 };
        debouncer.schedule(save.clone(), 1000);
        assert_eq!(debouncer.peek_due(2999), None);
        assert_eq!(debouncer.peek_due(3000), Some(save.clone()), "peek reports the due save");
        assert_eq!(debouncer.pending(), Some(&save), "peek keeps the save pending");
        debouncer.clear_pending();
        assert_eq!(debouncer.pending(), None, "clear drops the save for a removed entry");
        assert_eq!(debouncer.take_due(9000), None);
    }

    #[test]
    fn upcoming_and_fetch_helpers_use_exact_offsets() {
        assert!(queue_has_upcoming(0, Some(0), 250));
        assert!(queue_has_upcoming(100, Some(99), 250), "unloaded entries after the window count");
        assert!(!queue_has_upcoming(150, Some(99), 250), "the last entry has nothing after it");
        assert!(!queue_has_upcoming(0, None, 250));
        assert_eq!(window_fetch_offset(Some(WindowFetch::NextPage(200))), Some(200));
        assert_eq!(window_fetch_offset(Some(WindowFetch::PreviousPage(0))), Some(0));
        assert_eq!(window_fetch_offset(None), None);

        let queue = MusicQueue::restore_window(&numbered_page(100, 100, 250, 1, 101));
        assert!(!queue.has_local_key(9999));
        let head_key = queue.entries()[0].local_key;
        assert!(queue.has_local_key(head_key));
    }

    #[test]
    fn position_save_remaps_its_temp_key_to_the_acknowledged_row_key() {
        let mut debouncer = PositionSyncDebouncer::new();
        debouncer.schedule(PositionSave { local_key: 7, track_id: "song-7".to_string(), position_ms: 42_000 }, 1000);
        debouncer.remap_local_key(7, 9);
        assert_eq!(
            debouncer.pending(),
            Some(&PositionSave { local_key: 9, track_id: "song-7".to_string(), position_ms: 42_000 })
        );
        debouncer.remap_local_key(7, 3);
        assert_eq!(
            debouncer.pending(),
            Some(&PositionSave { local_key: 9, track_id: "song-7".to_string(), position_ms: 42_000 }),
            "a remap for another key leaves the save alone"
        );
        debouncer.clear_pending();
        debouncer.remap_local_key(9, 11);
        assert_eq!(debouncer.pending(), None, "remapping with no pending save stays empty");
    }

    #[test]
    fn created_ids_report_row_remaps_and_keep_the_position_key_valid_after_prune() {
        let mut queue = queue_with(&["a", "b"], 0);
        let edits = queue.drain_pending_edits();
        let created = edits[0].created_local_keys().to_vec();
        let temp_current = queue.entries()[0].local_key;
        let mut debouncer = PositionSyncDebouncer::new();
        let temp_track = queue.track_id_for_local_key(temp_current).expect("temp row track").to_string();
        debouncer.schedule(PositionSave { local_key: temp_current, track_id: temp_track, position_ms: 5000 }, 0);
        let remaps = queue.apply_created_ids(&created, &[10, 11]);
        assert_eq!(remaps.len(), 2, "both created rows remap: {remaps:?}");
        assert_eq!(remaps[0].0, temp_current);
        for (old_key, new_key) in &remaps {
            debouncer.remap_local_key(*old_key, *new_key);
        }
        let row_key = queue.entries()[0].local_key;
        assert_eq!(debouncer.pending().map(|save| save.local_key), Some(row_key));
        queue.prune_resolved_ids();
        assert_eq!(queue.entry_id_for_local_key(row_key), Some(10), "the remapped save key still resolves");
        assert!(queue.has_local_key(row_key));
        assert_eq!(queue.current_entry_id(), Some(10));
        assert!(queue.apply_created_ids(&[9999], &[42]).is_empty(), "an ack without a live row remaps nothing");
    }

    #[test]
    fn local_edit_epoch_counts_local_edits_only() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b"), (3, "c")], 3, 1, Some(1)));
        assert_eq!(queue.local_edit_epoch(), 0);
        queue.add_to_queue(track("d"));
        assert_eq!(queue.local_edit_epoch(), 1);
        assert!(queue.move_track(0, 1));
        assert_eq!(queue.local_edit_epoch(), 2);
        queue.remove_at(0);
        assert_eq!(queue.local_edit_epoch(), 3);
        queue.push_edit(PendingEdit::RemoveAfter { after_local_key: None });
        assert_eq!(queue.local_edit_epoch(), 4);
        queue.drain_pending_edits();
        assert_eq!(queue.local_edit_epoch(), 4, "draining into the sender is no new edit");
        queue.replace_window(&page_of(0, &[(1, "a")], 1, 2, Some(1)));
        assert_eq!(queue.local_edit_epoch(), 4, "a read never counts as a local edit");
    }

    #[test]
    fn a_replacing_page_adopts_the_server_position_version() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 4, 1, Some(1)));
        queue.set_position_version(5);
        let mut recovered = page_of(0, &[(1, "a"), (2, "b")], 4, 1, Some(1));
        recovered.position_version = 3;
        queue.replace_window(&recovered);
        assert_eq!(
            queue.server_position_version(),
            Some(5),
            "an ordinary replacing page never lowers the acknowledged version, so the next save keeps it"
        );
        queue.clear_server_versions();
        queue.replace_window(&recovered);
        assert_eq!(
            queue.server_position_version(),
            Some(3),
            "after a conflict cleared the versions, the recovery page adopts the server version"
        );
        let mut newer = page_of(2, &[(3, "c"), (4, "d")], 4, 1, Some(1));
        newer.position_version = 7;
        assert!(queue.merge_extend(&newer));
        assert_eq!(queue.server_position_version(), Some(7), "a newer page advances the version");
        let mut older = page_of(0, &[(1, "a"), (2, "b")], 4, 1, Some(1));
        older.position_version = 4;
        assert!(queue.merge_extend(&older));
        assert_eq!(queue.server_position_version(), Some(7), "an extending page never lowers it either");
        queue.set_position_version(6);
        assert_eq!(queue.server_position_version(), Some(7), "a stale setter call never lowers it");
    }

    #[test]
    fn a_cancelled_restore_fills_only_missing_server_versions() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a")], 1, 1, Some(1)));
        queue.set_position_version(7);
        queue.set_server_revision(9);
        queue.fill_missing_position_version(3);
        queue.fill_missing_server_revision(4);
        assert_eq!(
            queue.server_position_version(),
            Some(7),
            "a late restore never replaces an established position version"
        );
        assert_eq!(queue.server_revision(), Some(9), "a late restore never replaces an established revision");
        let mut missing = MusicQueue::new();
        missing.fill_missing_position_version(3);
        missing.fill_missing_server_revision(4);
        assert_eq!(missing.server_position_version(), Some(3), "a missing version takes the restore answer");
        assert_eq!(missing.server_revision(), Some(4), "a missing revision takes the restore answer");
    }

    #[test]
    fn an_older_replacing_page_keeps_the_acknowledged_current_entry() {
        let mut queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b"), (3, "c")], 3, 1, Some(1)));
        assert_eq!(queue.current_entry_id(), Some(1));
        assert!(queue.select_entry_id(2), "the acknowledged selection moves to entry 2");
        queue.set_position_version(7);
        // A page captured before that acknowledgement still names
        // entry 1 current: adopting it would pair the held newer
        // version with the older entry and persist the rollback.
        let mut stale = page_of(0, &[(1, "a"), (2, "b"), (3, "c")], 3, 1, Some(1));
        stale.position_version = 3;
        queue.replace_window(&stale);
        assert_eq!(queue.server_position_version(), Some(7), "the acknowledged version stays held");
        assert_eq!(
            queue.current_entry_id(),
            Some(2),
            "the older page keeps the acknowledged selection while its rows hold it"
        );
        // A newer page is the server truth again and moves the
        // current entry with its version.
        let mut newer = page_of(0, &[(1, "a"), (2, "b"), (3, "c")], 3, 1, Some(3));
        newer.position_version = 8;
        queue.replace_window(&newer);
        assert_eq!(queue.current_entry_id(), Some(3), "a newer page adopts its current entry");
        assert_eq!(queue.server_position_version(), Some(8));
        // After a conflict cleared the versions, even a lower
        // recovery page adopts its current entry again.
        queue.clear_server_versions();
        let mut recovered = page_of(0, &[(1, "a"), (2, "b"), (3, "c")], 3, 1, Some(1));
        recovered.position_version = 2;
        queue.replace_window(&recovered);
        assert_eq!(queue.current_entry_id(), Some(1), "conflict recovery adopts the lower page current and version");
        assert_eq!(queue.server_position_version(), Some(2));
    }

    #[test]
    fn a_removal_of_the_current_entry_through_remove_at_writes_the_current_entry() {
        let mut queue = queue_with(&["a", "b"], 0);
        assert!(queue.remove_at(0).is_some(), "removing the current track succeeds");
        assert_eq!(queue.current_track().map(|track| track.id.as_str()), Some("b"));
        let edits = queue.drain_pending_edits();
        let removal = edits.last().expect("the removal queued an edit");
        assert!(
            matches!(removal, PendingEdit::Remove { local_keys } if local_keys.len() == 1),
            "remove_at queues a single-entry removal"
        );
        assert!(
            edit_may_write_current(removal, &queue),
            "the removal named the server current entry even though the local selection already moved to b"
        );
    }

    #[test]
    fn clear_upcoming_writes_the_current_entry() {
        let mut queue = queue_with(&["a", "b", "c"], 0);
        assert_eq!(queue.clear_upcoming(), 2);
        let edits = queue.drain_pending_edits();
        let clear = edits.last().expect("clearing upcoming queued an edit");
        assert!(
            edit_may_write_current(clear, &queue),
            "clearing past the current entry counts as current-writing so it waits behind a position save"
        );
    }

    #[test]
    fn select_entry_id_moves_the_selection_only_to_a_loaded_entry() {
        let mut queue = MusicQueue::restore_window(&numbered_page(0, 3, 3, 1, 2));
        assert_eq!(queue.current_entry_id(), Some(2));
        assert!(queue.select_entry_id(3), "a loaded entry takes the selection");
        assert_eq!(queue.current_index(), Some(2));
        assert_eq!(queue.current_entry_id(), Some(3));
        assert!(!queue.select_entry_id(99), "an entry outside the window changes nothing");
        assert_eq!(queue.current_entry_id(), Some(3));
        assert!(queue.select_entry_id(1));
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.current_entry_id(), Some(1));
    }

    #[test]
    fn browse_range_slides_and_drops_rows_behind_the_viewport() {
        let mut queue = MusicQueue::restore_window(&numbered_page(0, 100, 1000, 1, 1));
        assert!(queue.merge_extend_down(&numbered_page(100, 100, 1000, 1, 1)));
        assert!(queue.merge_extend_down(&numbered_page(200, 100, 1000, 1, 1)));
        assert_eq!(queue.entries().len(), 300, "three pages stay loaded at the cap");
        assert_eq!(queue.window_offset(), 0);
        assert_eq!(queue.jump_to(299), Some(299), "the viewport follows the tail");
        assert!(queue.merge_extend_down(&numbered_page(300, 100, 1000, 1, 1)));
        assert_eq!(queue.window_offset(), 100, "the slid browse range drops the rows behind it");
        assert_eq!(queue.entries().len(), 300, "the loaded span stays at three pages");
        assert_eq!(queue.current_index(), Some(199));
        assert_eq!(queue.entries()[0].track.id, "t101");
        assert_eq!(queue.entries()[299].track.id, "t400");
    }

    #[test]
    fn created_ids_map_every_temporary_key_in_one_pass() {
        let mut queue = queue_with(&["a", "b"], 0);
        queue.drain_pending_edits();
        for index in 0..50u64 {
            assert_eq!(queue.add_to_queue(track(&format!("c{index}"))), Some((2 + index) as usize));
        }
        let temp_keys: Vec<u64> = queue.entries()[2..].iter().map(|entry| entry.local_key).collect();
        let created: Vec<u64> = (100..150).collect();
        let remaps = queue.apply_created_ids(&temp_keys, &created);
        assert_eq!(remaps.len(), 50, "every created row remaps");
        for (index, entry) in queue.entries()[2..].iter().enumerate() {
            assert_eq!(entry.entry_id, 100 + index as u64, "row {index} takes its server id");
            assert_eq!(
                queue.entry_id_for_local_key(temp_keys[index]),
                Some(100 + index as u64),
                "temp key {index} still resolves"
            );
        }
        assert_eq!(queue.current_entry_id(), None, "the unacknowledged head keeps no server id");
    }

    #[test]
    fn only_independent_edits_batch_and_unknown_entries_stop_the_batch() {
        let source = MusicQueueSourceDto {
            source: "album".to_string(),
            id: "al-1".to_string(),
            start_index: None,
            shuffle_seed: None,
        };
        assert!(edit_can_batch(&PendingEdit::Append { local_keys: vec![9], track_ids: vec!["z".to_string()] }));
        assert!(edit_can_batch(&PendingEdit::Remove { local_keys: vec![9] }));
        assert!(
            !edit_can_batch(&PendingEdit::AppendSource { source: source.clone() }),
            "a source append creates server entries outside the batch keys and sends alone"
        );
        assert!(
            !edit_can_batch(&PendingEdit::Move { local_key: 9, after_local_key: None }),
            "a move binds its revision"
        );
        assert!(
            !edit_can_batch(&PendingEdit::Play {
                local_keys: vec![9],
                track_ids: vec!["z".to_string()],
                start_index: 0
            }),
            "a play writes the current entry alone"
        );
        assert!(
            !edit_can_batch(&PendingEdit::PlaySource { source: source.clone(), intent: 3 }),
            "a source play keeps its intent flow"
        );

        let queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 2, 1, Some(1)));
        let key_b = queue.entries()[1].local_key;
        let mut edits: std::collections::VecDeque<PendingEdit> = [
            PendingEdit::Remove { local_keys: vec![key_b] },
            PendingEdit::Append { local_keys: vec![900], track_ids: vec!["z".to_string()] },
            PendingEdit::InsertAfter {
                after_local_key: Some(900),
                local_keys: vec![901],
                track_ids: vec!["y".to_string()],
            },
        ]
        .into_iter()
        .collect();
        let batch = take_edit_batch(&mut edits, &queue, 16);
        assert_eq!(batch.len(), 1, "a removal counts as current-writing and sends alone");
        assert!(matches!(batch[0], PendingEdit::Remove { .. }));
        let append_batch = take_edit_batch(&mut edits, &queue, 16);
        assert_eq!(append_batch.len(), 1, "the append behind the removal sends in its own batch");
        assert!(matches!(append_batch[0], PendingEdit::Append { .. }));
        let blocked = take_edit_batch(&mut edits, &queue, 16);
        assert!(blocked.is_empty(), "an edit naming the fresh entry waits for its acknowledgement");
        assert_eq!(edits.len(), 1, "the blocked edit stays queued");

        let mut queue_moves: std::collections::VecDeque<PendingEdit> = [
            PendingEdit::Move { local_key: key_b, after_local_key: None },
            PendingEdit::Remove { local_keys: vec![key_b] },
        ]
        .into_iter()
        .collect();
        let single = take_edit_batch(&mut queue_moves, &queue, 16);
        assert_eq!(single.len(), 1, "a move sends alone");
        assert!(matches!(single[0], PendingEdit::Move { .. }));
        let capped = take_edit_batch(&mut queue_moves, &queue, 1);
        assert_eq!(capped.len(), 1, "the batch cap holds");
    }

    #[test]
    fn an_append_never_batches_with_an_edit_that_writes_the_current_entry() {
        let queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 2, 1, Some(1)));
        let key_a = queue.entries()[0].local_key;
        let mut edits: std::collections::VecDeque<PendingEdit> = [
            PendingEdit::Append { local_keys: vec![900], track_ids: vec!["z".to_string()] },
            PendingEdit::Remove { local_keys: vec![key_a] },
        ]
        .into_iter()
        .collect();
        let batch = take_edit_batch(&mut edits, &queue, 16);
        assert_eq!(batch.len(), 1, "the append sends without the position-checked removal");
        assert!(matches!(batch[0], PendingEdit::Append { .. }));
        assert_eq!(edits.len(), 1, "the current removal stays queued for its own batch");

        let mut reversed: std::collections::VecDeque<PendingEdit> = [
            PendingEdit::Remove { local_keys: vec![key_a] },
            PendingEdit::Append { local_keys: vec![900], track_ids: vec!["z".to_string()] },
        ]
        .into_iter()
        .collect();
        let batch = take_edit_batch(&mut reversed, &queue, 16);
        assert_eq!(batch.len(), 1, "the current removal sends without the append behind it");
        assert!(matches!(batch[0], PendingEdit::Remove { .. }));
    }

    #[test]
    fn a_source_append_sends_alone_between_batchable_edits() {
        let source = MusicQueueSourceDto {
            source: "album".to_string(),
            id: "al-1".to_string(),
            start_index: None,
            shuffle_seed: None,
        };
        let queue = MusicQueue::restore_window(&page_of(0, &[(1, "a"), (2, "b")], 2, 1, Some(1)));
        let mut edits: std::collections::VecDeque<PendingEdit> = [
            PendingEdit::Append { local_keys: vec![900], track_ids: vec!["z".to_string()] },
            PendingEdit::AppendSource { source: source.clone() },
            PendingEdit::Append { local_keys: vec![901], track_ids: vec!["y".to_string()] },
        ]
        .into_iter()
        .collect();
        let first = take_edit_batch(&mut edits, &queue, 16);
        assert_eq!(first.len(), 1, "the append before a source append keeps its own batch");
        let second = take_edit_batch(&mut edits, &queue, 16);
        assert_eq!(second.len(), 1, "the source append sends alone");
        assert!(matches!(second[0], PendingEdit::AppendSource { .. }));
        let third = take_edit_batch(&mut edits, &queue, 16);
        assert_eq!(third.len(), 1, "the append after a source append sends in its own batch");
    }
}
