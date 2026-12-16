use shared::model::{MusicQueueDto, MusicQueueResponseDto, MusicTrackDto};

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

/// Serializes queue writes: one PUT in flight at a time, and the
/// newest snapshot taken while it runs replaces any older pending
/// one. The server applies writes in arrival order only, so a slow
/// older write must never land after a newer one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSyncGate {
    in_flight: bool,
    pending: Option<MusicQueueDto>,
}

impl QueueSyncGate {
    pub fn new() -> Self { Self::default() }

    /// Takes a snapshot for sending. Returns it when no write runs
    /// yet; otherwise stores it as the pending snapshot (replacing
    /// an older pending one) and returns none.
    pub fn try_start(&mut self, snapshot: MusicQueueDto) -> Option<MusicQueueDto> {
        if self.in_flight {
            self.pending = Some(snapshot);
            None
        } else {
            self.in_flight = true;
            Some(snapshot)
        }
    }

    /// Marks the running write settled and returns the pending
    /// snapshot to send next, if any. The gate stays in flight
    /// while a pending snapshot takes over.
    pub fn finish(&mut self) -> Option<MusicQueueDto> {
        let next = self.pending.take();
        self.in_flight = next.is_some();
        next
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_in_flight(&self) -> bool { self.in_flight }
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

    /// Settles the guard after a successful answer.
    pub fn succeed(&mut self, generation: u64) -> bool {
        if self.in_flight == Some(generation) {
            self.in_flight = None;
            self.done = true;
            self.sequence_revision = None;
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
        true
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_done(&self) -> bool { self.done }

    #[cfg(test)]
    #[must_use]
    pub fn is_in_flight(&self) -> bool { self.in_flight.is_some() }
}

/// The latest queue snapshot waiting for its debounced server write.
/// A new snapshot replaces the pending one and restarts the delay,
/// so a burst of queue changes produces one write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSyncDebouncer {
    pending: Option<MusicQueueDto>,
    due_at_ms: i64,
}

impl QueueSyncDebouncer {
    pub fn new() -> Self { Self::default() }

    pub fn schedule(&mut self, snapshot: MusicQueueDto, now_ms: i64) {
        self.pending = Some(snapshot);
        self.due_at_ms = now_ms.saturating_add(QUEUE_SYNC_DEBOUNCE_MS);
    }

    /// Takes the pending snapshot once its delay has passed.
    pub fn take_due(&mut self, now_ms: i64) -> Option<MusicQueueDto> {
        if self.pending.is_some() && now_ms >= self.due_at_ms {
            self.pending.take()
        } else {
            None
        }
    }

    #[must_use]
    pub fn pending(&self) -> Option<&MusicQueueDto> { self.pending.as_ref() }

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

/// The play queue of the music player: the track list, the current
/// position in it and the shuffle flag. Playback itself lives in
/// the engine; this type only holds the list logic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicQueue {
    tracks: Vec<MusicTrackDto>,
    current_index: Option<usize>,
    shuffle: bool,
}

impl MusicQueue {
    pub fn new() -> Self { Self::default() }

    /// Builds the queue from the saved queue response. The server
    /// already dropped invisible tracks and remapped the current
    /// index onto them; a missing index keeps the first track
    /// current, an out-of-range index clamps to the last track, and
    /// an empty response stays currentless.
    pub fn restore(saved: &MusicQueueResponseDto) -> Self {
        let tracks = saved.tracks.clone();
        let current_index =
            if tracks.is_empty() { None } else { Some(saved.current_index.unwrap_or(0).min(tracks.len() - 1)) };
        Self { tracks, current_index, shuffle: false }
    }

    #[must_use]
    pub fn tracks(&self) -> &[MusicTrackDto] { &self.tracks }

    #[must_use]
    pub fn is_empty(&self) -> bool { self.tracks.is_empty() }

    #[must_use]
    pub fn current_index(&self) -> Option<usize> { self.current_index }

    #[must_use]
    pub fn current_track(&self) -> Option<&MusicTrackDto> {
        self.current_index.and_then(|index| self.tracks.get(index))
    }

    #[must_use]
    pub fn is_shuffle(&self) -> bool { self.shuffle }

    pub fn set_shuffle(&mut self, shuffle: bool) { self.shuffle = shuffle; }

    /// Replaces the queue and starts at `start_index`, clamped to
    /// the last track of a shorter list. A list over the server cap
    /// is rejected whole and leaves the queue unchanged.
    pub fn play_now(&mut self, tracks: Vec<MusicTrackDto>, start_index: usize) -> Option<usize> {
        if tracks.len() > MAX_QUEUE_ENTRIES {
            return None;
        }
        self.tracks = tracks;
        self.shuffle = false;
        self.current_index = (!self.tracks.is_empty()).then(|| start_index.min(self.tracks.len() - 1));
        self.current_index
    }

    /// Replaces the track list and keeps the current position,
    /// clamped to the new list. Returns false and leaves the queue
    /// unchanged when the list exceeds the server cap.
    #[allow(dead_code)]
    pub fn replace_queue(&mut self, tracks: Vec<MusicTrackDto>) -> bool {
        if tracks.len() > MAX_QUEUE_ENTRIES {
            return false;
        }
        self.tracks = tracks;
        self.shuffle = false;
        self.current_index = match self.current_index {
            Some(index) if !self.tracks.is_empty() => Some(index.min(self.tracks.len() - 1)),
            _ => (!self.tracks.is_empty()).then_some(0),
        };
        true
    }

    /// Appends a track at the end of the queue. Returns none and
    /// leaves the queue unchanged at the server cap.
    pub fn add_to_queue(&mut self, track: MusicTrackDto) -> Option<usize> {
        if self.tracks.len() >= MAX_QUEUE_ENTRIES {
            return None;
        }
        self.tracks.push(track);
        let index = self.tracks.len() - 1;
        if self.current_index.is_none() {
            self.current_index = Some(0);
        }
        Some(index)
    }

    /// Inserts a track right after the current one, so it plays
    /// next. An empty queue starts with the inserted track.
    /// Returns none and leaves the queue unchanged at the server cap.
    pub fn play_next(&mut self, track: MusicTrackDto) -> Option<usize> {
        if self.tracks.len() >= MAX_QUEUE_ENTRIES {
            return None;
        }
        if self.tracks.is_empty() {
            self.tracks.push(track);
            self.current_index = Some(0);
            return Some(0);
        }
        let at = self.current_index.map_or(0, |index| index + 1).min(self.tracks.len());
        self.tracks.insert(at, track);
        if self.current_index.is_none() {
            self.current_index = Some(0);
        }
        Some(at)
    }

    /// Moves a track and lets the current index follow its track.
    /// Out of range positions leave the queue unchanged.
    pub fn move_track(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.tracks.len() || to >= self.tracks.len() {
            return false;
        }
        let track = self.tracks.remove(from);
        self.tracks.insert(to, track);
        if let Some(current) = self.current_index {
            self.current_index = Some(match current {
                value if value == from => to,
                value if from < value && value <= to => value - 1,
                value if to <= value && value < from => value + 1,
                value => value,
            });
        }
        true
    }

    /// Removes one track. Removing the current track makes the
    /// next one current, or the previous one at the end; removing
    /// an earlier track shifts the current index down with its
    /// track. An empty queue ends currentless.
    pub fn remove_at(&mut self, index: usize) -> Option<MusicTrackDto> {
        if index >= self.tracks.len() {
            return None;
        }
        let removed = self.tracks.remove(index);
        self.current_index = match self.current_index {
            Some(_current) if self.tracks.is_empty() => None,
            Some(current) if current == index => Some(index.min(self.tracks.len() - 1)),
            Some(current) if index < current => Some(current - 1),
            Some(current) => Some(current),
            None => (!self.tracks.is_empty()).then_some(0),
        };
        Some(removed)
    }

    /// Drops every track after the current one and returns how
    /// many went. Everything up to and including the current
    /// track stays.
    pub fn clear_upcoming(&mut self) -> usize {
        let Some(current) = self.current_index else {
            let removed = self.tracks.len();
            self.tracks.clear();
            return removed;
        };
        let keep = (current + 1).min(self.tracks.len());
        let removed = self.tracks.len() - keep;
        self.tracks.truncate(keep);
        removed
    }

    /// The index after the current track, without moving to it.
    #[must_use]
    pub fn next_index(&self) -> Option<usize> {
        self.current_index.and_then(|index| self.tracks.get(index + 1).map(|_| index + 1))
    }

    /// The index before the current track, without moving to it.
    #[must_use]
    pub fn previous_index(&self) -> Option<usize> {
        self.current_index.and_then(|index| if index > 0 { Some(index - 1) } else { None })
    }

    /// Moves to the next track. The last track stays current.
    pub fn advance_next(&mut self) -> Option<usize> {
        self.next_index().inspect(|index| self.current_index = Some(*index))
    }

    /// Moves to the previous track. The first track stays current.
    pub fn retreat_previous(&mut self) -> Option<usize> {
        self.previous_index().inspect(|index| self.current_index = Some(*index))
    }

    /// Jumps to a track of the queue.
    pub fn jump_to(&mut self, index: usize) -> Option<usize> {
        self.tracks.get(index).map(|_| index).inspect(|index| self.current_index = Some(*index))
    }

    /// Shuffles every track except the current one, which becomes
    /// the first track of the queue. The seed keeps shuffles of the
    /// same queue reproducible in tests.
    pub fn shuffle_upcoming(&mut self, seed: u64) {
        self.shuffle = true;
        let Some(current) = self.current_index.and_then(|index| self.tracks.get(index).cloned()) else {
            shuffle_tracks(&mut self.tracks, seed);
            return;
        };
        // A queue can hold one track twice; drop only the current copy.
        let mut rest = self.tracks.clone();
        if let Some(at) = self.current_index {
            rest.remove(at);
        }
        shuffle_tracks(&mut rest, seed);
        self.tracks = std::iter::once(current).chain(rest).collect();
        self.current_index = Some(0);
    }

    /// Sets the star flag of every copy of one track in the queue.
    pub fn set_starred(&mut self, track_id: &str, starred: bool) -> bool {
        let mut changed = false;
        for track in &mut self.tracks {
            if track.id == track_id {
                track.starred = starred;
                changed = true;
            }
        }
        changed
    }

    /// The saved queue shape for the server: track ids in queue
    /// order, the current index and the position in milliseconds.
    #[must_use]
    pub fn to_dto(&self, position_ms: i64) -> MusicQueueDto {
        MusicQueueDto {
            track_ids: self.tracks.iter().map(|track| track.id.clone()).collect(),
            current_index: self.current_index,
            position_ms: position_ms.max(0),
            client_id: None,
            seq: None,
        }
    }
}

/// Fisher-Yates shuffle with a small linear generator. The player
/// only needs a varied order, not a sortable one.
fn shuffle_tracks(tracks: &mut [MusicTrackDto], seed: u64) {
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

    fn ids(queue: &MusicQueue) -> Vec<String> { queue.tracks().iter().map(|track| track.id.clone()).collect() }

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
    fn add_to_queue_appends_and_replace_queue_clamps_the_current_index() {
        let mut queue = MusicQueue::new();
        assert_eq!(queue.add_to_queue(track("a")), Some(0));
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.add_to_queue(track("b")), Some(1));
        assert_eq!(ids(&queue), ["a", "b"]);
        assert_eq!(queue.current_index(), Some(0));

        let mut queue = queue_with(&["a", "b", "c"], 2);
        queue.replace_queue(vec![track("x"), track("y")]);
        assert_eq!(ids(&queue), ["x", "y"]);
        assert_eq!(queue.current_index(), Some(1));

        queue.replace_queue(Vec::new());
        assert_eq!(queue.current_index(), None);
        assert_eq!(queue.current_track(), None);

        let mut queue = queue_with(&["a", "b", "c"], 1);
        assert_eq!(queue.play_now(vec![track("x")], 9), Some(0));
        assert_eq!(queue.play_now(Vec::new(), 0), None);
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
    fn shuffle_keeps_the_current_track_first_and_every_track_once() {
        let mut queue = queue_with(&["a", "b", "c", "d", "e"], 2);
        queue.shuffle_upcoming(42);
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(queue.current_track().map(|track| track.id.as_str()), Some("c"));
        let mut shuffled = ids(&queue);
        shuffled.sort();
        assert_eq!(shuffled, ["a", "b", "c", "d", "e"]);
        assert!(queue.is_shuffle());

        let mut again = queue_with(&["a", "b", "c", "d", "e"], 2);
        again.shuffle_upcoming(42);
        assert_eq!(ids(&again), ids(&queue));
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
    fn debounce_coalesces_burst_changes_into_the_latest_snapshot() {
        let mut debouncer = QueueSyncDebouncer::new();
        let first = MusicQueueDto {
            track_ids: vec!["a".to_string()],
            current_index: Some(0),
            position_ms: 0,
            client_id: None,
            seq: None,
        };
        let second = MusicQueueDto {
            track_ids: vec!["a".to_string(), "b".to_string()],
            current_index: Some(0),
            position_ms: 5000,
            client_id: None,
            seq: None,
        };
        debouncer.schedule(first.clone(), 1000);
        assert_eq!(debouncer.pending(), Some(&first));
        assert_eq!(debouncer.take_due(2999), None);
        debouncer.schedule(second.clone(), 2000);
        assert_eq!(debouncer.due_at_ms(), 4000);
        assert_eq!(debouncer.take_due(3000), None);
        assert_eq!(debouncer.take_due(4000), Some(second));
        assert_eq!(debouncer.take_due(9000), None);
        assert_eq!(debouncer.pending(), None);
        let _ = first;
    }

    #[test]
    fn restore_takes_the_saved_tracks_and_the_remapped_current_index() {
        let saved =
            MusicQueueResponseDto { tracks: vec![track("b"), track("a")], current_index: Some(1), position_ms: 12000 };
        let queue = MusicQueue::restore(&saved);
        assert_eq!(ids(&queue), ["b", "a"]);
        assert_eq!(queue.current_index(), Some(1));
        assert_eq!(queue.current_track().map(|track| track.id.as_str()), Some("a"));
        assert_eq!(
            queue.to_dto(12000),
            MusicQueueDto {
                track_ids: vec!["b".to_string(), "a".to_string()],
                current_index: Some(1),
                position_ms: 12000,
                client_id: None,
                seq: None
            }
        );

        let no_current = MusicQueue::restore(&MusicQueueResponseDto {
            tracks: vec![track("a")],
            current_index: None,
            position_ms: 0,
        });
        assert_eq!(ids(&no_current), ["a"]);
        assert_eq!(no_current.current_index(), Some(0));

        let empty = MusicQueue::restore(&MusicQueueResponseDto::default());
        assert!(empty.is_empty());
        assert_eq!(empty.current_index(), None);
        assert_eq!(empty.current_track(), None);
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
        assert_eq!(queue.tracks().len(), MAX_QUEUE_ENTRIES);
        assert_eq!(queue.add_to_queue(track("overflow")), None, "insert at the cap is rejected");
        assert_eq!(queue.play_next(track("overflow")), None, "play next at the cap is rejected");
        assert_eq!(queue.tracks().len(), MAX_QUEUE_ENTRIES);
        assert_eq!(queue.tracks().last().map(|last| last.id.as_str()), Some("t4999"), "the queue stays untouched");

        let over_cap: Vec<MusicTrackDto> = (0..=MAX_QUEUE_ENTRIES).map(|index| track(&format!("t{index}"))).collect();
        assert_eq!(queue.play_now(over_cap.clone(), 7), None, "a replacement over the cap is rejected");
        assert_eq!(queue.current_index(), Some(0), "the current index survives a rejected replacement");
        assert!(!queue.replace_queue(over_cap), "replace_queue reports the rejection");
        assert_eq!(queue.tracks().len(), MAX_QUEUE_ENTRIES);

        let mut almost = MusicQueue::new();
        let below_cap: Vec<MusicTrackDto> =
            (0..MAX_QUEUE_ENTRIES - 1).map(|index| track(&format!("t{index}"))).collect();
        assert_eq!(almost.play_now(below_cap, 0), Some(0));
        assert_eq!(almost.add_to_queue(track("last")), Some(MAX_QUEUE_ENTRIES - 1), "one below the cap still accepts");
        assert_eq!(almost.tracks().len(), MAX_QUEUE_ENTRIES);
    }

    #[test]
    fn queue_sync_gate_serializes_writes_and_keeps_only_the_latest_pending() {
        fn dto(id: &str) -> MusicQueueDto {
            MusicQueueDto {
                track_ids: vec![id.to_string()],
                current_index: Some(0),
                position_ms: 0,
                client_id: None,
                seq: None,
            }
        }
        let mut gate = QueueSyncGate::new();
        assert!(!gate.is_in_flight());
        assert_eq!(gate.try_start(dto("a")), Some(dto("a")), "the first write starts at once");
        assert!(gate.is_in_flight());
        assert_eq!(gate.try_start(dto("b")), None, "a second write waits for the first");
        assert_eq!(gate.try_start(dto("c")), None, "the newest snapshot replaces the pending one");
        assert_eq!(gate.finish(), Some(dto("c")), "settling sends only the latest pending snapshot");
        assert!(gate.is_in_flight());
        assert_eq!(gate.finish(), None, "nothing pending after the latest write settles");
        assert!(!gate.is_in_flight());
        assert_eq!(gate.finish(), None, "finishing an idle gate stays idle");
        assert_eq!(gate.try_start(dto("d")), Some(dto("d")));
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
        let mut debouncer = QueueSyncDebouncer::new();
        let dto = MusicQueueDto {
            track_ids: vec!["a".to_string()],
            current_index: Some(0),
            position_ms: 0,
            client_id: None,
            seq: None,
        };
        debouncer.schedule(dto.clone(), 10_000);
        assert_eq!(debouncer.take_due(5_000), None, "an early reading takes nothing");
        assert_eq!(debouncer.pending(), Some(&dto), "the snapshot stays pending for a rearm");
        assert_eq!(debouncer.due_at_ms(), 12_000);
        assert_eq!(debouncer.take_due(12_000), Some(dto));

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
}
