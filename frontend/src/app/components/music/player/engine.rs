use super::{
    super::model::SearchGuard,
    live::{LiveMode, LiveStation, LIVE_POLL_INTERVAL_MS},
    queue::{
        edit_may_write_current, format_track_time, position_save_is_current, resolve_edit, should_scrobble,
        take_edit_batch, window_fetch_offset, HeardTracker, MusicQueue, PendingEdit, PositionSave,
        PositionSyncDebouncer, QueuedTrack, RestoreGuard, SeekCoalescer, MAX_QUEUE_ENTRIES, PRELOAD_REMAINING_SECS,
        QUEUE_SYNC_DEBOUNCE_MS, QUEUE_WINDOW_PAGE, SEEK_COALESCE_MS,
    },
};
use crate::services::{cover_url_with_size, media_url_with_param, MusicService, MusicSource, STAR_KIND_TRACK};
use futures::{future::Either, FutureExt};
use gloo_storage::{LocalStorage, Storage};
use gloo_timers::{
    callback::{Interval, Timeout},
    future::TimeoutFuture,
};
use log::warn;
use shared::model::{
    MusicNowPlayingResponseDto, MusicPlaybackRefreshRequestDto, MusicQueueOpsRequestDto, MusicQueuePageDto,
    MusicQueuePositionRequestDto, MusicQueueSourceDto, MusicRadioNowPlayingDto, MusicRadioStationDto,
    MusicScrobbleRequestDto, MusicScrobbleResponseDto, MusicTrackDto,
};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::{Rc, Weak},
};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::{window, Event, HtmlAudioElement};
use yew::{platform::spawn_local, Callback};

/// Local storage key of the persisted music volume.
pub const VOLUME_STORAGE_KEY: &str = "tuliprox.music.volume";
#[cfg(target_arch = "wasm32")]
const TICK_MS: u32 = 250;
const TRANSCODE_FORMAT: &str = "mp3";
const RESTART_THRESHOLD_SECS: f64 = 3.0;
/// Deadline of one queue write, body read included: a stalled
/// write settles after it instead of blocking later writes.
pub const QUEUE_PUT_TIMEOUT_MS: u32 = 10_000;
/// Deadline of one queue restore GET, body read included: the
/// same bound as the queue PUT, so a stalled restore retries on
/// schedule instead of holding the restore guard forever.
pub const QUEUE_GET_TIMEOUT_MS: u32 = QUEUE_PUT_TIMEOUT_MS;
/// Delay before a failed queue restore retries.
const RESTORE_RETRY_MS: u32 = 5_000;
/// Seconds of playback between periodic position saves.
const POSITION_SAVE_INTERVAL_SECS: f64 = 10.0;

/// Coarse player changes a subscriber can react to. Position
/// events arrive at most once per displayed second and only
/// while playing, so a paused bar never re-renders on a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerEvent {
    Track,
    Playback,
    Queue,
    Position,
    Volume,
}

/// One readable copy of the player state for rendering. The queue
/// is a shared snapshot that only changes on queue edits, so a
/// position tick never copies the track list.
#[derive(Debug, Clone)]
pub struct PlayerSnapshot {
    /// The loaded queue rows with their entry ids and keys,
    /// for the queue panel. Row keys follow server entry ids.
    pub queue_rows: Rc<Vec<QueuedTrack>>,
    /// Global position of the first loaded row.
    pub queue_offset: usize,
    /// Server-side queue total, loaded rows included or not.
    pub queue_total: usize,
    pub current_index: Option<usize>,
    pub current_track: Option<MusicTrackDto>,
    pub playing: bool,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub volume: f64,
    pub muted: bool,
    pub shuffle: bool,
    /// The station of a live playback; set instead of a track.
    pub live: Option<LiveStation>,
    /// Sequence of queue-limit rejections: rises on every rejected
    /// edit, so the bar toasts once per rejection instead of
    /// watching a boolean a clear can hide a second rejection in.
    pub queue_limit_notice: u64,
}

impl PlayerSnapshot {
    #[must_use]
    pub fn seek_aria_value_text(&self) -> String {
        format!("{} / {}", format_track_time(self.position_secs), format_track_time(self.effective_duration_secs()))
    }

    #[must_use]
    pub fn effective_duration_secs(&self) -> f64 {
        if self.duration_secs > 0.0 {
            self.duration_secs
        } else {
            self.current_track.as_ref().and_then(|track| track.duration_secs).map_or(0.0, |secs| secs as f64)
        }
    }
}

/// Clamps a seek target into the track. An unknown duration only
/// floors the target at zero.
fn clamp_seek_target(secs: f64, duration_secs: f64) -> f64 {
    if duration_secs > 0.0 {
        secs.clamp(0.0, duration_secs)
    } else {
        secs.max(0.0)
    }
}

/// The duration a seek clamps to: the measured stream duration
/// when known, else the track metadata.
fn seek_duration_locked(state: &EngineState) -> f64 {
    if state.duration_secs > 0.0 {
        state.duration_secs
    } else {
        state.queue.current_track().and_then(|track| track.duration_secs).map_or(0.0, |value| value as f64)
    }
}

/// The playback position inside the track: the element time plus
/// the offset a transcoded stream started at. A transcoded stream
/// begins at zero wherever the track was seeked to, so its element
/// time alone would restart the display at the seek point.
fn effective_position(element_secs: f64, transcode_offset_secs: f64) -> f64 {
    let offset =
        if transcode_offset_secs.is_finite() && transcode_offset_secs > 0.0 { transcode_offset_secs } else { 0.0 };
    if element_secs.is_finite() {
        element_secs.max(0.0) + offset
    } else {
        offset
    }
}

/// The position one tick reads: a stored pending seek wins over
/// the element time, because the element still reports its old
/// (zero) time until the metadata handler applies the seek.
fn tick_reading_position(element_secs: f64, transcode_offset_secs: f64, pending_seek: Option<f64>) -> f64 {
    pending_seek.unwrap_or_else(|| effective_position(element_secs, transcode_offset_secs))
}

/// The position a cancelled seek preview restores for a save:
/// a stored pending seek wins, then the current source
/// position, then the committed position held when the preview
/// started. A pause during a drag therefore saves where the
/// audio actually is, not where the drag began.
fn preview_cancel_restore(pending_seek: Option<f64>, source_secs: Option<f64>, committed_secs: f64) -> f64 {
    pending_seek.or(source_secs).unwrap_or(committed_secs)
}

/// Whether an active scrobble drive may start another request.
/// The drive checks this after every wait, so disposal during a
/// refresh or a submission stops it before the next request.
fn scrobble_may_continue(disposed: bool) -> bool { !disposed }

/// Whether a Previous call that cleared a showing preview must
/// publish the restored position itself: only when no restart
/// seek and no track change already published a position.
fn previous_must_publish_restored(was_showing: bool, moved: bool, restarted: bool) -> bool {
    was_showing && !moved && !restarted
}

/// The element duration worth keeping, if any. A transcoded stream
/// holds only the remaining audio, so its duration must never
/// replace the track duration: forward seeks would clamp to the
/// rest of the stream instead of the track.
fn accepted_stream_duration(is_transcode: bool, element_duration: f64) -> Option<f64> {
    if is_transcode || !element_duration.is_finite() || element_duration <= 0.0 {
        None
    } else {
        Some(element_duration)
    }
}

/// Clamps a volume to the range the audio elements accept.
pub fn clamp_volume(volume: f64) -> f64 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn stored_volume() -> f64 { LocalStorage::get::<f64>(VOLUME_STORAGE_KEY).map_or(1.0, clamp_volume) }

/// Whether write calls may save for one music source. The admin
/// source is read-only: playback runs, but queue, scrobble and
/// star writes stay off.
fn source_allows_writes(source: &MusicSource) -> bool { source.is_writable() }

fn now_ms() -> i64 { js_sys::Date::now() as i64 }

/// Mints a playback id into an empty slot and returns it. A
/// slot that already holds an id keeps it: one play start names
/// the same attempt for registration and every retry.
fn mint_if_missing(playback_id: &mut Option<String>, sequence: &mut u64, mint: impl Fn(u64) -> String) -> String {
    if playback_id.is_none() {
        *sequence = sequence.wrapping_add(1);
        *playback_id = Some(mint(*sequence));
    }
    match playback_id {
        Some(id) => id.clone(),
        None => String::new(),
    }
}

/// One client playback attempt id for one play start. The
/// sequence keeps starts apart in one tab; time and random
/// keep tabs apart.
#[cfg(target_arch = "wasm32")]
fn mint_playback_id(sequence: u64) -> String {
    let random = (js_sys::Math::random() * 1_000_000_000.0) as u64;
    format!("pb-{}-{sequence}-{random}", now_ms())
}

/// Native tests run off-browser, so the id stays deterministic
/// there; the sequence alone keeps test attempts apart.
#[cfg(not(target_arch = "wasm32"))]
fn mint_playback_id(sequence: u64) -> String { format!("pb-0-{sequence}-0") }

/// How long a confirmed playback attempt stays submittable.
/// The server expiry is the track duration plus this window, so
/// this is the shortest attempt window; refreshing at the edge
/// keeps even a track without a catalog duration submittable.
const PLAYBACK_EVIDENCE_TTL_MS: i64 = 60_000;

/// Whether confirmed evidence has aged out at `now` on the
/// monotonic clock. A missing confirmation time counts as
/// expired, and a clock step backwards never expires early.
fn evidence_expired(confirmed_at_ms: Option<i64>, now_ms: i64) -> bool {
    match confirmed_at_ms {
        Some(at) => now_ms.saturating_sub(at) >= PLAYBACK_EVIDENCE_TTL_MS,
        None => true,
    }
}

/// The confirmation stamp of one registration answer: the
/// instant its request went out. The server counts evidence
/// age from registration, so a slow answer must not buy the
/// attempt a fresh window on this client.
fn playback_evidence_stamp(dispatched_at_ms: i64, _arrived_at_ms: i64) -> i64 { dispatched_at_ms }

/// Whether a scrobble answer recorded the play. A dropped
/// submission answers without recording, and an answer without
/// a body records nothing either.
fn scrobble_was_recorded(answer: Option<&MusicScrobbleResponseDto>) -> bool {
    answer.is_some_and(|answer| answer.recorded)
}

/// Submissions one scrobble attempt may make before it drops:
/// an unrecorded answer refreshes its evidence and retries
/// within this budget, and a failed refresh spends from the
/// same one.
const MAX_SCROBBLE_SUBMISSIONS: u8 = 3;

/// Whether an attempt with the given submissions already made
/// stays retryable for one more drive.
fn scrobble_keeps_retry(submissions_made: u8) -> bool { submissions_made < MAX_SCROBBLE_SUBMISSIONS }

/// Whether a scrobble must register or refresh its playback
/// attempt before it submits: the attempt is unconfirmed, a
/// resume after a pause let the server evidence go stale, or
/// the confirmation aged past the server window while playing.
fn scrobble_needs_registration(
    confirmed_id: Option<&str>,
    confirmed_at_ms: Option<i64>,
    evidence_stale: bool,
    now_ms: i64,
    playback_id: Option<&str>,
) -> bool {
    match playback_id {
        Some(id) if !id.is_empty() => {
            evidence_stale || confirmed_id != Some(id) || evidence_expired(confirmed_at_ms, now_ms)
        }
        _ => false,
    }
}

/// Whether one now-playing answer confirms the registration of
/// the sent attempt. A dropped report answers without an
/// attempt id and confirms nothing.
fn playback_registration_confirmed(answer: Option<&MusicNowPlayingResponseDto>, playback_id: Option<&str>) -> bool {
    let Some(answer_id) = answer.and_then(|answer| answer.playback_id.as_deref()).filter(|id| !id.is_empty()) else {
        return false;
    };
    match playback_id {
        Some(id) if !id.is_empty() => answer_id == id,
        _ => true,
    }
}

/// Monotonic milliseconds for one-shot timer deadlines. Browser
/// timers run on this clock, so a wall-clock step cannot strand
/// due work; API timestamps keep using [`now_ms`].
fn elapsed_ms() -> i64 {
    let now = window()
        .and_then(|window| window.performance())
        .map_or_else(js_sys::Date::now, |performance| performance.now());
    if now.is_finite() && now > 0.0 {
        now as i64
    } else {
        0
    }
}

/// The next queue-limit notice sequence value. Zero stays
/// reserved for "no rejection yet", even across a wrap.
fn next_queue_limit_notice(previous: u64) -> u64 {
    let next = previous.wrapping_add(1);
    if next == 0 {
        1
    } else {
        next
    }
}

/// The `time_offset` value of a transcoded stream: the same
/// numbered seconds the position display adds, fraction included,
/// so stream and display cannot disagree by a rounded second.
fn time_offset_param(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0".to_string();
    }
    let text = format!("{secs:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// What a media error of the current source does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaErrorAction {
    /// Nothing to recover: no stream is loaded.
    Ignore,
    /// Mint a fresh URL once and resume playing.
    Remint,
    /// Recovery is spent: stop, keep the position, and let the
    /// next explicit Play mint a fresh URL.
    Exhausted,
}

fn media_error_action(remint_used: bool, has_stream: bool) -> MediaErrorAction {
    if !has_stream {
        MediaErrorAction::Ignore
    } else if remint_used {
        MediaErrorAction::Exhausted
    } else {
        MediaErrorAction::Remint
    }
}

/// Whether the engine may run server queue sync at all. A
/// read-only engine (admin preview of another user's library)
/// never learned the server queue versions, so every sync entry
/// point stays off and playback remains purely local.
fn queue_sync_allowed(read_only: bool, disposed: bool, live_allows: bool) -> bool {
    !read_only && !disposed && live_allows
}

/// Whether a blocked queue kick drops the pending edits: a
/// read-only engine never syncs them, so they drain instead of
/// accumulating for the engine lifetime. Live mode keeps them
/// for the next sync, and a disposed engine drops its state.
fn blocked_kick_drains_edits(read_only: bool, disposed: bool) -> bool { read_only && !disposed }

/// What a media error on a live station does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveRemintDecision {
    /// No station is loaded, so the error is not ours to handle.
    Ignore,
    /// Mint a fresh stream URL once and reload the station.
    Remint,
    /// Recovery is spent or failed: stop playback so the bar
    /// does not keep showing a dead stream as playing.
    Stop,
}

fn live_remint_decision(remint_used: bool, has_station: bool) -> LiveRemintDecision {
    if !has_station {
        LiveRemintDecision::Ignore
    } else if remint_used {
        LiveRemintDecision::Stop
    } else {
        LiveRemintDecision::Remint
    }
}

/// Where one seek lands while its source state is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekDest {
    /// Move the loaded audio element directly.
    Direct,
    /// Reload a transcoded stream at the seek target.
    TranscodeReload,
    /// Store the target for the pending source generation; the
    /// seek applies when that source installs or loads metadata.
    PendingStore,
}

fn seek_destination(is_transcode: bool, has_stream: bool, source_current: bool, metadata_ready: bool) -> SeekDest {
    if is_transcode && has_stream && source_current {
        SeekDest::TranscodeReload
    } else if !source_current || !metadata_ready {
        // A direct seek before the metadata arrived lands nowhere:
        // the element drops or clamps it. Store the target instead;
        // every new seek replaces it, so the newest one applies
        // when the metadata handler consumes the pending seek.
        SeekDest::PendingStore
    } else {
        SeekDest::Direct
    }
}

/// The seek a reminted stream resumes at: the latest seek stored
/// while the mint ran, else the position saved at the error.
fn effective_remint_seek(saved_position: f64, pending_seek: Option<f64>) -> f64 {
    pending_seek.unwrap_or(saved_position)
}

/// Whether an accepted Play Next retires older play intents: only
/// when it starts playback on an empty queue. Inserting into a
/// running queue leaves pending selections alone.
fn play_next_begins_intent(was_empty: bool, accepted: bool) -> bool { was_empty && accepted }

#[derive(Debug, Clone)]
struct PreloadedNext {
    track_id: String,
    url: String,
    is_transcode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAdvance {
    Next,
    Previous,
}

/// The queue refetch owed after the ops sender drains. A
/// refresh request stays pending while the sender or a queue
/// read is busy, so an edit made right after a source play
/// cannot lose the refresh that follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshAfterOps {
    None,
    Refetch,
    SourcePlay(u64),
    DeferredRead,
    DeferredScroll(QueueBrowse),
    DeferredSourcePlay(u64),
}

/// A queue read deferred across a local edit, with the source
/// play intent it must recheck when it re-runs. A deferred
/// panel scroll keeps its browse direction, so it resumes as
/// a scroll at a fresh offset instead of an around-current
/// read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredQueueRead {
    Read,
    Scroll(QueueBrowse),
    SourcePlay(u64),
}

fn refresh_after_ops(
    ops_in_flight: bool,
    ops_pending_empty: bool,
    has_queue_edits: bool,
    fetch_in_flight: bool,
    source_intent: Option<u64>,
    needs_refresh: bool,
    deferred: Option<DeferredQueueRead>,
) -> RefreshAfterOps {
    if ops_in_flight || !ops_pending_empty || has_queue_edits || fetch_in_flight {
        return RefreshAfterOps::None;
    }
    match source_intent {
        Some(intent) => RefreshAfterOps::SourcePlay(intent),
        None => match deferred {
            Some(DeferredQueueRead::SourcePlay(intent)) => RefreshAfterOps::DeferredSourcePlay(intent),
            Some(DeferredQueueRead::Scroll(browse)) => RefreshAfterOps::DeferredScroll(browse),
            Some(DeferredQueueRead::Read) => RefreshAfterOps::DeferredRead,
            None if needs_refresh => RefreshAfterOps::Refetch,
            None => RefreshAfterOps::None,
        },
    }
}

/// The fresh page offset of a deferred panel scroll: the
/// window edge in its browse direction, from the window as it
/// stands after the writer drained. `None` at the queue edge
/// the scroll already reached.
fn deferred_scroll_offset(browse: QueueBrowse, window_offset: usize, loaded_len: usize, total: usize) -> Option<usize> {
    match browse {
        QueueBrowse::Down => {
            let end = window_offset + loaded_len;
            (end < total).then_some(end)
        }
        QueueBrowse::Up => (window_offset > 0).then_some(window_offset.saturating_sub(QUEUE_WINDOW_PAGE)),
        QueueBrowse::Plain => None,
    }
}

/// What a drained deferred panel scroll does next: load its
/// next page, run the refresh an acknowledged edit still owes,
/// or drop. A scroll the writer made unnecessary must never
/// strand that refresh behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeferredScrollOutcome {
    Load(usize),
    Refetch,
    Drop,
}

fn deferred_scroll_outcome(
    browse: QueueBrowse,
    window_offset: usize,
    loaded_len: usize,
    total: usize,
    needs_refresh: bool,
) -> DeferredScrollOutcome {
    match deferred_scroll_offset(browse, window_offset, loaded_len, total) {
        Some(offset) => DeferredScrollOutcome::Load(offset),
        None if needs_refresh => DeferredScrollOutcome::Refetch,
        None => DeferredScrollOutcome::Drop,
    }
}

/// Whether a reconciled page keeps the local selection: only
/// when the selection changed while the read ran. An untouched
/// selection adopts the server current instead.
fn should_preserve_selection(captured_entry: Option<u64>, current_entry: Option<u64>) -> bool {
    current_entry.is_some() && captured_entry != current_entry
}

/// The autoplay intent a reconciled reload follows: the latest
/// one. A pause pressed while the read ran wins over the intent
/// captured at dispatch.
fn reconciled_autoplay(_at_dispatch: bool, latest: bool) -> bool { latest }

/// Whether a source play refetch may autoplay: its intent is
/// still current and no pause landed while the read ran.
fn source_refetch_autoplay(intent_current: bool, stopped_while_reading: bool) -> bool {
    intent_current && !stopped_while_reading
}

/// What a source play refetch does with the track its page
/// leaves current: play the accepted source track from zero,
/// or recover the saved queue when the page is a structural
/// rollback (its revision stayed older than the acknowledged
/// source write, so the server never stored that write).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceRefetchLoad {
    AcceptedSource,
    RecoveredQueue,
}

fn source_refetch_load(rollback: bool) -> SourceRefetchLoad {
    if rollback {
        SourceRefetchLoad::RecoveredQueue
    } else {
        SourceRefetchLoad::AcceptedSource
    }
}

/// Whether a metadata arrival publishes an update although
/// nothing is playing: the effective duration changed, or a
/// pending seek landed on the element.
fn metadata_publish_needed(duration_before: f64, duration_after: f64, seek_applied: bool) -> bool {
    seek_applied || duration_before != duration_after
}

/// Whether the position tick has anything to do: playing,
/// starting playback, or showing a seek preview. The interval
/// only runs inside this gate.
fn tick_wanted(playing: bool, pending_play: bool, position_preview: bool) -> bool {
    playing || pending_play || position_preview
}

/// Whether the periodic position save is due. Live playback never
/// qualifies: the tick reads the radio stream position, which must
/// not overwrite the queue track resume position.
fn periodic_position_due(
    playing: bool,
    position_preview: bool,
    live: bool,
    has_current: bool,
    position_secs: f64,
    last_save_secs: f64,
) -> bool {
    playing
        && !position_preview
        && !live
        && has_current
        && position_secs - last_save_secs >= POSITION_SAVE_INTERVAL_SECS
}

/// The deferred read state of one engine state, for the refresh
/// decision after the ops sender drains.
fn deferred_read(state: &EngineState) -> Option<DeferredQueueRead> {
    match state.deferred_source_play {
        Some(intent) => Some(DeferredQueueRead::SourcePlay(intent)),
        None => match state.deferred_scroll {
            Some(browse) => Some(DeferredQueueRead::Scroll(browse)),
            None if state.queue_read_deferred => Some(DeferredQueueRead::Read),
            None => None,
        },
    }
}

/// The displayed second of one position reading: the floor,
/// with unusable readings at zero.
fn position_emit_second(position_secs: f64) -> i64 {
    if position_secs.is_finite() && position_secs > 0.0 {
        position_secs.floor() as i64
    } else {
        0
    }
}

/// Whether a position tick publishes: only while playing, never
/// for a preview, and only once per displayed second.
fn should_emit_position(playing: bool, preview: bool, last_second: Option<i64>, position_secs: f64) -> bool {
    playing && !preview && last_second != Some(position_emit_second(position_secs))
}

/// Whether a reconciled queue selection differs from the one
/// held right before the page applied: entry ids decide when
/// both sides know theirs, track ids otherwise, so selecting
/// the same track at another entry still reloads it. A track
/// change reloads even at the same entry id: after a rollback
/// the recovered page can hold another track at the entry the
/// browser still plays from, and only the track id tells.
fn selection_changed(
    before_entry: Option<u64>,
    after_entry: Option<u64>,
    before_track: Option<&str>,
    after_track: Option<&str>,
) -> bool {
    if matches!((before_track, after_track), (Some(before), Some(after)) if before != after) {
        return true;
    }
    match (before_entry, after_entry) {
        (Some(before), Some(after)) => before != after,
        _ => (before_entry, before_track) != (after_entry, after_track),
    }
}

/// Whether a queue read that started earlier may apply its page:
/// only while the local edit epoch stayed put, no local ops are
/// pending, and the page is not older than the revision already
/// acknowledged. Anything else defers and re-reads after the
/// sender drains, so a stale page never merges into (or replaces)
/// an optimistic window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueReadAction {
    Apply,
    Defer,
    /// A repeated page from an older structural revision: the
    /// held acknowledgement names a queue revision the server
    /// never stored (for example across a restart), so the
    /// caller forgets the held versions and reconciles around
    /// the current entry instead of replaying the same read.
    Reconcile,
}

fn queue_read_action(
    captured_epoch: u64,
    current_epoch: u64,
    ops_pending: bool,
    page_revision: u64,
    known_revision: Option<u64>,
    structural_retries: u8,
) -> QueueReadAction {
    if captured_epoch != current_epoch || ops_pending {
        return QueueReadAction::Defer;
    }
    if known_revision.is_some_and(|known| page_revision < known) {
        return if structural_rollback_recovers(structural_retries) {
            QueueReadAction::Reconcile
        } else {
            QueueReadAction::Defer
        };
    }
    QueueReadAction::Apply
}

/// Fresh defers an older structural revision earns before the
/// read reconciles around the current entry: one deferred
/// re-read may be a delayed answer, a second one is a rollback.
const MAX_STRUCTURAL_ROLLBACK_RETRIES: u8 = 1;

/// Whether repeated structural rollbacks have spent their
/// deferral: the next older-revision page reconciles instead.
fn structural_rollback_recovers(retries_used: u8) -> bool { retries_used >= MAX_STRUCTURAL_ROLLBACK_RETRIES }

/// Whether a deferred read defers only because its page carries
/// an older structural revision: no local edit raced the read,
/// no ops are pending, and the page predates the held revision.
/// Only this defer counts against the structural retry budget;
/// edit-raced defers keep deferring for free.
fn structural_defer(
    captured_epoch: u64,
    current_epoch: u64,
    ops_pending: bool,
    page_revision: u64,
    known_revision: Option<u64>,
) -> bool {
    captured_epoch == current_epoch && !ops_pending && known_revision.is_some_and(|known| page_revision < known)
}

/// Whether a missing-version fill captured at one read generation
/// may land in the current queue: only while no conflict
/// recovery has cleared the versions since the capture. A local
/// edit alone never advances the generation, so an initial
/// restore can still supply a missing version when an edit
/// cancels its row restoration.
fn version_fill_allowed(captured_generation: u64, current_generation: u64) -> bool {
    captured_generation == current_generation
}

/// Whether a position write acknowledgment still belongs to
/// the version generation it was sent under: a version reset
/// (conflict recovery or a rollback reconcile) advances the
/// generation, so an answer from before it never overwrites
/// the recovered versions. The writer releases either way.
fn position_ack_applies(sent_generation: u64, current_generation: u64) -> bool { sent_generation == current_generation }

/// What a rejected page merge does next. A merged page chains the
/// edge prefetch because the window advanced; a page of a newer
/// revision reconciles with one guarded read around the current
/// entry instead of prefetching the same offset again; any other
/// rejection drops quietly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MergeOutcome {
    Merged,
    Reconcile,
    Dropped,
}

fn merge_outcome_action(merged: bool, page_revision: u64, known_revision: Option<u64>) -> MergeOutcome {
    if merged {
        return MergeOutcome::Merged;
    }
    match known_revision {
        Some(known) if known == page_revision => MergeOutcome::Dropped,
        _ => MergeOutcome::Reconcile,
    }
}

/// Whether unacknowledged local ops exist right now: the sender
/// in flight, its pending queue, or edits the queue still holds.
fn read_ops_pending(state: &EngineState) -> bool {
    state.queue_write_in_flight == Some(QueueWriteKind::Ops)
        || !state.ops_pending.is_empty()
        || state.queue.has_pending_edits()
}

/// Whether an acknowledged source play refetch loads its
/// accepted track: only while its intent is still the latest
/// selection. A pause that landed during the read suppresses
/// the autoplay only, never the source replacement, so the
/// paused player shows the track it actually holds.
fn source_refetch_should_load(intent_current: bool, _stopped_while_reading: bool) -> bool { intent_current }

/// Fresh reads an older page earns before reconciliation
/// recovers to the server page: a first older answer may be a
/// delayed response, so it gets exactly one retry.
const MAX_OLDER_PAGE_RETRIES: u8 = 1;

/// What reconciliation does with a page older than the held
/// position version whose rows lack the held selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OlderPageAction {
    RetryOnce,
    Recover,
}

/// Bounds older-page reconciliation: retry once for a delayed
/// answer, then recover to the server page as the truth instead
/// of deferring and re-reading the same page forever.
fn older_page_action(retries_used: u8) -> OlderPageAction {
    if retries_used < MAX_OLDER_PAGE_RETRIES {
        OlderPageAction::RetryOnce
    } else {
        OlderPageAction::Recover
    }
}

/// How an explicit Play or Resume publishes now playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExplicitPlayNowPlaying {
    Direct,
    ViaLoad,
}

/// An explicit Play always publishes now playing for the current
/// playback id: a loaded stream reports directly, an unloaded
/// one reports when its load lands playing. Scrobble retries
/// never take this path; they stay on the silent refresh route.
fn explicit_play_now_playing_action(needs_load: bool) -> ExplicitPlayNowPlaying {
    if needs_load {
        ExplicitPlayNowPlaying::ViaLoad
    } else {
        ExplicitPlayNowPlaying::Direct
    }
}

/// A failed page read releases the pending past-window move:
/// no later fetch retries it against a window that stayed put.
fn settle_pending_advance(pending: Option<(PendingAdvance, u8)>, fetch_ok: bool) -> Option<(PendingAdvance, u8)> {
    if fetch_ok {
        pending
    } else {
        None
    }
}

/// How a fetched queue page joins the loaded window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueBrowse {
    Plain,
    Down,
    Up,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AudioEventKind {
    Ended,
    Error,
    LoadedMetadata,
    TimeUpdate,
}

/// Reads one queue page under the queue deadline, body read
/// included. A stalled read settles through the same failure
/// path as an error.
async fn fetch_queue_page(
    service: &MusicService,
    offset: usize,
    around_current: bool,
) -> Result<MusicQueuePageDto, crate::error::Error> {
    let get = service.get_queue(offset, QUEUE_WINDOW_PAGE, around_current).fuse();
    let deadline = TimeoutFuture::new(QUEUE_GET_TIMEOUT_MS).fuse();
    futures::pin_mut!(get);
    futures::pin_mut!(deadline);
    match futures::future::select(get, deadline).await {
        Either::Left((Ok(Some(page)), _)) => Ok(page),
        Either::Left((Ok(None), _)) => Err(crate::error::Error::RequestError),
        Either::Left((Err(err), _)) => Err(err),
        Either::Right(((), _)) => Err(crate::error::Error::RequestError),
    }
}

/// One qualifying play whose submission dropped or never
/// confirmed, kept retryable after the player advanced past
/// its track: later ticks drive it until it records or its
/// bounded submission budget runs out.
/// Deadline of one scrobble request, body read included: a
/// stalled registration or submission settles as unknown and
/// releases the driver instead of blocking later attempts.
pub const SCROBBLE_REQUEST_TIMEOUT_MS: u32 = 10_000;
/// Delay before a kept scrobble retry drives again.
pub const SCROBBLE_RETRY_DELAY_MS: i64 = 1_000;
/// Most playback attempts the client retains at once. The map
/// evicts the oldest terminal attempt first when full.
pub const MAX_SCROBBLE_ATTEMPTS: usize = 16;

/// Whether the single queue writer may send now: only one write
/// runs at a time in either direction, and a current-writing
/// batch additionally needs the acknowledged position version.
fn queue_write_may_send(writer_busy: bool, writes_current: bool, position_version_known: bool) -> bool {
    !writer_busy && (!writes_current || position_version_known)
}

/// Whether the queue writer starts a version read itself: a
/// version the next write needs is unknown and no other reader
/// (window read, restore read, or an armed retry) is already
/// on its way. A position save needs both version slots, the
/// ops writer only the position version; the caller passes
/// which set it is missing.
fn queue_writer_read_needed(
    versions_known: bool,
    read_in_flight: bool,
    restore_in_flight: bool,
    retry_armed: bool,
) -> bool {
    !versions_known && !read_in_flight && !restore_in_flight && !retry_armed
}

/// Whether a due position save whose versions are missing
/// requests version recovery: same readerless state the queue
/// writer starts a read for, so a failed recovery read cannot
/// strand the pending save behind rearmed timers forever.
/// Both version slots must be known before a save can send.
fn due_save_requests_version_recovery(
    versions_known: bool,
    read_in_flight: bool,
    restore_in_flight: bool,
    retry_armed: bool,
) -> bool {
    queue_writer_read_needed(versions_known, read_in_flight, restore_in_flight, retry_armed)
}

/// Whether a source refetch that leaves no current track stops
/// playback instead of loading one: the recovered queue is
/// empty, so the track the player still holds is gone on the
/// server and must not keep sounding under a hidden bar.
fn source_refetch_stops_without_current(current_is_some: bool) -> bool { !current_is_some }

/// Runs one scrobble request under its deadline, body read
/// included. A timeout answers like a failed request: the
/// outcome is unknown, so the attempt stays retryable within
/// its budget and the server deduplicates the playback id.
async fn scrobble_call<T>(
    future: impl std::future::Future<Output = Result<Option<T>, crate::error::Error>>,
) -> Result<Option<T>, crate::error::Error> {
    let call = future.fuse();
    let deadline = TimeoutFuture::new(SCROBBLE_REQUEST_TIMEOUT_MS).fuse();
    futures::pin_mut!(call);
    futures::pin_mut!(deadline);
    match futures::future::select(call, deadline).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => Err(crate::error::Error::RequestError),
    }
}

/// Renews the evidence of one retained attempt through the
/// refresh route, which never publishes now playing for the old
/// track. Every Web attempt carries a minted playback id by the
/// time it drives, so a retained retry never falls back to the
/// now-playing registration that would claim the current slot.
async fn refresh_playback_evidence(
    service: &MusicService,
    track_id: &str,
    playback_id: &str,
) -> Result<Option<MusicNowPlayingResponseDto>, crate::error::Error> {
    let body = MusicPlaybackRefreshRequestDto { playback_id: playback_id.to_string(), track_id: track_id.to_string() };
    service.post_playback_refresh(&body).await
}

/// The attempt id a confirmed registration answer binds this
/// drive to: the answer id when it confirms the sent attempt,
/// and a server-minted replacement when the sent id was missing
/// or unusable. A dropped answer binds nothing.
fn adopted_playback_id(answer: Option<&MusicNowPlayingResponseDto>, sent: Option<&str>) -> Option<String> {
    if playback_registration_confirmed(answer, sent) {
        answer.and_then(|answer| answer.playback_id.clone()).filter(|id| !id.is_empty())
    } else {
        None
    }
}

/// The map key of one playback attempt. An attempt without a
/// playback id shares the empty key of its single play start.
fn scrobble_attempt_key(playback_id: Option<&str>) -> String { playback_id.unwrap_or_default().to_string() }

/// One playback attempt the player heard long enough to report.
#[derive(Debug, PartialEq, Eq)]
struct DueScrobble {
    key: String,
    track_id: String,
    playback_id: Option<String>,
    submissions_made: u8,
}

/// One qualifying play by playback id, with the budget it spent.
/// A recorded attempt and a spent attempt stay terminal in the
/// bounded map, so later ticks for the same playback can never
/// start a fresh budget or a second sender.
#[derive(Debug, Default, PartialEq, Eq)]
struct ScrobbleAttempt {
    track_id: String,
    playback_id: Option<String>,
    submissions_made: u8,
    qualifying: bool,
    terminal: bool,
    in_flight: bool,
    retry_at_ms: Option<i64>,
}

/// The scrobble attempts of recent play starts, oldest first.
/// Ticks and track ends only mark an attempt qualifying; the
/// single driver sends, one attempt at a time.
#[derive(Debug, Default)]
struct ScrobbleAttempts {
    by_key: HashMap<String, ScrobbleAttempt>,
    order: VecDeque<String>,
}

impl ScrobbleAttempts {
    fn new() -> Self { Self::default() }

    #[cfg(test)]
    fn len(&self) -> usize { self.by_key.len() }

    /// Marks one playback qualifying. Returns false when the
    /// attempt is already qualifying or terminal, so no caller
    /// starts a second drive for it.
    fn mark_qualifying(&mut self, track_id: &str, playback_id: Option<&str>) -> bool {
        let key = scrobble_attempt_key(playback_id);
        if let Some(attempt) = self.by_key.get_mut(&key) {
            if attempt.terminal || attempt.qualifying {
                return false;
            }
            attempt.qualifying = true;
            return true;
        }
        self.evict_overflow();
        self.order.push_back(key.clone());
        self.by_key.insert(
            key,
            ScrobbleAttempt {
                track_id: track_id.to_string(),
                playback_id: playback_id.map(str::to_string),
                submissions_made: 0,
                qualifying: true,
                terminal: false,
                in_flight: false,
                retry_at_ms: None,
            },
        );
        true
    }

    /// Drops the oldest attempt while the map is full: terminal
    /// attempts first, then the oldest not currently sending.
    fn evict_overflow(&mut self) {
        while self.by_key.len() >= MAX_SCROBBLE_ATTEMPTS {
            let victim = self
                .order
                .iter()
                .find(|key| self.by_key.get(*key).is_some_and(|attempt| attempt.terminal && !attempt.in_flight))
                .or_else(|| {
                    self.order.iter().find(|key| self.by_key.get(*key).is_some_and(|attempt| !attempt.in_flight))
                })
                .cloned();
            let Some(victim) = victim else {
                break;
            };
            self.by_key.remove(&victim);
            self.order.retain(|key| key != &victim);
        }
    }

    /// Takes the oldest due attempt for the single driver and
    /// marks it in flight, so no second drive can take it.
    fn take_due(&mut self, now_ms: i64) -> Option<DueScrobble> {
        let key = self.order.iter().find(|key| {
            self.by_key.get(*key).is_some_and(|attempt| {
                attempt.qualifying
                    && !attempt.terminal
                    && !attempt.in_flight
                    && scrobble_keeps_retry(attempt.submissions_made)
                    && attempt.retry_at_ms.is_none_or(|retry_at| now_ms >= retry_at)
            })
        })?;
        let attempt = self.by_key.get_mut(key)?;
        attempt.in_flight = true;
        Some(DueScrobble {
            key: key.clone(),
            track_id: attempt.track_id.clone(),
            playback_id: attempt.playback_id.clone(),
            submissions_made: attempt.submissions_made,
        })
    }

    /// Settles one drive of one attempt with the budget it now
    /// carries. A recorded or spent attempt turns terminal; a
    /// kept retry waits out its delay before it is due again.
    fn settle(&mut self, key: &str, submissions_made: u8, recorded: bool, now_ms: i64) {
        let Some(attempt) = self.by_key.get_mut(key) else {
            return;
        };
        attempt.submissions_made = submissions_made;
        attempt.in_flight = false;
        if recorded || !scrobble_keeps_retry(submissions_made) {
            attempt.terminal = true;
            attempt.qualifying = false;
            attempt.retry_at_ms = None;
        } else {
            attempt.retry_at_ms = Some(now_ms.saturating_add(SCROBBLE_RETRY_DELAY_MS));
        }
    }

    /// Names a still-unnamed attempt with the id its drive
    /// minted or the server returned, so the next drive and
    /// every submission retry send that same attempt. Returns
    /// false for an unknown key or an attempt that loses its
    /// existing name to a different one.
    fn set_playback_id(&mut self, key: &str, playback_id: &str) -> bool {
        if playback_id.is_empty() {
            return false;
        }
        let Some(attempt) = self.by_key.get_mut(key) else {
            return false;
        };
        match &attempt.playback_id {
            Some(existing) if existing != playback_id => false,
            Some(_) => true,
            None => {
                attempt.playback_id = Some(playback_id.to_string());
                true
            }
        }
    }

    /// Replaces the name of one attempt with the id the server
    /// returned for its registration, so retries submit the
    /// attempt the server holds. Returns false for an unknown
    /// key.
    fn replace_playback_id(&mut self, key: &str, playback_id: &str) -> bool {
        if playback_id.is_empty() {
            return false;
        }
        let Some(attempt) = self.by_key.get_mut(key) else {
            return false;
        };
        attempt.playback_id = Some(playback_id.to_string());
        true
    }

    /// Whether the attempt of one playback already counted or
    /// spent its budget, so ticks leave it alone.
    #[cfg(test)]
    fn is_terminal(&self, playback_id: Option<&str>) -> bool {
        self.by_key.get(&scrobble_attempt_key(playback_id)).is_some_and(|attempt| attempt.terminal)
    }

    /// The earliest instant a kept retry becomes due again.
    fn earliest_retry_at(&self) -> Option<i64> {
        self.order
            .iter()
            .filter_map(|key| self.by_key.get(key))
            .filter(|attempt| {
                attempt.qualifying
                    && !attempt.terminal
                    && !attempt.in_flight
                    && scrobble_keeps_retry(attempt.submissions_made)
            })
            .filter_map(|attempt| attempt.retry_at_ms)
            .min()
    }
}

/// Which write the single queue writer currently runs: a
/// position save or an ops batch, never both at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueWriteKind {
    Position,
    Ops,
}

/// One audio-element listener kept for removal on disposal:
/// the element it hangs on, its event name, and its closure.
type DomClosure = (HtmlAudioElement, &'static str, Closure<dyn FnMut(Event)>);

/// One media-session handler kept for removal on disposal: the
/// action name and its closure.
type MediaClosure = (&'static str, Closure<dyn FnMut(JsValue)>);

struct TickTimer {
    #[cfg(target_arch = "wasm32")]
    _interval: Interval,
}

struct EngineState {
    current_audio: Option<HtmlAudioElement>,
    next_audio: Option<HtmlAudioElement>,
    queue: MusicQueue,
    playing: bool,
    position_secs: f64,
    duration_secs: f64,
    volume: f64,
    muted: bool,
    generation: u64,
    current_stream_url: Option<String>,
    current_is_transcode: bool,
    remint_used: bool,
    pending_seek: Option<f64>,
    pending_play: bool,
    preload: Option<PreloadedNext>,
    loading_next: bool,
    scrobble_attempts: ScrobbleAttempts,
    scrobble_in_flight: bool,
    scrobble_timer: Option<Timeout>,
    playback_confirmed_id: Option<String>,
    playback_confirmed_at_ms: Option<i64>,
    stop_generation: u64,
    playback_id: Option<String>,
    playback_seq: u64,
    evidence_stale: bool,
    position_debouncer: PositionSyncDebouncer,
    queue_write_in_flight: Option<QueueWriteKind>,
    seek_coalescer: SeekCoalescer,
    seek_base: Option<f64>,
    seek_timeout: Option<Timeout>,
    position_preview: bool,
    position_preview_before: Option<f64>,
    position_timeout: Option<Timeout>,
    tick_interval: Option<TickTimer>,
    poll_interval: Option<Interval>,
    live: LiveMode,
    listeners: Vec<(usize, Callback<PlayerEvent>)>,
    next_listener_id: usize,
    dom_closures: Vec<DomClosure>,
    media_closures: Vec<MediaClosure>,
    disposed: bool,
    restore_guard: RestoreGuard,
    restore_retry: Option<Timeout>,
    queue_rows_snapshot: Rc<Vec<QueuedTrack>>,
    source_play_refresh: Option<u64>,
    queue_refresh_after_ops: bool,
    queue_revision: u64,
    play_intents: SearchGuard,
    ops_pending: VecDeque<PendingEdit>,
    writer_read_in_flight: bool,
    writer_read_retry: Option<Timeout>,
    window_fetch_in_flight: bool,
    queue_read_deferred: bool,
    deferred_scroll: Option<QueueBrowse>,
    deferred_source_play: Option<u64>,
    position_emit_second: Option<i64>,
    pending_advance: Option<(PendingAdvance, u8)>,
    older_page_retries: u8,
    structural_rollback_retries: u8,
    last_position_save_secs: f64,
    heard: HeardTracker,
    transcode_offset_secs: f64,
    source_generation: u64,
    queue_limit_notice: u64,
}

impl EngineState {
    /// Names the current play start when it has no playback id
    /// yet, so qualification and every submission retry send
    /// the same attempt.
    fn ensure_playback_id(&mut self) {
        let _ = mint_if_missing(&mut self.playback_id, &mut self.playback_seq, mint_playback_id);
    }
}

/// The music player engine. It owns the two audio elements and the
/// queue, and runs outside the Yew render loop: components read a
/// snapshot and re-render on the events the engine emits.
#[derive(Clone)]
pub struct MusicPlayerEngine {
    state: Rc<RefCell<EngineState>>,
    service: Rc<MusicService>,
}

impl MusicPlayerEngine {
    pub fn new(service: Rc<MusicService>) -> Self {
        let current_audio = create_audio_element();
        let next_audio = create_audio_element();
        let volume = stored_volume();
        apply_volume(current_audio.as_ref(), volume, false);
        apply_volume(next_audio.as_ref(), volume, false);
        let state = Rc::new(RefCell::new(EngineState {
            current_audio,
            next_audio,
            queue: MusicQueue::new(),
            playing: false,
            position_secs: 0.0,
            duration_secs: 0.0,
            volume,
            muted: false,
            generation: 0,
            current_stream_url: None,
            current_is_transcode: false,
            remint_used: false,
            pending_seek: None,
            pending_play: false,
            preload: None,
            loading_next: false,
            scrobble_attempts: ScrobbleAttempts::new(),
            scrobble_in_flight: false,
            scrobble_timer: None,
            playback_confirmed_id: None,
            playback_confirmed_at_ms: None,
            stop_generation: 0,
            playback_id: None,
            playback_seq: 0,
            evidence_stale: false,
            position_debouncer: PositionSyncDebouncer::new(),
            queue_write_in_flight: None,
            seek_coalescer: SeekCoalescer::new(),
            seek_base: None,
            seek_timeout: None,
            position_preview: false,
            position_preview_before: None,
            position_timeout: None,
            tick_interval: None,
            poll_interval: None,
            live: LiveMode::new(),
            listeners: Vec::new(),
            next_listener_id: 1,
            dom_closures: Vec::new(),
            media_closures: Vec::new(),
            disposed: false,
            restore_guard: RestoreGuard::new(),
            restore_retry: None,
            queue_rows_snapshot: Rc::new(Vec::new()),
            source_play_refresh: None,
            queue_refresh_after_ops: false,
            queue_revision: 0,
            play_intents: SearchGuard::new(),
            ops_pending: VecDeque::new(),
            writer_read_in_flight: false,
            writer_read_retry: None,
            window_fetch_in_flight: false,
            queue_read_deferred: false,
            deferred_scroll: None,
            deferred_source_play: None,
            position_emit_second: None,
            pending_advance: None,
            older_page_retries: 0,
            structural_rollback_retries: 0,
            last_position_save_secs: 0.0,
            heard: HeardTracker::new(),
            transcode_offset_secs: 0.0,
            source_generation: 0,
            queue_limit_notice: 0,
        }));
        let engine = Self { state: state.clone(), service: service.clone() };
        engine.attach_audio_events();
        engine.start_poll_interval();
        engine.register_media_session_handlers();
        engine
    }

    fn from_state(state: Rc<RefCell<EngineState>>, service: Rc<MusicService>) -> Self { Self { state, service } }

    /// Whether this engine may write to the server. Read-only
    /// playback skips queue sync, scrobble, now playing and star
    /// writes; the service layer rejects them too.
    fn read_only(&self) -> bool { !source_allows_writes(self.service.source()) }

    fn upgrade(weak: &Weak<RefCell<EngineState>>, service: &Rc<MusicService>) -> Option<Self> {
        let state = weak.upgrade()?;
        // A disposed engine drops its timers and listeners, so a
        // late timer, media, or audio event must not revive it.
        if state.borrow().disposed {
            return None;
        }
        Some(Self::from_state(state, Rc::clone(service)))
    }

    fn is_disposed(&self) -> bool { self.state.borrow().disposed }

    /// Tears the engine down for good: both audio elements stop
    /// and lose their sources, every timer drops (dropping a
    /// timer cancels it), the audio and media-session listeners
    /// come off, the media session clears, and subscribers drop.
    /// The disposed flag plus the generation bump make every
    /// captured async completion inert afterwards.
    pub fn dispose(&self) {
        let (dom, media, audios) = {
            let mut state = self.state.borrow_mut();
            if state.disposed {
                return;
            }
            Self::dispose_locked(&mut state);
            (
                std::mem::take(&mut state.dom_closures),
                std::mem::take(&mut state.media_closures),
                [state.current_audio.clone(), state.next_audio.clone()],
            )
        };
        for (audio, event_name, closure) in &dom {
            let _ = audio.remove_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref());
        }
        drop(dom);
        if let Some(session) = media_session() {
            if let Ok(handler) = js_sys::Reflect::get(&session, &JsValue::from("setActionHandler")) {
                if let Ok(handler) = handler.dyn_into::<js_sys::Function>() {
                    for (name, _) in &media {
                        let _ = handler.call2(&session, &JsValue::from(*name), &JsValue::NULL);
                    }
                }
            }
            let _ = js_sys::Reflect::set(&session, &JsValue::from("metadata"), &JsValue::NULL);
            let _ = js_sys::Reflect::set(&session, &JsValue::from("playbackState"), &JsValue::from("none"));
        }
        drop(media);
        for audio in audios.into_iter().flatten() {
            let _ = audio.pause();
            audio.set_src("");
            audio.load();
        }
    }

    /// The locked half of disposal: flags, generation, playback
    /// state, timers, and subscribers. DOM cleanup that needs
    /// the drained closures and elements runs after the lock.
    fn dispose_locked(state: &mut EngineState) {
        state.disposed = true;
        state.generation = state.generation.wrapping_add(1);
        state.play_intents.invalidate();
        state.stop_generation = state.stop_generation.wrapping_add(1);
        state.source_generation = 0;
        state.playing = false;
        state.pending_play = false;
        state.tick_interval = None;
        state.poll_interval = None;
        state.position_timeout = None;
        state.seek_timeout = None;
        state.scrobble_timer = None;
        state.restore_retry = None;
        state.writer_read_retry = None;
        state.listeners.clear();
        // The closure vecs stay for the caller to drain: they
        // come off their elements before they drop.
    }

    /// Clears a showing seek preview and reports whether one was
    /// showing, so the caller publishes the restored position.
    /// The committed position saved when the preview started
    /// returns, so a pause or play during a drag never publishes
    /// or saves the previewed value.
    fn clear_position_preview_locked(state: &mut EngineState) -> bool {
        let was_showing = state.position_preview;
        state.position_preview = false;
        if let Some(committed) = state.position_preview_before.take() {
            state.position_secs = committed;
        }
        was_showing
    }

    /// Playback position of the current source, when its audio
    /// element is the live one.
    fn current_source_secs_locked(state: &EngineState) -> Option<f64> {
        if Self::source_is_current(state) {
            state
                .current_audio
                .as_ref()
                .map(|audio| effective_position(audio.current_time(), state.transcode_offset_secs))
        } else {
            None
        }
    }

    /// Clears a showing seek preview for Pause and Previous: the
    /// restored position is the real playhead (or the pending
    /// committed seek), not the position held when the drag
    /// started. Reports whether one was showing.
    fn cancel_preview_at_real_position_locked(state: &mut EngineState, source_secs: Option<f64>) -> bool {
        let was_showing = state.position_preview;
        state.position_preview = false;
        if let Some(committed) = state.position_preview_before.take() {
            state.position_secs = preview_cancel_restore(state.pending_seek, source_secs, committed);
        } else if was_showing {
            state.position_secs = preview_cancel_restore(state.pending_seek, source_secs, state.position_secs);
        }
        was_showing
    }

    /// Ends playback at the queue end: the stream url, transcode
    /// offset, pending seek, and playback id all reset with the
    /// track flags, so the next explicit play starts fresh.
    fn finish_queue_end_locked(state: &mut EngineState) {
        state.playing = false;
        Self::reset_track_flags_locked(state);
    }

    /// Registers a listener and returns its id for removal.
    pub fn subscribe(&self, callback: Callback<PlayerEvent>) -> usize {
        let mut state = self.state.borrow_mut();
        let id = state.next_listener_id;
        state.next_listener_id += 1;
        state.listeners.push((id, callback));
        id
    }

    pub fn unsubscribe(&self, id: usize) {
        self.state.borrow_mut().listeners.retain(|(listener_id, _)| *listener_id != id);
    }

    fn notify(&self, event: PlayerEvent) {
        if self.is_disposed() {
            return;
        }
        let listeners: Vec<Callback<PlayerEvent>> =
            self.state.borrow().listeners.iter().map(|(_, callback)| callback.clone()).collect();
        for callback in listeners {
            callback.emit(event);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> PlayerSnapshot {
        let state = self.state.borrow();
        PlayerSnapshot {
            queue_rows: state.queue_rows_snapshot.clone(),
            queue_offset: state.queue.window_offset(),
            queue_total: state.queue.total(),
            current_index: state.queue.current_index(),
            current_track: state.queue.current_track().cloned(),
            playing: state.playing,
            position_secs: state.position_secs,
            duration_secs: state.duration_secs,
            volume: if state.muted { 0.0 } else { state.volume },
            muted: state.muted,
            shuffle: state.queue.is_shuffle(),
            live: state.live.station().cloned(),
            queue_limit_notice: state.queue_limit_notice,
        }
    }

    /// Records a queue mutation: bumps the revision the queue
    /// restore compares against and rebuilds the shared queue
    /// snapshot. Position ticks never touch either. A local edit
    /// also cancels an open restore sequence and its armed retry:
    /// the saved queue must never overwrite the edited one.
    fn touch_queue_locked(state: &mut EngineState) {
        state.queue_revision = state.queue_revision.wrapping_add(1);
        state.queue_rows_snapshot = Rc::new(state.queue.entries().to_vec());
        let edited = state
            .restore_guard
            .sequence_revision()
            .is_some_and(|sequence_revision| sequence_revision != state.queue_revision);
        if edited && state.restore_guard.cancel_sequence() {
            state.restore_retry = None;
        }
    }

    /// Whether the audio element currently holds the source of the
    /// latest generation. Media events and ticks of a retired
    /// source must not drive the new track.
    fn source_is_current(state: &EngineState) -> bool {
        state.source_generation != 0 && state.source_generation == state.generation
    }

    /// Stops the current audio element and drops its source, so a
    /// slow URL request cannot let the old track finish under the
    /// new track's identity.
    fn stop_current_audio_locked(state: &mut EngineState) {
        state.source_generation = 0;
        // The stream marker belongs to the relinquished source: a
        // later play must load the retained queue track instead of
        // treating the stale radio URL as active.
        state.current_stream_url = None;
        if let Some(audio) = state.current_audio.clone() {
            let _ = audio.pause();
            audio.set_src("");
            audio.load();
        }
    }

    /// Flags that an edit exceeded the server queue limit, for the
    /// player bar to toast once per rejection. The queue itself
    /// stays unchanged.
    fn flag_queue_limit(&self) {
        let mut state = self.state.borrow_mut();
        state.queue_limit_notice = next_queue_limit_notice(state.queue_limit_notice);
        drop(state);
        self.notify(PlayerEvent::Queue);
    }

    /// Takes the next player-wide play intent. Async play requests
    /// capture theirs at click time and may only replace the queue
    /// while no newer selection has taken over.
    pub fn begin_play_intent(&self) -> u64 { self.state.borrow_mut().play_intents.begin() }

    /// Whether a captured play intent is still the latest one.
    #[must_use]
    pub fn is_current_play_intent(&self, intent: u64) -> bool { self.state.borrow().play_intents.is_current(intent) }

    /// Plays a fetched queue only while its play intent is current.
    /// Returns false when a newer selection already won.
    pub fn play_now_if_current(&self, intent: u64, tracks: Vec<MusicTrackDto>, start_index: usize) -> bool {
        if !self.is_current_play_intent(intent) {
            return false;
        }
        self.play_now(tracks, start_index)
    }

    /// Plays one server-side source (a playlist, album, artist
    /// or genre). The server expands the visible tracks capped
    /// at the queue limit, so no track list travels to the
    /// queue. The confirm refetches the page around the new
    /// current entry, which then starts while this selection is
    /// still the latest play intent.
    pub fn play_source(&self, source: MusicQueueSourceDto) {
        let intent = self.begin_play_intent();
        {
            let mut state = self.state.borrow_mut();
            Self::leave_live_for_queue_edit_locked(&mut state);
            state.queue.push_edit(PendingEdit::PlaySource { source, intent });
        }
        self.kick_ops();
    }

    /// Leaves live mode for a queue edit that syncs immediately.
    /// Queue sync stays off while a station plays, so a source edit
    /// made then would strand in the pending edits and land late;
    /// the edit takes ownership and the station stops.
    fn leave_live_for_queue_edit_locked(state: &mut EngineState) {
        if state.live.is_live() {
            state.live.leave();
            state.playing = false;
            state.pending_play = false;
            Self::stop_current_audio_locked(state);
        }
    }

    /// Appends one server-side source at the queue end. The
    /// server caps the expansion at the room the queue leaves
    /// under its limit. Returns false at the limit, leaving the
    /// queue unchanged.
    pub fn append_source(&self, source: MusicQueueSourceDto) -> bool {
        let accepted = {
            let mut state = self.state.borrow_mut();
            if state.queue.total() >= MAX_QUEUE_ENTRIES {
                false
            } else {
                Self::leave_live_for_queue_edit_locked(&mut state);
                state.queue.push_edit(PendingEdit::AppendSource { source });
                true
            }
        };
        if !accepted {
            self.flag_queue_limit();
            return false;
        }
        self.kick_ops();
        true
    }

    /// Plays on an audio element and routes a rejected `play()`
    /// promise back. A rejection of a retired generation leaves
    /// the newer playback alone.
    fn play_audio_element(&self, audio: HtmlAudioElement, generation: u64) {
        match audio.play() {
            Ok(promise) => {
                let engine = self.clone();
                spawn_local(async move {
                    if wasm_bindgen_futures::JsFuture::from(promise).await.is_err() {
                        engine.apply_play_rejection(generation);
                    }
                });
            }
            Err(_) => self.apply_play_rejection(generation),
        }
    }

    /// Settles a rejected play request of the current generation:
    /// playback stops reporting itself as playing, so the controls
    /// offer Play again.
    fn apply_play_rejection(&self, generation: u64) {
        let applies = {
            let mut state = self.state.borrow_mut();
            if state.generation != generation || !Self::source_is_current(&state) {
                false
            } else {
                state.playing = false;
                state.pending_play = false;
                true
            }
        };
        if applies {
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
        }
    }

    fn position_ms_locked(state: &EngineState) -> i64 {
        if state.position_secs.is_finite() && state.position_secs > 0.0 {
            (state.position_secs * 1000.0) as i64
        } else {
            0
        }
    }

    /// Marks the current position for its debounced server
    /// write. The timeout restarts with every change, so a
    /// burst of seeks writes only the newest position. Deadlines
    /// run on the monotonic clock the browser timers use.
    fn schedule_position_save(&self) {
        if self.is_disposed() || self.read_only() || !self.state.borrow().live.allows_scrobble() {
            return;
        }
        let save = {
            let state = self.state.borrow();
            state.queue.current_local_key().and_then(|local_key| {
                state.queue.track_id_for_local_key(local_key).map(|track_id| PositionSave {
                    local_key,
                    track_id: track_id.to_string(),
                    position_ms: Self::position_ms_locked(&state),
                })
            })
        };
        let Some(save) = save else { return };
        self.state.borrow_mut().position_debouncer.schedule(save, elapsed_ms());
        self.arm_position_timer(QUEUE_SYNC_DEBOUNCE_MS.max(0));
    }

    /// Arms the position-save timer for one delay. A flush that
    /// finds its save not due yet rearms for the remaining time
    /// instead of dropping the pending save.
    fn arm_position_timer(&self, delay_ms: i64) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(u32::try_from(delay_ms).unwrap_or(2000), move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.flush_position_sync();
            }
        });
        self.state.borrow_mut().position_timeout = Some(timeout);
    }

    fn flush_position_sync(&self) {
        if self.is_disposed() || self.read_only() {
            return;
        }
        // One queue writer runs at a time in both directions: a
        // save that comes due while an ops batch is in flight (or
        // another save is) stays in the debouncer as the pending
        // latest, coalesced to the newest position, and goes out
        // when the flight ends with the version it acknowledged.
        // A save whose entry id is not known yet also stays
        // pending: a seek and pause before the creating edit
        // acknowledges must not lose the position. It flushes on
        // that acknowledgment and drops only when its entry is
        // gone, so the sent save is always revalidated against
        // the current entry first.
        if self.state.borrow().queue_write_in_flight.is_some() {
            return;
        }
        let snapshot = self.state.borrow().position_debouncer.peek_due(elapsed_ms());
        let Some(save) = snapshot else {
            let rearms = {
                let state = self.state.borrow();
                state.position_debouncer.pending().is_some()
            };
            if rearms {
                let remaining = {
                    let state = self.state.borrow();
                    state.position_debouncer.due_at_ms().saturating_sub(elapsed_ms()).max(0)
                };
                self.arm_position_timer(remaining);
            }
            return;
        };
        // Revalidate against the current entry before sending:
        // the write names its entry as current on the server, so
        // a save scheduled for an entry a newer selection replaced
        // would undo that selection. Drop the stale save; the new
        // current entry schedules its own saves.
        {
            let state = self.state.borrow();
            if !position_save_is_current(
                &save,
                state.queue.current_local_key(),
                state.queue.current_track().map(|track| track.id.as_str()),
            ) {
                drop(state);
                self.state.borrow_mut().position_debouncer.clear_pending();
                return;
            }
        }
        let (entry_id, revision, position_version, known, sent_generation) = {
            let state = self.state.borrow();
            (
                state.queue.entry_id_for_local_key(save.local_key),
                state.queue.server_revision(),
                state.queue.server_position_version(),
                state.queue.has_local_key(save.local_key),
                state.queue.version_generation(),
            )
        };
        let (Some(entry_id), Some(revision), Some(position_version)) = (entry_id, revision, position_version) else {
            if known {
                self.arm_position_timer(QUEUE_SYNC_DEBOUNCE_MS.max(0));
                // A due save with missing versions requests
                // recovery when no reader runs: a failed recovery
                // read must not strand it behind rearmed timers.
                // The save stays pending and revalidates its
                // entry above before it sends with the recovered
                // versions.
                let (versions_known, read_in_flight, restore_in_flight, retry_armed) = {
                    let state = self.state.borrow();
                    (
                        state.queue.server_revision().is_some() && state.queue.server_position_version().is_some(),
                        state.window_fetch_in_flight || state.writer_read_in_flight,
                        state.restore_guard.in_flight(),
                        state.restore_guard.retry_armed() || state.writer_read_retry.is_some(),
                    )
                };
                if due_save_requests_version_recovery(versions_known, read_in_flight, restore_in_flight, retry_armed) {
                    self.maybe_start_writer_read();
                }
            } else {
                self.state.borrow_mut().position_debouncer.clear_pending();
            }
            return;
        };
        let _ = self.state.borrow_mut().position_debouncer.take_due(elapsed_ms());
        self.state.borrow_mut().queue_write_in_flight = Some(QueueWriteKind::Position);
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let body =
                MusicQueuePositionRequestDto { revision, entry_id, position_ms: save.position_ms, position_version };
            let put = service.put_queue_position(&body).fuse();
            let deadline = TimeoutFuture::new(QUEUE_PUT_TIMEOUT_MS).fuse();
            futures::pin_mut!(put);
            futures::pin_mut!(deadline);
            let outcome = futures::future::select(put, deadline).await;
            if engine.is_disposed() {
                return;
            }
            match outcome {
                Either::Left((Ok(Some(answer)), _)) => {
                    // A version reset while this write flew (scroll
                    // recovery, a rollback reconcile) retired the
                    // generation it sent under: its answer never
                    // overwrites the recovered versions, but the
                    // writer always releases.
                    if position_ack_applies(sent_generation, engine.state.borrow().queue.version_generation()) {
                        engine.state.borrow_mut().queue.set_position_version(answer.position_version);
                    }
                    engine.finish_position_send();
                }
                Either::Left((Ok(None), _)) => {
                    warn!("music queue position save answered without a body");
                    engine.finish_position_send();
                }
                Either::Left((Err(crate::error::Error::Conflict(_)), _)) => {
                    warn!("music queue position superseded by a newer queue");
                    if position_ack_applies(sent_generation, engine.state.borrow().queue.version_generation()) {
                        engine.state.borrow_mut().queue_write_in_flight = None;
                        engine.handle_queue_superseded();
                    } else {
                        engine.finish_position_send();
                    }
                }
                Either::Left((Err(err), _)) => {
                    warn!("music queue position save failed: {err}");
                    engine.finish_position_send();
                }
                Either::Right(((), _)) => {
                    warn!("music queue position save timed out after {QUEUE_PUT_TIMEOUT_MS} ms");
                    engine.finish_position_send();
                }
            }
        });
    }

    /// Ends the in-flight position write and sends the pending
    /// latest save when one came due meanwhile. Edits that
    /// waited behind the write resume now, with the version
    /// this write acknowledged.
    fn finish_position_send(&self) {
        self.state.borrow_mut().queue_write_in_flight = None;
        self.flush_position_sync();
        self.kick_ops();
    }

    /// Moves every edit the local queue queued into the ops
    /// sender and starts it when idle.
    fn kick_ops(&self) {
        let live_allows = self.state.borrow().live.allows_queue_sync();
        if !queue_sync_allowed(self.read_only(), self.is_disposed(), live_allows) {
            if blocked_kick_drains_edits(self.read_only(), self.is_disposed()) {
                self.state.borrow_mut().queue.drain_pending_edits();
            }
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            let edits = state.queue.drain_pending_edits();
            state.ops_pending.extend(edits);
        }
        self.send_next_op();
    }

    /// Sends the oldest queued edits through the single queue
    /// writer. Independent edits ride one batch in the order
    /// they were made; a batchable edit naming a fresh entry
    /// still waits for the edit that created it to land. A move
    /// carries the known server revision; every batch carries
    /// the known position version, which the server checks on
    /// batches that write the current entry.
    fn send_next_op(&self) {
        if self.is_disposed() || self.read_only() {
            return;
        }
        const MAX_OPS_BATCH: usize = 16;
        let batch: Vec<PendingEdit> = loop {
            let taken = {
                let mut state = self.state.borrow_mut();
                if state.queue_write_in_flight.is_some() || state.ops_pending.is_empty() {
                    return;
                }
                let mut pending = std::mem::take(&mut state.ops_pending);
                let taken = take_edit_batch(&mut pending, &state.queue, MAX_OPS_BATCH);
                state.ops_pending = pending;
                taken
            };
            if !taken.is_empty() {
                break taken;
            }
            // The head names an entry with no server id yet:
            // drop it like the single-edit sender did and retry
            // with the next head.
            warn!("music queue edit dropped: its entry has no server id yet");
            self.state.borrow_mut().ops_pending.pop_front();
        };
        // A current-writing batch serializes with this client's
        // own position write through the one writer and needs a
        // known version: without a version (before the first
        // read, or after a conflict cleared it) it has nothing
        // valid to carry, so the batch goes back to the head and
        // the writer starts the read that supplies the version
        // when no reader is running. The position finish and the
        // next page apply kick the sender again.
        {
            let (writes_current, version_known) = {
                let state = self.state.borrow();
                (
                    batch.iter().any(|edit| edit_may_write_current(edit, &state.queue)),
                    state.queue.server_position_version().is_some(),
                )
            };
            if !queue_write_may_send(false, writes_current, version_known) {
                let mut state = self.state.borrow_mut();
                for edit in batch.into_iter().rev() {
                    state.ops_pending.push_front(edit);
                }
                drop(state);
                if writes_current && !version_known {
                    self.maybe_start_writer_read();
                }
                return;
            }
        }
        let mut ops: Vec<shared::model::MusicQueueOp> = Vec::with_capacity(batch.len());
        let mut unresolved = false;
        {
            let state = self.state.borrow();
            for edit in &batch {
                match resolve_edit(edit, &state.queue) {
                    Some(op) => ops.push(op),
                    None => unresolved = true,
                }
            }
        }
        if unresolved || ops.len() != batch.len() {
            warn!("music queue edit dropped: its entry has no server id yet");
            self.send_next_op();
            return;
        }
        let revision = if batch.len() == 1 {
            match &batch[0] {
                PendingEdit::Move { .. } => self.state.borrow().queue.server_revision(),
                _ => None,
            }
        } else {
            None
        };
        let created_keys: Vec<u64> = batch.iter().flat_map(|edit| edit.created_local_keys().iter().copied()).collect();
        let refetch_after = batch.iter().any(|edit| {
            matches!(
                edit,
                PendingEdit::RemoveAfter { .. } | PendingEdit::ShuffleAfter { .. } | PendingEdit::AppendSource { .. }
            )
        });
        let source_play_intent = match batch.first() {
            Some(PendingEdit::PlaySource { intent, .. }) if batch.len() == 1 => Some(*intent),
            _ => None,
        };
        let position_version = self.state.borrow().queue.server_position_version();
        let body = MusicQueueOpsRequestDto { revision, position_version, ops };
        self.state.borrow_mut().queue_write_in_flight = Some(QueueWriteKind::Ops);
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let post = service.post_queue_ops(&body).fuse();
            let deadline = TimeoutFuture::new(QUEUE_PUT_TIMEOUT_MS).fuse();
            futures::pin_mut!(post);
            futures::pin_mut!(deadline);
            let outcome = futures::future::select(post, deadline).await;
            if engine.is_disposed() {
                return;
            }
            match outcome {
                Either::Left((Ok(Some(answer)), _)) => {
                    let publish_rows = {
                        let mut state = engine.state.borrow_mut();
                        state.queue_write_in_flight = None;
                        let remaps = state.queue.apply_created_ids(&created_keys, &answer.created_entry_ids);
                        for (old_key, new_key) in &remaps {
                            state.position_debouncer.remap_local_key(*old_key, *new_key);
                        }
                        let publish_rows = !remaps.is_empty();
                        if publish_rows {
                            // The acknowledged rows carry their server
                            // entry ids now: republish them to both
                            // panels without counting an acknowledgement
                            // as a local edit.
                            state.queue_rows_snapshot = Rc::new(state.queue.entries().to_vec());
                        }
                        state.queue.set_server_revision(answer.revision);
                        state.queue.set_position_version(answer.position_version);
                        if source_play_intent.is_some() {
                            state.source_play_refresh = source_play_intent;
                        }
                        if refetch_after {
                            state.queue_refresh_after_ops = true;
                        }
                        if state.ops_pending.is_empty() && !state.queue.has_pending_edits() {
                            state.queue.prune_resolved_ids();
                        }
                        publish_rows
                    };
                    if publish_rows {
                        engine.notify(PlayerEvent::Queue);
                    }
                    engine.flush_position_sync();
                    engine.send_next_op();
                    engine.maybe_refetch_after_ops();
                }
                Either::Left((Ok(None), _)) => {
                    warn!("music queue edit answered without a body");
                    engine.state.borrow_mut().queue_write_in_flight = None;
                    engine.flush_position_sync();
                    engine.send_next_op();
                    engine.maybe_refetch_after_ops();
                }
                Either::Left((Err(crate::error::Error::Conflict(_)), _)) => {
                    warn!("music queue edit superseded by a newer queue");
                    engine.state.borrow_mut().queue_write_in_flight = None;
                    engine.handle_queue_superseded();
                }
                Either::Left((Err(err), _)) => {
                    warn!("music queue edit failed: {err}");
                    engine.state.borrow_mut().queue_write_in_flight = None;
                    if created_keys.is_empty() {
                        engine.flush_position_sync();
                        engine.send_next_op();
                        engine.maybe_refetch_after_ops();
                    } else {
                        // The recovery read resumes the sender
                        // when it lands; see refetch_around_current.
                        engine.refetch_around_current();
                    }
                }
                Either::Right(((), _)) => {
                    warn!("music queue edit timed out after {QUEUE_PUT_TIMEOUT_MS} ms");
                    engine.state.borrow_mut().queue_write_in_flight = None;
                    if created_keys.is_empty() {
                        // A timed-out source play never autoplays
                        // the old queue: only an acknowledged
                        // source play starts its refetch autoplay.
                        engine.flush_position_sync();
                        engine.send_next_op();
                        engine.maybe_refetch_after_ops();
                    } else {
                        // The timed-out creation may have landed;
                        // the recovery read shows the queue it
                        // left behind and resumes the sender.
                        engine.refetch_around_current();
                    }
                }
            }
        });
    }

    /// Runs the queue refresh an acknowledged edit owes once
    /// the ops sender and the queue reader are both idle. The
    /// request stays pending in the state flags until then.
    fn maybe_refetch_after_ops(&self) {
        let action = {
            let state = self.state.borrow();
            refresh_after_ops(
                state.queue_write_in_flight == Some(QueueWriteKind::Ops),
                state.ops_pending.is_empty(),
                state.queue.has_pending_edits(),
                state.window_fetch_in_flight,
                state.source_play_refresh,
                state.queue_refresh_after_ops,
                deferred_read(&state),
            )
        };
        match action {
            RefreshAfterOps::None => {}
            RefreshAfterOps::Refetch => {
                self.state.borrow_mut().queue_refresh_after_ops = false;
                self.refetch_around_current();
            }
            RefreshAfterOps::SourcePlay(intent) => {
                self.state.borrow_mut().source_play_refresh = None;
                self.refetch_after_source_play(intent);
            }
            RefreshAfterOps::DeferredRead => {
                self.state.borrow_mut().queue_read_deferred = false;
                self.refetch_around_current();
            }
            RefreshAfterOps::DeferredScroll(browse) => {
                // Resume the scroll itself at a fresh offset
                // from the window the drained writer left. When
                // the writer left no next page, the refresh an
                // acknowledged edit still owes runs instead, so
                // it never strands behind the dead scroll.
                let outcome = {
                    let mut state = self.state.borrow_mut();
                    state.deferred_scroll = None;
                    deferred_scroll_outcome(
                        browse,
                        state.queue.window_offset(),
                        state.queue.entries().len(),
                        state.queue.total(),
                        state.queue_refresh_after_ops,
                    )
                };
                match outcome {
                    DeferredScrollOutcome::Load(offset) => self.load_queue_page_at(offset, browse),
                    DeferredScrollOutcome::Refetch => {
                        self.state.borrow_mut().queue_refresh_after_ops = false;
                        self.refetch_around_current();
                    }
                    DeferredScrollOutcome::Drop => {}
                }
            }
            RefreshAfterOps::DeferredSourcePlay(intent) => {
                self.state.borrow_mut().deferred_source_play = None;
                self.refetch_after_source_play(intent);
            }
        }
    }

    /// Starts the queue read that supplies the position version
    /// when a current-writing edit waits with no reader running:
    /// a cancelled restore or a failed first read must not strand
    /// the queued edit behind an unknown version forever. The
    /// read ending also resumes the sender.
    fn maybe_start_writer_read(&self) {
        if self.is_disposed() || self.read_only() {
            return;
        }
        let needed = {
            let state = self.state.borrow();
            queue_writer_read_needed(
                state.queue.server_revision().is_some() && state.queue.server_position_version().is_some(),
                state.window_fetch_in_flight || state.writer_read_in_flight,
                state.restore_guard.in_flight(),
                state.restore_guard.retry_armed() || state.writer_read_retry.is_some(),
            )
        };
        if needed {
            self.state.borrow_mut().writer_read_in_flight = true;
            self.refetch_around_current();
        }
    }

    /// Arms the delayed retry of a failed writer read, so a
    /// failing queue endpoint is retried on a bound instead of
    /// hammered by every sender kick.
    fn arm_writer_read_retry(&self) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(RESTORE_RETRY_MS, move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.state.borrow_mut().writer_read_retry = None;
                engine.kick_ops();
            }
        });
        self.state.borrow_mut().writer_read_retry = Some(timeout);
    }

    /// Drops every queued edit and position save after the
    /// server superseded this client, then refetches the window
    /// around the current entry.
    fn handle_queue_superseded(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.ops_pending.clear();
            state.position_debouncer = PositionSyncDebouncer::new();
            state.queue_write_in_flight = None;
            state.writer_read_in_flight = false;
            state.writer_read_retry = None;
            state.source_play_refresh = None;
            state.queue_refresh_after_ops = false;
            state.queue_read_deferred = false;
            state.deferred_scroll = None;
            state.deferred_source_play = None;
            state.queue.drain_pending_edits();
            // The recovery page is the server truth, older
            // revision and version included: forgetting the
            // in-memory acknowledgements lets it apply instead
            // of deferring forever behind them.
            state.queue.clear_server_versions();
        }
        self.refetch_around_current();
    }

    /// Refetches the page around the server current entry and
    /// adopts it, reloading the track when the current changed.
    /// A selection made while the read ran survives it by entry
    /// id when the page still holds that entry.
    /// The read captures the local edit epoch at its start: an
    /// edit made while it ran (or ops still pending when it
    /// lands) defers it instead of merging or replacing the
    /// optimistic window, and the sender drain re-reads. Landing
    /// or failing also resumes the ops sender: a failed entry
    /// creation waits on this read before later edits send.
    fn refetch_around_current(&self) {
        let (was_playing, captured_revision, captured_epoch, captured_entry, captured_version_generation) = {
            let state = self.state.borrow();
            (
                state.playing,
                state.queue_revision,
                state.queue.local_edit_epoch(),
                state.queue.current_entry_id(),
                state.queue.version_generation(),
            )
        };
        if self.state.borrow().window_fetch_in_flight {
            // The in-flight read predates this request, so park
            // the refresh: the drain runs it once the read lands.
            self.state.borrow_mut().queue_refresh_after_ops = true;
            return;
        }
        self.state.borrow_mut().window_fetch_in_flight = true;
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let fetched = fetch_queue_page(&service, 0, true).await;
            if engine.is_disposed() {
                return;
            }
            let page = match fetched {
                Ok(page) => page,
                Err(err) => {
                    warn!("music queue refetch failed: {err}");
                    let was_writer_read = {
                        let mut state = engine.state.borrow_mut();
                        state.window_fetch_in_flight = false;
                        state.older_page_retries = 0;
                        state.structural_rollback_retries = 0;
                        state.pending_advance = settle_pending_advance(state.pending_advance, false);
                        let was_writer_read = state.writer_read_in_flight;
                        state.writer_read_in_flight = false;
                        was_writer_read
                    };
                    if was_writer_read {
                        engine.arm_writer_read_retry();
                    }
                    engine.kick_ops();
                    engine.maybe_refetch_after_ops();
                    return;
                }
            };
            let position_secs = if page.position_ms > 0 { page.position_ms as f64 / 1000.0 } else { 0.0 };
            let (changed, deferred) = {
                let mut state = engine.state.borrow_mut();
                state.window_fetch_in_flight = false;
                state.writer_read_in_flight = false;
                let current_epoch = state.queue.local_edit_epoch();
                let ops_pending = read_ops_pending(&state);
                let known_revision = state.queue.server_revision();
                let action = queue_read_action(
                    captured_epoch,
                    current_epoch,
                    ops_pending,
                    page.revision,
                    known_revision,
                    state.structural_rollback_retries,
                );
                if action == QueueReadAction::Defer {
                    if structural_defer(captured_epoch, current_epoch, ops_pending, page.revision, known_revision) {
                        state.structural_rollback_retries = state.structural_rollback_retries.saturating_add(1);
                    }
                    state.queue_read_deferred = true;
                    // A recovery read that defers behind a local
                    // edit still hands over the server version:
                    // held current-writing edits wait on it, and
                    // the deferred re-read adopts the window. The
                    // fill lands only while no conflict recovery
                    // cleared the versions since this read started.
                    if version_fill_allowed(captured_version_generation, state.queue.version_generation()) {
                        state.queue.fill_missing_position_version(page.position_version);
                    }
                    (false, true)
                } else {
                    if action == QueueReadAction::Reconcile {
                        // The fresh read is still older than the
                        // held structural revision: the held
                        // acknowledgement names a revision the
                        // server never stored (for example across
                        // a restart), so this page is the truth.
                        warn!("music queue page stayed older than the held revision; reconciling to it");
                        state.queue.clear_server_versions();
                    }
                    // A local selection made while this read ran
                    // (a click carries no edit epoch) survives
                    // the page by entry id when the page still
                    // holds it; a selection untouched during the
                    // read adopts the server current instead.
                    // The change check compares against the
                    // selection held right before applying.
                    let before_entry = state.queue.current_entry_id();
                    let before_track = Self::current_track_locked(&state).map(|track| track.id);
                    // A page older than the acknowledged position
                    // version predates the acknowledged selection.
                    // While its rows hold that entry the queue
                    // keeps it; when they do not, deferring hands
                    // the read to a fresh fetch instead of pairing
                    // the newer held version with the older page
                    // current (and its older position).
                    let mut page_older =
                        state.queue.server_position_version().is_some_and(|held| page.position_version < held);
                    let selection_missing = page_older
                        && before_entry
                            .is_some_and(|entry| !page.entries.iter().any(|queued| queued.entry_id == entry));
                    let recover_older =
                        selection_missing && older_page_action(state.older_page_retries) == OlderPageAction::Recover;
                    if selection_missing && !recover_older {
                        state.older_page_retries = state.older_page_retries.saturating_add(1);
                        state.queue_read_deferred = true;
                        (false, true)
                    } else {
                        if recover_older {
                            // The fresh read is still older: the
                            // held acknowledgement names state the
                            // server never stored (for example
                            // across a restart), so the page is
                            // the truth. Clearing the held
                            // versions lets it apply instead of
                            // deferring into the same read forever.
                            warn!("music queue page stayed older than the held position version; recovering to it");
                            state.queue.clear_server_versions();
                            page_older = false;
                        }
                        state.older_page_retries = 0;
                        state.structural_rollback_retries = 0;
                        let applied = if state.queue_revision == captured_revision {
                            state.queue.replace_window(&page);
                            true
                        } else if state.queue.server_revision() == Some(page.revision) {
                            state.queue.merge_extend(&page)
                        } else {
                            state.queue.replace_window(&page);
                            true
                        };
                        if applied {
                            if should_preserve_selection(captured_entry, before_entry) || page_older {
                                if let Some(entry_id) = before_entry {
                                    state.queue.select_entry_id(entry_id);
                                }
                            }
                            Self::touch_queue_locked(&mut state);
                        }
                        let after_entry = state.queue.current_entry_id();
                        let after_track = Self::current_track_locked(&state).map(|track| track.id);
                        let changed = applied
                            && selection_changed(
                                before_entry,
                                after_entry,
                                before_track.as_deref(),
                                after_track.as_deref(),
                            );
                        (changed, false)
                    }
                }
            };
            if deferred {
                engine.kick_ops();
                engine.maybe_refetch_after_ops();
                return;
            }
            engine.notify(PlayerEvent::Queue);
            engine.kick_ops();
            if engine.retry_pending_advance() {
                engine.maybe_refetch_after_ops();
                return;
            }
            if changed {
                {
                    let mut state = engine.state.borrow_mut();
                    state.position_secs = position_secs;
                    Self::reset_track_flags_locked(&mut state);
                    state.position_secs = position_secs;
                    state.last_position_save_secs = position_secs;
                }
                engine.notify(PlayerEvent::Track);
                let autoplay = reconciled_autoplay(was_playing, engine.state.borrow().playing);
                engine.load_current_track(autoplay, (position_secs > 0.0).then_some(position_secs));
            }
            engine.maybe_prefetch_edge();
            engine.maybe_refetch_after_ops();
        });
    }

    /// Refetches the page around the current entry after a
    /// source play landed and starts the new current track
    /// while its play intent is still the latest selection.
    /// The intent check runs before the page merges, so a
    /// stale source answer never replaces the queue, and the
    /// page replaces the window authoritatively. A page that
    /// stays older than the acknowledged source revision is a
    /// structural rollback: the intent retires and the saved
    /// queue reconciles as recovery instead.
    fn refetch_after_source_play(&self, intent: u64) {
        let (was_playing, captured_epoch, captured_stop) = {
            let state = self.state.borrow();
            (state.playing, state.queue.local_edit_epoch(), state.stop_generation)
        };
        if self.state.borrow().window_fetch_in_flight {
            // Same parking as the plain refresh: the deferred
            // intent re-runs this read once the in-flight one lands.
            self.state.borrow_mut().deferred_source_play = Some(intent);
            return;
        }
        self.state.borrow_mut().window_fetch_in_flight = true;
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let fetched = fetch_queue_page(&service, 0, true).await;
            if engine.is_disposed() {
                return;
            }
            let page = match fetched {
                Ok(page) => page,
                Err(err) => {
                    warn!("music queue source refetch failed: {err}");
                    let mut state = engine.state.borrow_mut();
                    state.window_fetch_in_flight = false;
                    state.pending_advance = settle_pending_advance(state.pending_advance, false);
                    drop(state);
                    engine.kick_ops();
                    engine.maybe_refetch_after_ops();
                    return;
                }
            };
            if !engine.is_current_play_intent(intent) {
                engine.state.borrow_mut().window_fetch_in_flight = false;
                engine.kick_ops();
                engine.maybe_refetch_after_ops();
                return;
            }
            let saved_position_secs = if page.position_ms > 0 { page.position_ms as f64 / 1000.0 } else { 0.0 };
            let (current, deferred, refetch_load, selection_recovered) = {
                let mut state = engine.state.borrow_mut();
                state.window_fetch_in_flight = false;
                let current_epoch = state.queue.local_edit_epoch();
                let ops_pending = read_ops_pending(&state);
                let known_revision = state.queue.server_revision();
                let action = queue_read_action(
                    captured_epoch,
                    current_epoch,
                    ops_pending,
                    page.revision,
                    known_revision,
                    state.structural_rollback_retries,
                );
                if action == QueueReadAction::Defer {
                    if structural_defer(captured_epoch, current_epoch, ops_pending, page.revision, known_revision) {
                        state.structural_rollback_retries = state.structural_rollback_retries.saturating_add(1);
                    }
                    // A later local edit (for example Add to Queue
                    // after Play Album) owns the window now: keep
                    // the source intent for the re-read after the
                    // sender drains, and replace nothing here. The
                    // re-read rechecks the intent before applying.
                    state.deferred_source_play = Some(intent);
                    (None, true, SourceRefetchLoad::AcceptedSource, false)
                } else {
                    let rollback = action == QueueReadAction::Reconcile;
                    if rollback {
                        // The acknowledged source write never
                        // reached the stored queue (for example a
                        // restart before its flush): retire its
                        // autoplay intent so no retry of this read
                        // starts the older saved track as the lost
                        // source, and reconcile as recovery below.
                        state.queue.clear_server_versions();
                        state.structural_rollback_retries = 0;
                        state.play_intents.invalidate();
                    }
                    let before_entry = state.queue.current_entry_id();
                    let before_track = Self::current_track_locked(&state).map(|track| track.id);
                    state.queue.replace_window(&page);
                    state.queue.set_shuffle(false);
                    Self::touch_queue_locked(&mut state);
                    let changed = rollback
                        && selection_changed(
                            before_entry,
                            state.queue.current_entry_id(),
                            before_track.as_deref(),
                            Self::current_track_locked(&state).as_ref().map(|track| track.id.as_str()),
                        );
                    (
                        Self::current_track_locked(&state).map(|track| track.id),
                        false,
                        source_refetch_load(rollback),
                        changed,
                    )
                }
            };
            if deferred {
                engine.kick_ops();
                engine.maybe_refetch_after_ops();
                return;
            }
            engine.notify(PlayerEvent::Queue);
            engine.kick_ops();
            if engine.retry_pending_advance() {
                engine.maybe_refetch_after_ops();
                return;
            }
            match refetch_load {
                SourceRefetchLoad::AcceptedSource => {
                    let stopped = engine.state.borrow().stop_generation != captured_stop;
                    let intent_current = engine.is_current_play_intent(intent);
                    let autoplay = source_refetch_autoplay(intent_current, stopped);
                    if source_refetch_stops_without_current(current.is_some()) {
                        engine.stop_playback_without_current();
                    } else if source_refetch_should_load(intent_current, stopped) {
                        {
                            let mut state = engine.state.borrow_mut();
                            state.position_secs = 0.0;
                            Self::reset_track_flags_locked(&mut state);
                            state.position_secs = 0.0;
                            state.last_position_save_secs = 0.0;
                        }
                        engine.notify(PlayerEvent::Track);
                        engine.load_current_track(autoplay, None);
                        engine.maybe_prefetch_edge();
                    }
                }
                SourceRefetchLoad::RecoveredQueue => {
                    // The saved queue is the truth again: reload
                    // its current track at the saved position only
                    // when the selection actually changed, with
                    // the reconciled (latest) play state.
                    if source_refetch_stops_without_current(current.is_some()) {
                        engine.stop_playback_without_current();
                    } else if selection_recovered {
                        {
                            let mut state = engine.state.borrow_mut();
                            state.position_secs = saved_position_secs;
                            Self::reset_track_flags_locked(&mut state);
                            state.position_secs = saved_position_secs;
                            state.last_position_save_secs = saved_position_secs;
                        }
                        engine.notify(PlayerEvent::Track);
                        let autoplay = reconciled_autoplay(was_playing, engine.state.borrow().playing);
                        engine.load_current_track(autoplay, (saved_position_secs > 0.0).then_some(saved_position_secs));
                    }
                    engine.maybe_prefetch_edge();
                }
            }
            engine.maybe_refetch_after_ops();
        });
    }

    /// Stops audio, tick and playback state after a refetch
    /// left no current track, and tells subscribers: the
    /// recovered queue is empty, so the sounding track is gone
    /// on the server and the bar must not hide a live pause.
    fn stop_playback_without_current(&self) {
        {
            let mut state = self.state.borrow_mut();
            Self::stop_current_audio_locked(&mut state);
            state.playing = false;
            state.pending_play = false;
            state.position_debouncer.clear_pending();
            Self::reset_track_flags_locked(&mut state);
            state.position_secs = 0.0;
            state.last_position_save_secs = 0.0;
        }
        self.stop_tick_interval();
        self.update_media_session();
        self.notify(PlayerEvent::Queue);
        self.notify(PlayerEvent::Playback);
        self.notify(PlayerEvent::Track);
    }

    /// Loads more queue entries below the window on scroll.
    pub fn load_queue_down(&self) { self.load_queue_window(false); }

    /// Loads more queue entries above the window on scroll.
    pub fn load_queue_up(&self) { self.load_queue_window(true); }

    fn load_queue_window(&self, up: bool) {
        let offset = {
            let state = self.state.borrow();
            if state.window_fetch_in_flight {
                return;
            }
            let queue = &state.queue;
            if up {
                if queue.window_offset() == 0 {
                    return;
                }
                queue.window_offset().saturating_sub(QUEUE_WINDOW_PAGE)
            } else {
                let end = queue.window_offset() + queue.entries().len();
                if end >= queue.total() {
                    return;
                }
                end
            }
        };
        self.load_queue_page_at(offset, if up { QueueBrowse::Up } else { QueueBrowse::Down });
    }

    /// Fetches one queue page at `offset` into the window. The
    /// page extends the window only when it belongs to the known
    /// queue revision and no local edit landed while it ran; a
    /// read across an edit defers and re-reads after the sender
    /// drains. Panel scroll fetches also join the browse range.
    /// A merge rejected by a newer revision reconciles with one
    /// guarded read around the current entry; the edge prefetch
    /// only chains after a page actually advanced the window.
    fn load_queue_page_at(&self, offset: usize, browse: QueueBrowse) {
        let captured_epoch = {
            let state = self.state.borrow();
            if state.window_fetch_in_flight {
                return;
            }
            state.queue.local_edit_epoch()
        };
        self.state.borrow_mut().window_fetch_in_flight = true;
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let fetched = fetch_queue_page(&service, offset, false).await;
            if engine.is_disposed() {
                return;
            }
            match fetched {
                Ok(page) => {
                    let page_revision = page.revision;
                    let (merged, outcome, deferred) = {
                        let mut state = engine.state.borrow_mut();
                        state.window_fetch_in_flight = false;
                        let current_epoch = state.queue.local_edit_epoch();
                        let ops_pending = read_ops_pending(&state);
                        let known_revision = state.queue.server_revision();
                        let action = queue_read_action(
                            captured_epoch,
                            current_epoch,
                            ops_pending,
                            page.revision,
                            known_revision,
                            state.structural_rollback_retries,
                        );
                        if action == QueueReadAction::Defer {
                            if structural_defer(
                                captured_epoch,
                                current_epoch,
                                ops_pending,
                                page.revision,
                                known_revision,
                            ) {
                                state.structural_rollback_retries = state.structural_rollback_retries.saturating_add(1);
                            }
                            // A panel scroll resumes as a scroll
                            // in its direction; any other read
                            // resumes around the current entry.
                            match browse {
                                QueueBrowse::Down | QueueBrowse::Up => state.deferred_scroll = Some(browse),
                                QueueBrowse::Plain => state.queue_read_deferred = true,
                            }
                            (false, MergeOutcome::Dropped, true)
                        } else if action == QueueReadAction::Reconcile {
                            // Repeated older-revision scroll pages
                            // stop replaying the scroll: forget the
                            // held versions and reconcile around
                            // the current entry with one read.
                            state.queue.clear_server_versions();
                            state.structural_rollback_retries = 0;
                            state.deferred_scroll = None;
                            state.queue_read_deferred = false;
                            (false, MergeOutcome::Reconcile, false)
                        } else {
                            let merged = match browse {
                                QueueBrowse::Down => state.queue.merge_extend_down(&page),
                                QueueBrowse::Up => state.queue.merge_extend_up(&page),
                                QueueBrowse::Plain => state.queue.merge_extend(&page),
                            };
                            if merged {
                                state.structural_rollback_retries = 0;
                                Self::touch_queue_locked(&mut state);
                            }
                            (merged, merge_outcome_action(merged, page_revision, known_revision), false)
                        }
                    };
                    if deferred {
                        engine.kick_ops();
                        engine.maybe_refetch_after_ops();
                        return;
                    }
                    if merged {
                        engine.notify(PlayerEvent::Queue);
                    }
                    engine.kick_ops();
                    match outcome {
                        MergeOutcome::Merged => {
                            if !engine.retry_pending_advance() {
                                engine.maybe_prefetch_edge();
                            }
                        }
                        MergeOutcome::Reconcile => {
                            engine.refetch_around_current();
                        }
                        MergeOutcome::Dropped => {
                            if !engine.retry_pending_advance() {
                                engine.maybe_refetch_after_ops();
                            }
                        }
                    }
                    engine.maybe_refetch_after_ops();
                }
                Err(err) => {
                    warn!("music queue page load failed: {err}");
                    let mut state = engine.state.borrow_mut();
                    state.window_fetch_in_flight = false;
                    state.pending_advance = settle_pending_advance(state.pending_advance, false);
                    drop(state);
                    engine.kick_ops();
                    engine.maybe_refetch_after_ops();
                }
            }
        });
    }

    /// Starts fetching around the current entry when a move ran
    /// past the loaded window. Manual moves count as a play
    /// intent; a natural track end does not.
    fn begin_pending_advance(&self, direction: PendingAdvance, manual: bool) {
        {
            let mut state = self.state.borrow_mut();
            if state.pending_advance.is_some() {
                return;
            }
            let stuck = match direction {
                PendingAdvance::Next => state.queue.can_advance_past_window(),
                PendingAdvance::Previous => state.queue.can_retreat_past_window(),
            };
            if !stuck {
                return;
            }
            if manual {
                state.play_intents.begin();
            }
            state.pending_advance = Some((direction, 0));
        }
        self.refetch_around_current();
    }

    /// Completes a move that ran past the loaded window once a
    /// fetch merged its page. Returns true when the pending move
    /// advanced, or when a bounded follow-up fetch is running.
    fn retry_pending_advance(&self) -> bool {
        let Some((direction, attempt)) = self.state.borrow().pending_advance else { return false };
        let moved = {
            let mut state = self.state.borrow_mut();
            match direction {
                PendingAdvance::Next => state.queue.advance_next().is_some(),
                PendingAdvance::Previous => state.queue.retreat_previous().is_some(),
            }
        };
        if moved {
            {
                let mut state = self.state.borrow_mut();
                state.pending_advance = None;
                Self::touch_queue_locked(&mut state);
                Self::reset_track_flags_locked(&mut state);
            }
            self.notify(PlayerEvent::Track);
            self.load_current_track(true, None);
            self.schedule_position_save();
            self.maybe_prefetch_edge();
            return true;
        }
        let offset = {
            let state = self.state.borrow();
            let stuck = match direction {
                PendingAdvance::Next => state.queue.can_advance_past_window(),
                PendingAdvance::Previous => state.queue.can_retreat_past_window(),
            };
            if !stuck || attempt >= 2 {
                None
            } else {
                Some(match direction {
                    PendingAdvance::Next => state.queue.window_end(),
                    PendingAdvance::Previous => state.queue.window_offset().saturating_sub(QUEUE_WINDOW_PAGE),
                })
            }
        };
        if let Some(offset) = offset {
            self.state.borrow_mut().pending_advance = Some((direction, attempt + 1));
            self.load_queue_page_at(offset, QueueBrowse::Plain);
            true
        } else {
            self.state.borrow_mut().pending_advance = None;
            false
        }
    }

    /// Prefetches the next window page when the current entry
    /// runs close to a loaded edge. The decision borrow ends
    /// before the fetch starts its own borrow.
    fn maybe_prefetch_edge(&self) {
        let fetch = { self.state.borrow().queue.edge_prefetch() };
        if let Some(offset) = window_fetch_offset(fetch) {
            self.load_queue_page_at(offset, QueueBrowse::Plain);
        }
    }

    fn current_track_locked(state: &EngineState) -> Option<MusicTrackDto> { state.queue.current_track().cloned() }

    /// The current track id read out of a borrowed queue, for
    /// callers that report it after the borrow must end.
    fn current_track_id_of(queue: &MusicQueue) -> Option<String> { queue.current_track().map(|track| track.id.clone()) }

    /// Clears the per-track playback flags after a track change.
    fn reset_track_flags_locked(state: &mut EngineState) {
        state.position_secs = 0.0;
        state.duration_secs =
            state.queue.current_track().and_then(|track| track.duration_secs).map_or(0.0, |secs| secs as f64);
        state.current_stream_url = None;
        state.current_is_transcode = false;
        state.remint_used = false;
        state.pending_seek = None;
        state.pending_play = false;
        state.preload = None;
        // Scrobble attempts outlive the track change on purpose:
        // a kept retry of the previous playback still drives
        // from its own timer after this reset mints a new id.
        state.playback_confirmed_id = None;
        state.playback_confirmed_at_ms = None;
        state.playback_seq = state.playback_seq.wrapping_add(1);
        state.playback_id = Some(mint_playback_id(state.playback_seq));
        state.evidence_stale = false;
        state.seek_coalescer.cancel();
        state.seek_base = None;
        state.seek_timeout = None;
        state.position_preview = false;
        state.position_preview_before = None;
        state.position_emit_second = None;
        state.last_position_save_secs = 0.0;
        state.heard.reset();
        state.transcode_offset_secs = 0.0;
    }

    /// Whether the browser cannot play the track format itself, so
    /// playback has to transcode through ffmpeg.
    fn needs_transcode(track: &MusicTrackDto, audio: Option<&HtmlAudioElement>) -> bool {
        let Some(audio) = audio else { return false };
        track.content_type.as_deref().is_some_and(|content_type| audio.can_play_type(content_type).is_empty())
    }

    /// Mints the stream URL of the current track and loads it into
    /// the current audio element. A pending seek survives the load:
    /// transcoded playback carries it as `time_offset`, regular
    /// playback applies it to `currentTime` once metadata arrives.
    fn load_current_track(&self, autoplay: bool, seek_to: Option<f64>) {
        if self.state.borrow().live.is_live() {
            return;
        }
        let (track, generation) = {
            let mut state = self.state.borrow_mut();
            if state.disposed {
                return;
            }
            // A first track loaded paused into an empty queue gets
            // its playback id here, so qualification and every
            // submission retry name the same attempt.
            state.ensure_playback_id();
            state.generation += 1;
            state.pending_seek = seek_to;
            state.pending_play = autoplay;
            state.playing = autoplay;
            Self::stop_current_audio_locked(&mut state);
            let track = Self::current_track_locked(&state);
            (track, state.generation)
        };
        if autoplay {
            self.start_tick_interval();
        } else {
            self.stop_tick_interval();
        }
        let Some(track) = track else { return };
        self.update_media_session();
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let transcode = {
                let state = engine.state.borrow();
                Self::needs_transcode(&track, state.current_audio.as_ref())
            };
            let format = transcode.then_some(TRANSCODE_FORMAT);
            let minted = service.get_stream_url(&track.id, format, None).await;
            let stream = match minted {
                Ok(Some(stream)) => stream,
                Ok(None) => {
                    engine.on_stream_mint_failed(&track.id, generation);
                    return;
                }
                Err(err) => {
                    warn!("music stream url failed: {err}");
                    engine.on_stream_mint_failed(&track.id, generation);
                    return;
                }
            };
            let should_report = {
                let mut state = engine.state.borrow_mut();
                if state.generation != generation
                    || Self::current_track_locked(&state).is_none_or(|now| now.id != track.id)
                {
                    return;
                }
                state.current_stream_url = Some(stream.url.clone());
                state.current_is_transcode = transcode;
                state.transcode_offset_secs = if transcode { state.pending_seek.unwrap_or(0.0) } else { 0.0 };
                state.source_generation = generation;
                let src = match (transcode, state.pending_seek) {
                    (true, Some(seek)) => media_url_with_param(&stream.url, "time_offset", &time_offset_param(seek)),
                    _ => stream.url.clone(),
                };
                if let Some(audio) = state.current_audio.clone() {
                    audio.set_src(&src);
                    audio.load();
                }
                if state.pending_play {
                    state.evidence_stale = false;
                }
                state.pending_play
            };
            if should_report {
                engine.report_now_playing(&track.id);
            }
            engine.notify(PlayerEvent::Track);
        });
    }

    /// A stream request that produced no URL for the current
    /// generation: drop the failed source and the pending playback
    /// intent, so the next Play press mints a fresh URL instead of
    /// pausing nothing. A superseded request changes nothing.
    fn on_stream_mint_failed(&self, track_id: &str, generation: u64) {
        let applies = {
            let mut state = self.state.borrow_mut();
            if state.generation != generation || Self::current_track_locked(&state).is_none_or(|now| now.id != track_id)
            {
                false
            } else {
                state.playing = false;
                state.pending_play = false;
                state.current_stream_url = None;
                state.current_is_transcode = false;
                state.remint_used = false;
                state.transcode_offset_secs = 0.0;
                Self::stop_current_audio_locked(&mut state);
                true
            }
        };
        if applies {
            self.stop_tick_interval();
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
            self.notify(PlayerEvent::Track);
        }
    }

    fn current_playback_id(&self) -> Option<String> {
        let mut state = self.state.borrow_mut();
        state.ensure_playback_id();
        state.playback_id.clone()
    }

    fn report_now_playing(&self, track_id: &str) {
        if self.read_only() || !self.state.borrow().live.allows_now_playing_report() {
            return;
        }
        let service = self.service.clone();
        let state_handle = self.state.clone();
        let track_id = track_id.to_string();
        let playback_id = self.current_playback_id();
        spawn_local(async move {
            let sent_id = playback_id.clone();
            let body = MusicScrobbleRequestDto { time_ms: Some(now_ms()), playback_id };
            let dispatched_at_ms = elapsed_ms();
            if let Ok(answer) = scrobble_call(service.post_now_playing(&track_id, &body)).await {
                if playback_registration_confirmed(answer.as_ref(), sent_id.as_deref())
                    && !state_handle.borrow().disposed
                {
                    let mut state = state_handle.borrow_mut();
                    if state.playback_id == sent_id {
                        state.evidence_stale = false;
                        state.playback_confirmed_id = sent_id;
                        state.playback_confirmed_at_ms = Some(playback_evidence_stamp(dispatched_at_ms, elapsed_ms()));
                    }
                }
            }
        });
    }

    /// Drives the oldest due scrobble attempt while no drive is
    /// already running. Ticks and track ends only mark attempts
    /// qualifying; this one driver (plus its retry timer) sends.
    fn drive_scrobble_attempts(&self) {
        if self.is_disposed() {
            return;
        }
        if self.read_only() || !self.state.borrow().live.allows_scrobble() {
            return;
        }
        let due = {
            let mut state = self.state.borrow_mut();
            if state.scrobble_in_flight {
                None
            } else {
                match state.scrobble_attempts.take_due(elapsed_ms()) {
                    Some(due) => {
                        state.scrobble_in_flight = true;
                        Some(due)
                    }
                    None => None,
                }
            }
        };
        if let Some(due) = due {
            self.drive_scrobble_attempt(due);
        } else {
            self.arm_scrobble_timer();
        }
    }

    /// Arms the retry timer for the earliest kept retry, so
    /// retained attempts drive after playback stops as well.
    /// Dropping the engine state drops the timer, which cancels
    /// the retry drive on dispose.
    fn arm_scrobble_timer(&self) {
        let delay_ms = {
            let state = self.state.borrow();
            if state.scrobble_timer.is_some() || state.scrobble_in_flight {
                return;
            }
            let Some(retry_at) = state.scrobble_attempts.earliest_retry_at() else {
                return;
            };
            retry_at.saturating_sub(elapsed_ms()).max(0)
        };
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(u32::try_from(delay_ms).unwrap_or(0), move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.state.borrow_mut().scrobble_timer = None;
                engine.drive_scrobble_attempts();
            }
        });
        self.state.borrow_mut().scrobble_timer = Some(timeout);
    }

    /// Submits one qualifying play under its own playback
    /// attempt. The submission counts only with a confirmed
    /// registration, and only a recorded answer marks the play:
    /// an unrecorded answer refreshes the evidence and retries
    /// within the same bounded budget, and any attempt that
    /// still has budget keeps its place in the attempt map, so
    /// a track that ended meanwhile keeps its retry without a
    /// delayed failure of another playback replacing it. The
    /// drive rechecks disposal after every wait and before
    /// every next request, so a disposed engine starts no new
    /// refresh or submission.
    fn drive_scrobble_attempt(&self, due: DueScrobble) {
        let service = self.service.clone();
        let state_handle = self.state.clone();
        let engine = self.clone();
        let track_id = due.track_id;
        let mut playback_id = due.playback_id;
        let attempt_key = due.key;
        let prior_submissions = due.submissions_made;
        spawn_local(async move {
            let work_handle = state_handle.clone();
            async move {
                if !scrobble_may_continue(work_handle.borrow().disposed) {
                    return;
                }
                let mut submissions_made = prior_submissions;
                // An unnamed attempt mints its id here, before any
                // registration or submission, so every retry names
                // the same attempt and the server can deduplicate
                // it. The mint only fills the shared slot while it
                // is empty: a retained retry of an older track
                // must never take the current track's id.
                if playback_id.as_deref().is_none_or(str::is_empty) {
                    let mut state = work_handle.borrow_mut();
                    state.playback_seq = state.playback_seq.wrapping_add(1);
                    let minted = mint_playback_id(state.playback_seq);
                    state.scrobble_attempts.set_playback_id(&attempt_key, &minted);
                    if state.playback_id.is_none() {
                        state.playback_id = Some(minted.clone());
                    }
                    drop(state);
                    playback_id = Some(minted);
                }
                let needs_registration = {
                    let state = work_handle.borrow();
                    scrobble_needs_registration(
                        state.playback_confirmed_id.as_deref(),
                        state.playback_confirmed_at_ms,
                        state.evidence_stale,
                        elapsed_ms(),
                        playback_id.as_deref(),
                    )
                };
                // Settles this drive into the attempt's own map
                // entry: recorded or spent turns it terminal,
                // a kept retry stays qualifying with its budget.
                let settle =
                    |state: &mut EngineState, submissions_made: u8, recorded: bool, playback_id: &Option<String>| {
                        state.scrobble_attempts.settle(&attempt_key, submissions_made, recorded, elapsed_ms());
                        if recorded && state.playback_id == *playback_id {
                            state.evidence_stale = false;
                        }
                    };
                let named_id = playback_id.clone().unwrap_or_default();
                if named_id.is_empty() {
                    // Unreachable after the mint above; spend the
                    // attempt instead of submitting unnamed.
                    submissions_made = submissions_made.saturating_add(1);
                    settle(&mut work_handle.borrow_mut(), submissions_made, false, &playback_id);
                    return;
                }
                if needs_registration {
                    let dispatched_at_ms = elapsed_ms();
                    let answer = scrobble_call(refresh_playback_evidence(&service, &track_id, &named_id)).await;
                    if !scrobble_may_continue(work_handle.borrow().disposed) {
                        return;
                    }
                    let adopted = match &answer {
                        Ok(answer) => adopted_playback_id(answer.as_ref(), Some(&named_id)),
                        Err(_) => None,
                    };
                    let Some(adopted_id) = adopted else {
                        submissions_made = submissions_made.saturating_add(1);
                        settle(&mut work_handle.borrow_mut(), submissions_made, false, &playback_id);
                        return;
                    };
                    {
                        let mut state = work_handle.borrow_mut();
                        if adopted_id != named_id {
                            state.scrobble_attempts.replace_playback_id(&attempt_key, &adopted_id);
                            if state.playback_id.as_deref() == Some(named_id.as_str()) {
                                state.playback_id = Some(adopted_id.clone());
                            }
                        }
                        if state.playback_id.as_deref() == Some(adopted_id.as_str()) {
                            state.playback_confirmed_id = Some(adopted_id.clone());
                            state.playback_confirmed_at_ms =
                                Some(playback_evidence_stamp(dispatched_at_ms, elapsed_ms()));
                            state.evidence_stale = false;
                        }
                    }
                    playback_id = Some(adopted_id);
                }
                loop {
                    let body = MusicScrobbleRequestDto { time_ms: Some(now_ms()), playback_id: playback_id.clone() };
                    let answer = scrobble_call(service.post_scrobble(&track_id, &body)).await;
                    if !scrobble_may_continue(work_handle.borrow().disposed) {
                        return;
                    }
                    let recorded = matches!(&answer, Ok(answer) if scrobble_was_recorded(answer.as_ref()));
                    submissions_made = submissions_made.saturating_add(1);
                    if recorded {
                        settle(&mut work_handle.borrow_mut(), submissions_made, true, &playback_id);
                        return;
                    }
                    if !scrobble_keeps_retry(submissions_made) {
                        settle(&mut work_handle.borrow_mut(), submissions_made, false, &playback_id);
                        return;
                    }
                    if answer.is_err() {
                        settle(&mut work_handle.borrow_mut(), submissions_made, false, &playback_id);
                        return;
                    }
                    // An unrecorded submission stores nothing here;
                    // a concurrent duplicate may still record the
                    // play. Refresh the evidence, then submit
                    // again within the same budget.
                    let sent_id = playback_id.clone().unwrap_or_default();
                    let dispatched_at_ms = elapsed_ms();
                    let refresh_answer = scrobble_call(refresh_playback_evidence(&service, &track_id, &sent_id)).await;
                    if !scrobble_may_continue(work_handle.borrow().disposed) {
                        return;
                    }
                    let adopted = match &refresh_answer {
                        Ok(answer) => adopted_playback_id(answer.as_ref(), Some(&sent_id)),
                        Err(_) => None,
                    };
                    let Some(adopted_id) = adopted else {
                        settle(&mut work_handle.borrow_mut(), submissions_made, false, &playback_id);
                        return;
                    };
                    {
                        let mut state = work_handle.borrow_mut();
                        if adopted_id != sent_id {
                            state.scrobble_attempts.replace_playback_id(&attempt_key, &adopted_id);
                            if state.playback_id.as_deref() == Some(sent_id.as_str()) {
                                state.playback_id = Some(adopted_id.clone());
                            }
                        }
                        if state.playback_id.as_deref() == Some(adopted_id.as_str()) {
                            state.playback_confirmed_id = Some(adopted_id.clone());
                            state.playback_confirmed_at_ms =
                                Some(playback_evidence_stamp(dispatched_at_ms, elapsed_ms()));
                            state.evidence_stale = false;
                        }
                    }
                    playback_id = Some(adopted_id);
                }
            }
            .await;
            // Every exit path lands here, deadline timeouts
            // included: release the one driver and continue with
            // the next due attempt or the retry timer.
            engine.state.borrow_mut().scrobble_in_flight = false;
            engine.drive_scrobble_attempts();
        });
    }

    fn enter_live_station_locked(state: &mut EngineState, station: &MusicRadioStationDto) {
        state.generation += 1;
        state.source_generation = state.generation;
        // Starting a station is a fresh selection: retire queued
        // source edits and older play intents so a source play
        // queued before the station cannot autoplay over it.
        state.play_intents.begin();
        state.queue.retire_source_edits();
        state
            .ops_pending
            .retain(|edit| !matches!(edit, PendingEdit::PlaySource { .. } | PendingEdit::AppendSource { .. }));
        state.live.enter(LiveStation::from(station));
        state.remint_used = false;
        state.position_secs = 0.0;
        state.duration_secs = 0.0;
        state.position_preview = false;
        state.pending_seek = None;
        state.pending_play = true;
        state.playing = true;
        state.preload = None;
        state.loading_next = false;
        state.scrobble_attempts = ScrobbleAttempts::new();
        state.current_stream_url = Some(station.stream_url.clone());
        state.current_is_transcode = false;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn stop_live_locked(state: &mut EngineState) {
        state.live.leave();
        state.playing = false;
        state.pending_play = false;
        state.current_stream_url = None;
        state.generation += 1;
        Self::stop_current_audio_locked(state);
    }

    fn pause_live_locked(state: &mut EngineState) -> bool {
        if !state.live.is_live() {
            return false;
        }
        state.playing = false;
        state.pending_play = false;
        state.stop_generation = state.stop_generation.wrapping_add(1);
        true
    }

    fn resume_live_locked(state: &mut EngineState) -> Option<u64> {
        if !state.live.is_live() || state.current_stream_url.is_none() {
            return None;
        }
        state.playing = true;
        state.pending_play = true;
        Some(state.generation)
    }

    /// Plays one radio station in live mode: the bound stream URL
    /// loads directly, with no mint, report or queue write. The
    /// queue stays untouched until a track plays again.
    pub fn play_station(&self, station: MusicRadioStationDto) {
        let stream_url = station.stream_url.clone();
        {
            let mut state = self.state.borrow_mut();
            Self::enter_live_station_locked(&mut state, &station);
            if let Some(audio) = state.current_audio.clone() {
                audio.set_src(&stream_url);
                audio.load();
            }
        }
        self.start_tick_interval();
        self.update_media_session();
        self.notify(PlayerEvent::Track);
        self.notify(PlayerEvent::Playback);
    }

    /// Stops playback and leaves live mode, so the next track play
    /// behaves normally again.
    #[allow(dead_code)]
    pub fn stop(&self) {
        {
            let mut state = self.state.borrow_mut();
            Self::stop_live_locked(&mut state);
        }
        self.stop_tick_interval();
        self.update_media_session();
        self.notify(PlayerEvent::Track);
        self.notify(PlayerEvent::Playback);
    }

    /// Replaces the queue with a list and plays the chosen track.
    /// Returns false when the list is empty or exceeds the server
    /// queue limit; the current queue then stays untouched. An
    /// accepted play takes a new play intent, retiring every older
    /// async play request.
    pub fn play_now(&self, tracks: Vec<MusicTrackDto>, start_index: usize) -> bool {
        if tracks.is_empty() {
            return false;
        }
        let accepted = {
            let mut state = self.state.borrow_mut();
            if state.queue.play_now(tracks, start_index).is_some() {
                state.live.leave();
                state.play_intents.begin();
                Self::touch_queue_locked(&mut state);
                Self::reset_track_flags_locked(&mut state);
                true
            } else {
                false
            }
        };
        if !accepted {
            self.flag_queue_limit();
            return false;
        }
        self.notify(PlayerEvent::Queue);
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.kick_ops();
        true
    }

    /// Plays the track at a queue position.
    pub fn play_at(&self, index: usize) {
        {
            let mut state = self.state.borrow_mut();
            if state.queue.jump_to(index).is_none() {
                return;
            }
            state.live.leave();
            state.play_intents.begin();
            Self::touch_queue_locked(&mut state);
            Self::reset_track_flags_locked(&mut state);
        }
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_position_save();
    }

    /// Inserts a track after the current one. On an empty queue the
    /// track becomes current and starts playing. Returns false at
    /// the server queue limit, leaving the queue unchanged.
    pub fn play_next(&self, track: MusicTrackDto) -> bool {
        let (was_empty, accepted) = {
            let mut state = self.state.borrow_mut();
            let was_empty = state.queue.is_empty();
            let accepted = state.queue.play_next(track).is_some();
            if accepted {
                Self::touch_queue_locked(&mut state);
                if play_next_begins_intent(was_empty, true) {
                    // Starting playback on the empty queue is a
                    // fresh selection: older async plays retire.
                    state.play_intents.begin();
                }
            }
            (was_empty, accepted)
        };
        if !accepted {
            self.flag_queue_limit();
            return false;
        }
        self.notify(PlayerEvent::Queue);
        if was_empty {
            self.load_current_track(true, None);
        }
        self.kick_ops();
        true
    }

    /// Appends a track to the queue. On an empty queue the track
    /// becomes current and loads paused. Returns false at the
    /// server queue limit, leaving the queue unchanged.
    pub fn add_to_queue(&self, track: MusicTrackDto) -> bool {
        let was_empty = self.state.borrow().queue.is_empty();
        let accepted = {
            let mut state = self.state.borrow_mut();
            let before_total = state.queue.total();
            let inserted = state.queue.add_to_queue(track).is_some();
            // Past the loaded tail the append queues without a
            // local row; the total still moves, unlike a cap
            // rejection that leaves everything unchanged.
            let accepted = inserted || state.queue.total() > before_total;
            if accepted {
                Self::touch_queue_locked(&mut state);
            }
            accepted
        };
        if !accepted {
            self.flag_queue_limit();
            return false;
        }
        self.notify(PlayerEvent::Queue);
        if was_empty {
            self.load_current_track(false, None);
        }
        self.kick_ops();
        true
    }

    /// Moves a queue entry and persists the new order.
    pub fn move_in_queue(&self, from: usize, to: usize) {
        let moved = {
            let mut state = self.state.borrow_mut();
            if state.queue.move_track(from, to) {
                state.loading_next = false;
                state.preload = None;
                Self::touch_queue_locked(&mut state);
                true
            } else {
                false
            }
        };
        if moved {
            self.notify(PlayerEvent::Queue);
            self.kick_ops();
        }
    }

    /// Removes one queue entry. Removing the current track loads
    /// the track that slid into its place with the playing state
    /// kept; removing the only track stops playback.
    pub fn remove_from_queue(&self, index: usize) {
        let (removed, was_current, was_playing, now_empty) = {
            let mut state = self.state.borrow_mut();
            let was_current = state.queue.current_index() == Some(index);
            let was_playing = state.playing;
            let removed = state.queue.remove_at(index).is_some();
            if removed {
                Self::touch_queue_locked(&mut state);
            }
            (removed, was_current, was_playing, state.queue.is_empty())
        };
        if !removed {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.loading_next = false;
            state.preload = None;
            if was_current {
                // The removed track owned the position, the remint
                // budget, and the heard time. Reset them before any
                // notify or save captures the new current track with
                // the old track's state. Removing an upcoming entry
                // keeps the current track state untouched.
                Self::reset_track_flags_locked(&mut state);
                state.play_intents.begin();
            }
            if was_current && now_empty {
                state.playing = false;
                state.pending_play = false;
                Self::stop_current_audio_locked(&mut state);
            }
        }
        if was_current && now_empty {
            // No track remains to tick or show: stop the backup
            // tick and clear the media session with the audio.
            self.stop_tick_interval();
            self.update_media_session();
        }
        self.notify(PlayerEvent::Queue);
        if was_current {
            self.notify(PlayerEvent::Track);
            if !now_empty {
                self.load_current_track(was_playing, None);
            }
        }
        self.kick_ops();
        if was_current && !now_empty {
            self.schedule_position_save();
        }
    }

    /// Drops every track after the current one, on the server
    /// included when the tail runs past the loaded window.
    pub fn clear_upcoming(&self) {
        let cleared = {
            let mut state = self.state.borrow_mut();
            let beyond = state.queue.upcoming_beyond_window();
            if state.queue.clear_upcoming() > 0 || beyond {
                state.loading_next = false;
                state.preload = None;
                Self::touch_queue_locked(&mut state);
                true
            } else {
                false
            }
        };
        if cleared {
            self.notify(PlayerEvent::Queue);
            self.kick_ops();
        }
    }

    pub fn toggle_play_pause(&self) {
        if self.snapshot().playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn play(&self) {
        // An exhausted live station has no stream URL and no
        // queue track to load, so the track path below would
        // no-op forever. Replay it by minting a fresh URL for
        // the loaded station instead.
        let replay = {
            let mut state = self.state.borrow_mut();
            let _ = Self::clear_position_preview_locked(&mut state);
            Self::begin_live_replay_locked(&mut state)
        };
        if let Some((station_id, generation, stop_generation)) = replay {
            let service = self.service.clone();
            let engine = self.clone();
            spawn_local(async move {
                let stations = if let Ok(Some(stations)) = service.get_radio().await {
                    stations
                } else {
                    engine.stop_live_after_failed_remint(&station_id, generation, stop_generation);
                    return;
                };
                let Some(station) = stations.into_iter().find(|station| station.id == station_id) else {
                    engine.stop_live_after_failed_remint(&station_id, generation, stop_generation);
                    return;
                };
                {
                    let mut state = engine.state.borrow_mut();
                    if !Self::apply_live_replay_locked(
                        &mut state,
                        &station_id,
                        generation,
                        &station.stream_url,
                        stop_generation,
                    ) {
                        return;
                    }
                    if let Some(audio) = state.current_audio.clone() {
                        audio.set_src(&station.stream_url);
                        audio.load();
                    }
                }
                engine.start_tick_interval();
                engine.update_media_session();
                engine.notify(PlayerEvent::Track);
                engine.notify(PlayerEvent::Playback);
            });
            return;
        }
        let resume_live = {
            let mut state = self.state.borrow_mut();
            Self::resume_live_locked(&mut state).map(|generation| (generation, state.current_audio.clone()))
        };
        if let Some((generation, audio)) = resume_live {
            if let Some(audio) = audio {
                self.play_audio_element(audio, generation);
            }
            self.start_tick_interval();
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
            return;
        }
        if self.state.borrow().live.is_live() {
            return;
        }
        let (track, needs_load, position) = {
            let mut state = self.state.borrow_mut();
            // Play ends any seek drag preview with it: the
            // committed position, not the previewed one, loads
            // or resumes.
            let _ = Self::clear_position_preview_locked(&mut state);
            (Self::current_track_locked(&state), state.current_stream_url.is_none(), state.position_secs)
        };
        let Some(track) = track else { return };
        match explicit_play_now_playing_action(needs_load) {
            ExplicitPlayNowPlaying::ViaLoad => {
                let seek = (position > 0.0).then_some(position);
                self.load_current_track(true, seek);
            }
            ExplicitPlayNowPlaying::Direct => {
                let generation = {
                    let mut state = self.state.borrow_mut();
                    state.playing = true;
                    state.pending_play = true;
                    // Play ends any seek drag preview with it.
                    Self::clear_position_preview_locked(&mut state);
                    // Resuming publishes now playing for the
                    // current playback id: the loaded row may
                    // have expired while paused. Until that
                    // report confirms, the evidence stays stale,
                    // so a qualifying submission refreshes it
                    // silently before sending.
                    state.evidence_stale = true;
                    state.generation
                };
                // Bind before the call: play_audio_element can
                // bounce a rejection straight back into the state.
                let audio = self.state.borrow().current_audio.clone();
                if let Some(audio) = audio {
                    self.play_audio_element(audio, generation);
                }
                self.start_tick_interval();
                self.update_media_session();
                self.notify(PlayerEvent::Playback);
                self.report_now_playing(&track.id);
            }
        }
        self.schedule_position_save();
    }

    pub fn pause(&self) {
        if self.state.borrow().live.is_live() {
            let audio = {
                let mut state = self.state.borrow_mut();
                Self::pause_live_locked(&mut state);
                state.current_audio.clone()
            };
            if let Some(audio) = audio {
                let _ = audio.pause();
            }
            self.stop_tick_interval();
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            state.playing = false;
            state.pending_play = false;
            // A pause ends any seek drag preview with it. The
            // save below must carry the real playhead, so the
            // cancelled preview restores the source position
            // (or the pending committed seek) before the save
            // reads the position.
            let source_secs = Self::current_source_secs_locked(&state);
            Self::cancel_preview_at_real_position_locked(&mut state, source_secs);
            state.stop_generation = state.stop_generation.wrapping_add(1);
            if let Some(audio) = state.current_audio.clone() {
                let _ = audio.pause();
            }
        }
        self.stop_tick_interval();
        self.update_media_session();
        self.notify(PlayerEvent::Playback);
        self.schedule_position_save();
    }

    pub fn next(&self) {
        if !self.state.borrow().live.allows_skip() {
            return;
        }
        let moved = {
            let mut state = self.state.borrow_mut();
            let moved = state.queue.advance_next().is_some();
            if moved {
                state.play_intents.begin();
                Self::touch_queue_locked(&mut state);
                Self::reset_track_flags_locked(&mut state);
            }
            moved
        };
        if !moved {
            self.begin_pending_advance(PendingAdvance::Next, true);
            return;
        }
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_position_save();
        self.maybe_prefetch_edge();
    }

    pub fn previous(&self) {
        if !self.state.borrow().live.allows_skip() {
            return;
        }
        // A showing seek preview resolves to the real playhead (or
        // the pending committed seek) before the restart check, so
        // the threshold and the published position follow the audio.
        let was_showing = {
            let mut state = self.state.borrow_mut();
            let source_secs = Self::current_source_secs_locked(&state);
            Self::cancel_preview_at_real_position_locked(&mut state, source_secs)
        };
        if self.state.borrow().position_secs > RESTART_THRESHOLD_SECS {
            self.seek_to(0.0);
            return;
        }
        let moved = {
            let mut state = self.state.borrow_mut();
            let moved = state.queue.retreat_previous().is_some();
            if moved {
                state.play_intents.begin();
                Self::touch_queue_locked(&mut state);
                Self::reset_track_flags_locked(&mut state);
            }
            moved
        };
        if !moved {
            self.begin_pending_advance(PendingAdvance::Previous, true);
            // No seek and no track change publishes the restored
            // position here, so the seek controls must hear it
            // now or they keep showing the cancelled preview.
            if previous_must_publish_restored(was_showing, moved, false) {
                self.notify(PlayerEvent::Position);
            }
            return;
        }
        self.notify(PlayerEvent::Track);
        self.load_current_track(true, None);
        self.schedule_position_save();
        self.maybe_prefetch_edge();
    }

    /// Shows a seek position without seeking: slider drags move
    /// only the displayed position until the release seeks. The
    /// position tick leaves a previewed position untouched.
    /// Drops a showing seek preview without seeking, for a drag
    /// that ended on its start value (no change event follows)
    /// or lost focus mid-drag. Publishes once when one showed.
    pub fn clear_position_preview(&self) {
        let was_showing = {
            let mut state = self.state.borrow_mut();
            Self::clear_position_preview_locked(&mut state)
        };
        if was_showing {
            self.notify(PlayerEvent::Position);
        }
    }

    pub fn preview_position(&self, secs: f64) {
        if !secs.is_finite() || !self.state.borrow().live.allows_seek() {
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            if !state.position_preview {
                state.position_preview_before = Some(state.position_secs);
            }
            let duration = seek_duration_locked(&state);
            state.position_secs = clamp_seek_target(secs, duration);
            state.position_preview = true;
        }
        self.notify(PlayerEvent::Position);
    }

    /// Seeks to a position in seconds. Transcoded playback reloads
    /// the stream with `time_offset`; regular playback moves the
    /// audio position directly. While the source generation is
    /// still pending, or while the metadata has not arrived yet,
    /// the seek stores its target for that generation instead of
    /// moving a stale or unready element; the newest stored target
    /// wins when the metadata handler consumes it. Once ready, a
    /// direct seek leaves no pending target behind. A direct seek
    /// drops any coalescing keyboard burst still waiting.
    pub fn seek_to(&self, secs: f64) {
        if !secs.is_finite() || !self.state.borrow().live.allows_seek() {
            return;
        }
        let (target, dest, was_playing) = {
            let mut state = self.state.borrow_mut();
            state.seek_coalescer.cancel();
            state.seek_base = None;
            state.seek_timeout = None;
            state.position_preview = false;
            state.position_preview_before = None;
            let target = clamp_seek_target(secs, seek_duration_locked(&state));
            state.heard.sync(target);
            // Ready state 1 (HAVE_METADATA) or more means the
            // element knows its timeline and a direct seek lands.
            let metadata_ready = state.current_audio.as_ref().is_some_and(|audio| audio.ready_state() >= 1);
            let dest = seek_destination(
                state.current_is_transcode,
                state.current_stream_url.is_some(),
                Self::source_is_current(&state),
                metadata_ready,
            );
            match dest {
                SeekDest::PendingStore => state.pending_seek = Some(target),
                SeekDest::Direct => state.pending_seek = None,
                SeekDest::TranscodeReload => {}
            }
            state.position_secs = target;
            state.last_position_save_secs = target;
            (target, dest, state.playing)
        };
        match dest {
            SeekDest::TranscodeReload => self.load_current_track(was_playing, Some(target)),
            SeekDest::Direct => {
                let audio = self.state.borrow().current_audio.clone();
                if let Some(audio) = audio {
                    audio.set_current_time(target);
                }
            }
            SeekDest::PendingStore => {}
        }
        self.notify(PlayerEvent::Position);
        self.schedule_position_save();
    }

    /// Seeks by a delta from the keyboard. The displayed position
    /// moves right away, but repeated keys inside one coalesce
    /// window add up and seek once when the window passes.
    pub fn seek_by(&self, delta_secs: f64) {
        if !delta_secs.is_finite() || delta_secs == 0.0 || !self.state.borrow().live.allows_seek() {
            return;
        }
        let burst_opened = {
            let mut state = self.state.borrow_mut();
            let opening = !state.seek_coalescer.is_active();
            if opening {
                state.seek_base = Some(state.position_secs);
            }
            if !state.position_preview {
                state.position_preview_before = Some(state.position_secs);
            }
            state.seek_coalescer.push(delta_secs, elapsed_ms());
            let base = state.seek_base.unwrap_or(state.position_secs);
            let pending = state.seek_coalescer.pending_delta();
            let duration = seek_duration_locked(&state);
            state.position_secs = clamp_seek_target(base + pending, duration);
            state.position_preview = true;
            opening
        };
        self.notify(PlayerEvent::Position);
        if burst_opened {
            self.schedule_seek_flush();
        }
    }

    fn schedule_seek_flush(&self) { self.arm_seek_flush_timer(SEEK_COALESCE_MS.max(0)); }

    /// Arms the seek-flush timer for one delay.
    fn arm_seek_flush_timer(&self, delay_ms: i64) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(u32::try_from(delay_ms).unwrap_or(400), move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.flush_coalesced_seek();
            }
        });
        self.state.borrow_mut().seek_timeout = Some(timeout);
    }

    /// Seeks once to the end of a coalesced keyboard burst. A
    /// burst that cancels out needs no seek: playback never moved.
    /// A burst that is not due yet rearms for its remaining time.
    fn flush_coalesced_seek(&self) {
        let (base, delta) = {
            let mut state = self.state.borrow_mut();
            let Some(delta) = state.seek_coalescer.take_due(elapsed_ms()) else {
                if state.seek_coalescer.is_active() {
                    let remaining = state.seek_coalescer.due_at_ms().saturating_sub(elapsed_ms()).max(0);
                    drop(state);
                    self.arm_seek_flush_timer(remaining);
                }
                return;
            };
            (state.seek_base.take(), delta)
        };
        if delta == 0.0 {
            let _ = Self::clear_position_preview_locked(&mut self.state.borrow_mut());
            return;
        }
        let Some(base) = base else { return };
        self.seek_to(base + delta);
    }

    pub fn set_volume(&self, volume: f64) {
        let volume = clamp_volume(volume);
        {
            let mut state = self.state.borrow_mut();
            state.volume = volume;
            if volume > 0.0 {
                state.muted = false;
            }
            apply_volume(state.current_audio.as_ref(), state.volume, state.muted);
            apply_volume(state.next_audio.as_ref(), state.volume, state.muted);
        }
        if let Err(err) = LocalStorage::set(VOLUME_STORAGE_KEY, volume) {
            warn!("music volume persist failed: {err:?}");
        }
        self.notify(PlayerEvent::Volume);
    }

    pub fn toggle_mute(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.muted = !state.muted;
            apply_volume(state.current_audio.as_ref(), state.volume, state.muted);
            apply_volume(state.next_audio.as_ref(), state.volume, state.muted);
        }
        self.notify(PlayerEvent::Volume);
    }

    /// Turns shuffle on or off. Turning it on shuffles the queue
    /// with the current track first.
    pub fn set_shuffle(&self, enabled: bool) {
        if self.state.borrow().live.is_live() {
            return;
        }
        if enabled {
            let seed = now_ms() as u64;
            let mut state = self.state.borrow_mut();
            state.queue.shuffle_upcoming(seed);
            state.preload = None;
            state.loading_next = false;
            Self::touch_queue_locked(&mut state);
            drop(state);
            self.notify(PlayerEvent::Queue);
            self.kick_ops();
        } else {
            self.state.borrow_mut().queue.set_shuffle(false);
            self.notify(PlayerEvent::Queue);
        }
    }

    /// Stars or unstars the current track on the server and updates
    /// every copy of it in the queue on success.
    pub fn toggle_star_current(&self) {
        if self.read_only() || self.state.borrow().live.is_live() {
            return;
        }
        // Read the track into a local first: the toggle
        // completion takes a mutable borrow later.
        let track = {
            let state = self.state.borrow();
            Self::current_track_locked(&state)
        };
        let Some(track) = track else { return };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let result = if track.starred {
                service.unstar(STAR_KIND_TRACK, &track.id).await
            } else {
                service.star(STAR_KIND_TRACK, &track.id).await
            };
            if let Err(err) = result {
                warn!("music star toggle failed: {err}");
                return;
            }
            if engine.is_disposed() {
                return;
            }
            {
                let mut state = engine.state.borrow_mut();
                if state.queue.set_starred(&track.id, !track.starred) {
                    Self::touch_queue_locked(&mut state);
                }
            }
            engine.notify(PlayerEvent::Track);
        });
    }

    /// Restores the saved queue once, paused at the saved
    /// position. The restore reads the page around the current
    /// entry as CBOR, so the window opens at the playing track
    /// without transferring the whole queue. A failed request
    /// stays retryable (bounded by the restore guard) instead
    /// of settling the mount on an empty queue; a successful
    /// empty answer settles it like any success. Every attempt
    /// of one sequence compares against the queue revision the
    /// sequence started from: a local edit in between cancels
    /// the restore instead of being overwritten by a later retry.
    pub fn restore(&self) {
        if self.is_disposed() || self.read_only() {
            return;
        }
        let (attempt, sequence_revision, captured_version_generation) = {
            let mut state = self.state.borrow_mut();
            let queue_revision = state.queue_revision;
            let captured_version_generation = state.queue.version_generation();
            match state.restore_guard.begin(queue_revision) {
                Some(attempt) => {
                    let sequence_revision = state.restore_guard.sequence_revision().unwrap_or(queue_revision);
                    (attempt, sequence_revision, captured_version_generation)
                }
                None => return,
            }
        };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let page = match fetch_queue_page(&service, 0, true).await {
                Ok(page) => page,
                Err(err) => {
                    warn!("music queue restore failed: {err}");
                    if !engine.is_disposed() {
                        engine.fail_restore_attempt(attempt, sequence_revision);
                    }
                    return;
                }
            };
            if engine.is_disposed() {
                return;
            }
            if page.entries.is_empty() {
                {
                    let mut state = engine.state.borrow_mut();
                    let _ = state.restore_guard.succeed(attempt);
                    // Even an empty restore carries the server
                    // versions: a play intent made while this
                    // read ran waits on them and sends now. They
                    // only fill missing slots, so a late answer
                    // never replaces versions a read or write
                    // already established while this one ran, and
                    // never refills a slot conflict recovery
                    // cleared since this read started.
                    if version_fill_allowed(captured_version_generation, state.queue.version_generation()) {
                        state.queue.fill_missing_server_revision(page.revision);
                        state.queue.fill_missing_position_version(page.position_version);
                    }
                }
                engine.kick_ops();
                return;
            }
            let queue = MusicQueue::restore_window(&page);
            if queue.is_empty() {
                {
                    let mut state = engine.state.borrow_mut();
                    let _ = state.restore_guard.succeed(attempt);
                    if version_fill_allowed(captured_version_generation, state.queue.version_generation()) {
                        state.queue.fill_missing_server_revision(page.revision);
                        state.queue.fill_missing_position_version(page.position_version);
                    }
                }
                engine.kick_ops();
                return;
            }
            let position_secs = if page.position_ms > 0 { page.position_ms as f64 / 1000.0 } else { 0.0 };
            {
                let mut state = engine.state.borrow_mut();
                let _ = state.restore_guard.succeed(attempt);
                if state.queue_revision != sequence_revision || state.queue.has_pending_edits() {
                    // The user already changed the queue while the
                    // saved one was loading; never restore over it.
                    // Its held edits still take the page version
                    // while none is held, so a play intent made
                    // during the read sends; an established
                    // version stays untouched. A conflict recovery
                    // since this read started advanced the version
                    // generation and blocks the fill, while the
                    // edit alone does not.
                    if version_fill_allowed(captured_version_generation, state.queue.version_generation()) {
                        state.queue.fill_missing_position_version(page.position_version);
                    }
                    drop(state);
                    engine.kick_ops();
                    return;
                }
                state.queue = queue;
                Self::touch_queue_locked(&mut state);
                state.position_secs = position_secs;
                Self::reset_track_flags_locked(&mut state);
                state.position_secs = position_secs;
                state.last_position_save_secs = position_secs;
            }
            engine.notify(PlayerEvent::Queue);
            engine.notify(PlayerEvent::Track);
            engine.kick_ops();
            engine.load_current_track(false, (position_secs > 0.0).then_some(position_secs));
        });
    }

    /// Settles one failed restore attempt. A local queue edit
    /// since the sequence started cancels the sequence without a
    /// retry; otherwise the guard decides whether another attempt
    /// may run within its failure bound.
    fn fail_restore_attempt(&self, attempt: u64, sequence_revision: u64) {
        let retry = {
            let mut state = self.state.borrow_mut();
            if state.queue_revision == sequence_revision {
                state.restore_guard.fail(attempt)
            } else {
                state.restore_guard.cancel(attempt);
                false
            }
        };
        if retry {
            self.arm_restore_retry();
        } else {
            // Giving up clears the armed slot and wakes the
            // writer: an edit waiting for the position version
            // starts its own read instead of waiting behind a
            // retry that will never run.
            self.state.borrow_mut().restore_retry = None;
            self.kick_ops();
        }
    }

    /// Arms one delayed restore retry after a failed attempt.
    /// The timer clears its own slot and the guard flag before
    /// the next attempt starts, so a fired timer never leaves
    /// an armed retry behind.
    fn arm_restore_retry(&self) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let timeout = Timeout::new(RESTORE_RETRY_MS, move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                {
                    let mut state = engine.state.borrow_mut();
                    state.restore_retry = None;
                    state.restore_guard.retry_fired();
                }
                engine.restore();
            }
        });
        let mut state = self.state.borrow_mut();
        state.restore_guard.arm_retry();
        state.restore_retry = Some(timeout);
    }

    /// One position tick: refreshes the position from the audio
    /// element, notifies subscribers once per displayed second
    /// while playing, starts the next preload in the last
    /// seconds and scrobbles a long enough heard track. The
    /// audio `timeupdate` events drive the same tick while
    /// playing; the interval only backs them up.
    fn on_tick(&self) {
        {
            let state = self.state.borrow();
            if !tick_wanted(state.playing, state.pending_play, state.position_preview) {
                return;
            }
        }
        let (newly_qualifying, emit_position) = {
            let mut state = self.state.borrow_mut();
            if Self::source_is_current(&state) && !state.live.is_live() {
                if let Some(audio) = state.current_audio.clone() {
                    let position =
                        tick_reading_position(audio.current_time(), state.transcode_offset_secs, state.pending_seek);
                    let playing = state.playing;
                    let preview = state.position_preview;
                    state.heard.observe(position, playing, preview);
                    if !state.position_preview {
                        state.position_secs = position;
                    }
                    if let Some(duration) = accepted_stream_duration(state.current_is_transcode, audio.duration()) {
                        state.duration_secs = duration;
                    }
                }
            }
            let emit_position = should_emit_position(
                state.playing,
                state.position_preview,
                state.position_emit_second,
                state.position_secs,
            );
            if emit_position {
                state.position_emit_second = Some(position_emit_second(state.position_secs));
            }
            let current = state.queue.current_track().map(|track| (track.id.clone(), track.duration_secs));
            // The tick only marks the current playback qualifying
            // in its attempt entry; the one driver sends. A track
            // that never minted an id (a paused first load) mints
            // one here, before it can qualify unnamed.
            if current.is_some() {
                state.ensure_playback_id();
            }
            let playback_id = state.playback_id.clone();
            let newly_qualifying = current.is_some_and(|(track_id, duration_secs)| {
                state.playing
                    && state.live.allows_scrobble()
                    && !state.position_preview
                    && should_scrobble(state.heard.heard_secs(), duration_secs)
                    && state.scrobble_attempts.mark_qualifying(&track_id, playback_id.as_deref())
            });
            (newly_qualifying, emit_position)
        };
        if newly_qualifying {
            self.drive_scrobble_attempts();
        }
        let periodic_due = {
            let state = self.state.borrow();
            periodic_position_due(
                state.playing,
                state.position_preview,
                state.live.is_live(),
                state.queue.current_track().is_some(),
                state.position_secs,
                state.last_position_save_secs,
            )
        };
        if periodic_due {
            let position = self.state.borrow().position_secs;
            self.state.borrow_mut().last_position_save_secs = position;
            self.schedule_position_save();
        }
        let has_track = { self.state.borrow().queue.current_track().is_some() };
        if emit_position && has_track {
            self.notify(PlayerEvent::Position);
        }
        self.maybe_preload_next();
    }

    fn maybe_preload_next(&self) {
        let next_track = {
            let state = self.state.borrow();
            if !state.playing || state.loading_next || !state.live.allows_preload() {
                return;
            }
            let duration = if state.duration_secs > 0.0 {
                state.duration_secs
            } else {
                state.queue.current_track().and_then(|track| track.duration_secs).map_or(0.0, |secs| secs as f64)
            };
            let remaining = duration - state.position_secs;
            if duration <= 0.0 || remaining < 0.0 || remaining > PRELOAD_REMAINING_SECS {
                return;
            }
            let Some(next_index) = state.queue.next_index() else { return };
            let Some(next_entry) = state.queue.entries().get(next_index) else { return };
            if state.preload.as_ref().is_some_and(|preload| preload.track_id == next_entry.track.id) {
                return;
            }
            next_entry.track.clone()
        };
        self.state.borrow_mut().loading_next = true;
        let service = self.service.clone();
        let engine = self.clone();
        let generation = self.state.borrow().generation;
        spawn_local(async move {
            let transcode = {
                let state = engine.state.borrow();
                Self::needs_transcode(&next_track, state.next_audio.as_ref())
            };
            let format = transcode.then_some(TRANSCODE_FORMAT);
            let minted = service.get_stream_url(&next_track.id, format, None).await;
            {
                let mut state = engine.state.borrow_mut();
                state.loading_next = false;
                if state.generation != generation || state.disposed {
                    return;
                }
                let still_next = state
                    .queue
                    .next_index()
                    .and_then(|index| state.queue.entries().get(index))
                    .is_some_and(|entry| entry.track.id == next_track.id);
                if !still_next {
                    return;
                }
                if let Ok(Some(stream)) = minted {
                    if let Some(audio) = state.next_audio.clone() {
                        audio.set_src(&stream.url);
                        audio.load();
                    }
                    state.preload = Some(PreloadedNext {
                        track_id: next_track.id.clone(),
                        url: stream.url.clone(),
                        is_transcode: transcode,
                    });
                }
            }
        });
    }

    fn on_loaded_metadata(&self, fired: &HtmlAudioElement) {
        let mut should_play = false;
        let mut generation = 0;
        let publish = {
            let mut state = self.state.borrow_mut();
            if !is_current_audio(&state, fired) || !Self::source_is_current(&state) {
                return;
            }
            let duration_before = seek_duration_locked(&state);
            if let Some(duration) = accepted_stream_duration(state.current_is_transcode, fired.duration()) {
                state.duration_secs = duration;
            }
            let mut seek_applied = false;
            if state.current_is_transcode {
                state.pending_seek = None;
            } else if let Some(seek) = state.pending_seek.take() {
                fired.set_current_time(seek);
                state.position_secs = seek;
                state.heard.sync(seek);
                seek_applied = true;
            }
            let publish = metadata_publish_needed(duration_before, seek_duration_locked(&state), seek_applied);
            if state.pending_play {
                should_play = true;
                state.pending_play = false;
                state.playing = true;
                generation = state.generation;
            }
            publish
        };
        if should_play {
            self.play_audio_element(fired.clone(), generation);
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
        } else if publish {
            // Paused ticks stay silent, so a duration learned
            // here (or a seek that landed) publishes once, or
            // the seek control never wakes up.
            self.notify(PlayerEvent::Position);
        }
    }

    fn on_ended(&self, fired: &HtmlAudioElement) {
        {
            let state = self.state.borrow();
            if !is_current_audio(&state, fired) || state.live.is_live() || !Self::source_is_current(&state) {
                return;
            }
        }
        // The scrobble check uses the heard time, fed with the
        // final position first, so seeking to the end still does
        // not count as listening to the track.
        let newly_qualifying = {
            let mut state = self.state.borrow_mut();
            let final_position = effective_position(fired.current_time(), state.transcode_offset_secs);
            let playing = state.playing;
            state.heard.observe(final_position, playing, false);
            let track = Self::current_track_locked(&state);
            if track.is_some() {
                state.ensure_playback_id();
            }
            let playback_id = state.playback_id.clone();
            track.is_some_and(|track| {
                let duration = track.duration_secs.or_else(|| {
                    if state.duration_secs > 0.0 {
                        Some(state.duration_secs as u64)
                    } else {
                        None
                    }
                });
                should_scrobble(state.heard.heard_secs(), duration)
                    && state.scrobble_attempts.mark_qualifying(&track.id, playback_id.as_deref())
            })
        };
        if newly_qualifying {
            self.drive_scrobble_attempts();
        }
        let advanced = {
            let mut state = self.state.borrow_mut();
            let moved = state.queue.advance_next().is_some();
            if moved {
                // A natural track end is no user selection: a
                // pending play intent stays current and may still
                // replace this advance when its answer lands.
                Self::touch_queue_locked(&mut state);
                let next_id = Self::current_track_locked(&state).map(|track| track.id);
                let preloaded = state.preload.take().filter(|preload| Some(&preload.track_id) == next_id.as_ref());
                if let Some(preload) = preloaded {
                    let previous_audio = state.current_audio.take();
                    state.current_audio = state.next_audio.take();
                    state.next_audio = previous_audio;
                    state.generation += 1;
                    state.source_generation = state.generation;
                    // The shared reset also zeroes the position
                    // save baseline, so the new track saves from
                    // its own start instead of the old position.
                    Self::reset_track_flags_locked(&mut state);
                    state.current_stream_url = Some(preload.url);
                    state.current_is_transcode = preload.is_transcode;
                    state.pending_play = true;
                    state.playing = true;
                } else {
                    Self::reset_track_flags_locked(&mut state);
                }
            }
            moved
        };
        if !advanced {
            let past_window = { self.state.borrow().queue.can_advance_past_window() };
            if past_window {
                self.begin_pending_advance(PendingAdvance::Next, false);
                return;
            }
            let mut state = self.state.borrow_mut();
            Self::finish_queue_end_locked(&mut state);
            drop(state);
            self.stop_tick_interval();
            self.update_media_session();
            self.notify(PlayerEvent::Playback);
            self.schedule_position_save();
            return;
        }
        self.notify(PlayerEvent::Track);
        let swapped_preloaded = self.state.borrow().current_stream_url.is_some();
        if swapped_preloaded {
            let generation = self.state.borrow().generation;
            // Bind before the call: a play rejection re-enters.
            let audio = self.state.borrow().current_audio.clone();
            if let Some(audio) = audio {
                self.play_audio_element(audio, generation);
            }
            self.start_tick_interval();
            self.update_media_session();
            // Read the id into a local first: report_now_playing
            // takes a mutable borrow, so no state borrow may
            // live across the call.
            let track_id = {
                let state = self.state.borrow();
                Self::current_track_id_of(&state.queue)
            };
            if let Some(track_id) = track_id {
                self.report_now_playing(&track_id);
            }
        } else {
            self.load_current_track(true, None);
        }
        self.schedule_position_save();
        self.maybe_prefetch_edge();
    }

    /// A media error mints the stream URL one more time and resumes
    /// at the previous position. Browsers hide the HTTP status of an
    /// audio error, so the event itself is the 401 or 403 signal.
    /// When the one remint is spent, playback stops at the last
    /// position with the failed URL cleared, so the next explicit
    /// Play mints a fresh URL instead of replaying the dead source.
    fn on_error(&self, fired: &HtmlAudioElement) {
        if self.state.borrow().live.is_live() {
            self.on_live_error(fired);
            return;
        }
        let (track, generation, saved_position, is_transcode) = {
            let mut state = self.state.borrow_mut();
            if !is_current_audio(&state, fired) || !Self::source_is_current(&state) {
                return;
            }
            match media_error_action(state.remint_used, state.current_stream_url.is_some()) {
                MediaErrorAction::Ignore => return,
                MediaErrorAction::Exhausted => {
                    let from_audio = fired.current_time();
                    if from_audio.is_finite() && from_audio > 0.0 {
                        state.position_secs = effective_position(from_audio, state.transcode_offset_secs);
                    }
                    state.playing = false;
                    state.pending_play = false;
                    state.current_stream_url = None;
                    state.current_is_transcode = false;
                    state.remint_used = false;
                    state.transcode_offset_secs = 0.0;
                    state.pending_seek = None;
                    Self::stop_current_audio_locked(&mut state);
                    drop(state);
                    self.stop_tick_interval();
                    self.update_media_session();
                    self.notify(PlayerEvent::Playback);
                    self.notify(PlayerEvent::Track);
                    return;
                }
                MediaErrorAction::Remint => {}
            }
            let Some(track) = Self::current_track_locked(&state) else { return };
            state.remint_used = true;
            state.generation += 1;
            state.source_generation = 0;
            let from_audio = fired.current_time();
            let saved = if from_audio.is_finite() && from_audio > 0.0 {
                effective_position(from_audio, state.transcode_offset_secs)
            } else {
                state.position_secs
            };
            state.position_secs = saved;
            state.pending_seek = Some(saved);
            state.pending_play = state.playing;
            (track, state.generation, saved, state.current_is_transcode)
        };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let format = is_transcode.then_some(TRANSCODE_FORMAT);
            let minted = service.get_stream_url(&track.id, format, None).await;
            let stream = if let Ok(Some(stream)) = minted {
                stream
            } else {
                engine.on_stream_mint_failed(&track.id, generation);
                return;
            };
            {
                let mut state = engine.state.borrow_mut();
                if state.generation != generation
                    || Self::current_track_locked(&state).is_none_or(|now| now.id != track.id)
                {
                    return;
                }
                // The latest seek stored while this mint ran wins
                // over the position saved at the error.
                let effective_seek = effective_remint_seek(saved_position, state.pending_seek);
                state.current_stream_url = Some(stream.url.clone());
                state.transcode_offset_secs = if is_transcode { effective_seek } else { 0.0 };
                state.source_generation = generation;
                let src = if is_transcode {
                    media_url_with_param(&stream.url, "time_offset", &time_offset_param(effective_seek))
                } else {
                    stream.url.clone()
                };
                if let Some(audio) = state.current_audio.clone() {
                    audio.set_src(&src);
                    audio.load();
                }
                // Keep the latest playback intent: a pause pressed
                // while this mint was pending stays paused, and an
                // untouched pending_play still resumes.
                state.pending_seek = Some(effective_seek);
            }
            engine.notify(PlayerEvent::Position);
        });
    }

    fn begin_live_remint_locked(state: &mut EngineState) -> Option<(String, u64, bool, u64)> {
        if state.remint_used {
            return None;
        }
        let station = state.live.station().cloned()?;
        state.remint_used = true;
        state.generation += 1;
        state.source_generation = 0;
        state.pending_play = state.playing;
        Some((station.id, state.generation, state.playing, state.stop_generation))
    }

    fn apply_live_remint_locked(
        state: &mut EngineState,
        station_id: &str,
        generation: u64,
        stream_url: &str,
        was_playing: bool,
        stop_generation: u64,
    ) -> bool {
        if state.generation != generation || state.live.station().is_none_or(|now| now.id != station_id) {
            return false;
        }
        // A Pause pressed while the remint ran bumps the stop
        // generation. Staying paused rejects the completion and
        // clears the failed source, so the next Play remints
        // instead of resuming the dead URL; a later resume
        // (playing again) adopts the fresh stream.
        if state.stop_generation != stop_generation && !state.playing {
            state.current_stream_url = None;
            state.remint_used = false;
            state.source_generation = 0;
            return false;
        }
        state.current_stream_url = Some(stream_url.to_string());
        state.source_generation = generation;
        state.pending_play = if state.stop_generation == stop_generation { was_playing } else { state.playing };
        true
    }

    /// Starts a fresh mint for an exhausted station on an
    /// explicit Play press. The station stays loaded while the
    /// fetch runs; a spent remint budget no longer applies
    /// because the press is a new user intent.
    fn begin_live_replay_locked(state: &mut EngineState) -> Option<(String, u64, u64)> {
        if state.current_stream_url.is_some() {
            return None;
        }
        let station = state.live.station().cloned()?;
        state.remint_used = true;
        state.generation += 1;
        state.source_generation = 0;
        state.pending_play = true;
        Some((station.id, state.generation, state.stop_generation))
    }

    /// Installs the freshly fetched station stream of a replay
    /// started by [`Self::begin_live_replay_locked`]. A stale
    /// generation or a station that left in the meantime
    /// applies nothing.
    fn apply_live_replay_locked(
        state: &mut EngineState,
        station_id: &str,
        generation: u64,
        stream_url: &str,
        stop_generation: u64,
    ) -> bool {
        if state.generation != generation
            || state.live.station().is_none_or(|now| now.id != station_id)
            || state.stop_generation != stop_generation
        {
            return false;
        }
        state.current_stream_url = Some(stream_url.to_string());
        state.source_generation = generation;
        state.pending_play = true;
        state.playing = true;
        state.remint_used = false;
        true
    }

    /// Stops live playback after its error recovery ran out,
    /// mirroring the track path: the station stays loaded and
    /// paused, the dead stream URL clears, and the next Play
    /// mints a fresh URL.
    fn exhaust_live_error_locked(state: &mut EngineState) {
        state.playing = false;
        state.pending_play = false;
        state.current_stream_url = None;
        state.remint_used = false;
        Self::stop_current_audio_locked(state);
    }

    fn stop_live_after_failed_remint(&self, station_id: &str, generation: u64, _stop_generation: u64) {
        {
            let mut state = self.state.borrow_mut();
            // Settlement follows the station and generation only:
            // a pause-and-resume cycle during the fetch bumps the
            // stop generation, but the failed source still belongs
            // to this request and must not stay installed as
            // playing. The pause sequence decides autoplay in the
            // apply paths, never whether a failure settles.
            if state.generation != generation || state.live.station().is_none_or(|now| now.id != station_id) {
                return;
            }
            Self::exhaust_live_error_locked(&mut state);
        }
        self.stop_tick_interval();
        self.update_media_session();
        self.notify(PlayerEvent::Playback);
        self.notify(PlayerEvent::Track);
    }

    /// A media error on a station re-mints its bound stream URL
    /// once through the radio endpoint and reloads the stream.
    /// A spent remint, a failed fetch, or a station that no
    /// longer exists stops playback instead of leaving the bar
    /// showing a dead stream as playing.
    fn on_live_error(&self, fired: &HtmlAudioElement) {
        enum LiveErrorStart {
            Remint(String, u64, bool, u64),
            Stop,
            Ignore,
        }
        let start = {
            let mut state = self.state.borrow_mut();
            if is_current_audio(&state, fired) {
                match live_remint_decision(state.remint_used, state.live.station().is_some()) {
                    LiveRemintDecision::Ignore => LiveErrorStart::Ignore,
                    LiveRemintDecision::Stop => LiveErrorStart::Stop,
                    LiveRemintDecision::Remint => match Self::begin_live_remint_locked(&mut state) {
                        Some((station_id, generation, was_playing, stop_generation)) => {
                            LiveErrorStart::Remint(station_id, generation, was_playing, stop_generation)
                        }
                        None => LiveErrorStart::Ignore,
                    },
                }
            } else {
                LiveErrorStart::Ignore
            }
        };
        let (station_id, generation, was_playing, stop_generation) = match start {
            LiveErrorStart::Ignore => return,
            LiveErrorStart::Stop => {
                let stopped = {
                    let mut state = self.state.borrow_mut();
                    if is_current_audio(&state, fired) && state.live.is_live() {
                        Self::exhaust_live_error_locked(&mut state);
                        true
                    } else {
                        false
                    }
                };
                if stopped {
                    self.stop_tick_interval();
                    self.update_media_session();
                    self.notify(PlayerEvent::Playback);
                    self.notify(PlayerEvent::Track);
                }
                return;
            }
            LiveErrorStart::Remint(station_id, generation, was_playing, stop_generation) => {
                (station_id, generation, was_playing, stop_generation)
            }
        };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let stations = if let Ok(Some(stations)) = service.get_radio().await {
                stations
            } else {
                engine.stop_live_after_failed_remint(&station_id, generation, stop_generation);
                return;
            };
            let Some(station) = stations.into_iter().find(|station| station.id == station_id) else {
                engine.stop_live_after_failed_remint(&station_id, generation, stop_generation);
                return;
            };
            {
                let mut state = engine.state.borrow_mut();
                if !Self::apply_live_remint_locked(
                    &mut state,
                    &station_id,
                    generation,
                    &station.stream_url,
                    was_playing,
                    stop_generation,
                ) {
                    return;
                }
                if let Some(audio) = state.current_audio.clone() {
                    audio.set_src(&station.stream_url);
                    audio.load();
                }
            }
            if was_playing {
                engine.start_tick_interval();
            }
            engine.notify(PlayerEvent::Playback);
        });
    }

    /// One poll tick of the live now playing title. The poll runs
    /// only while a station plays and the tab stays visible.
    fn on_radio_poll_tick(&self) {
        let (station_id, poll_seq, generation) = {
            let mut state = self.state.borrow_mut();
            let playing = state.playing;
            let Some((station_id, poll_seq)) = state.live.begin_poll(now_ms(), document_visible(), playing) else {
                return;
            };
            (station_id, poll_seq, state.generation)
        };
        let service = self.service.clone();
        let engine = self.clone();
        spawn_local(async move {
            let Ok(Some(stations)) = service.get_radio().await else {
                engine.state.borrow_mut().live.cancel_poll(poll_seq);
                return;
            };
            let Some(station) = stations.into_iter().find(|station| station.id == station_id) else {
                engine.state.borrow_mut().live.cancel_poll(poll_seq);
                return;
            };
            let now_playing: Option<MusicRadioNowPlayingDto> = station.now_playing.clone();
            let applied = {
                let mut state = engine.state.borrow_mut();
                if state.generation == generation {
                    state.live.finish_poll(poll_seq, &station_id, now_playing, now_ms())
                } else {
                    state.live.cancel_poll(poll_seq);
                    false
                }
            };
            if applied {
                engine.update_media_session();
                engine.notify(PlayerEvent::Track);
            }
        });
    }

    fn attach_audio_events(&self) {
        let audios: Vec<HtmlAudioElement> =
            [self.state.borrow().current_audio.clone(), self.state.borrow().next_audio.clone()]
                .into_iter()
                .flatten()
                .collect();
        for audio in audios {
            for (event_name, kind) in [
                ("ended", AudioEventKind::Ended),
                ("error", AudioEventKind::Error),
                ("loadedmetadata", AudioEventKind::LoadedMetadata),
                ("timeupdate", AudioEventKind::TimeUpdate),
            ] {
                let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
                let service = self.service.clone();
                let fired = audio.clone();
                let closure = Closure::<dyn FnMut(Event)>::wrap(Box::new(move |_event: Event| {
                    if let Some(engine) = Self::upgrade(&weak, &service) {
                        match kind {
                            AudioEventKind::Ended => engine.on_ended(&fired),
                            AudioEventKind::Error => engine.on_error(&fired),
                            AudioEventKind::LoadedMetadata => engine.on_loaded_metadata(&fired),
                            AudioEventKind::TimeUpdate => {
                                // Only the current element drives
                                // the position tick; the preload
                                // element stays silent.
                                let is_current = {
                                    let state = engine.state.borrow();
                                    is_current_audio(&state, &fired)
                                };
                                if is_current {
                                    engine.on_tick();
                                }
                            }
                        }
                    }
                }));
                let _ = audio.add_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref());
                self.state.borrow_mut().dom_closures.push((audio.clone(), event_name, closure));
            }
        }
    }

    /// Starts the backup position tick when it is not running.
    /// The audio timeupdate events drive ticks while playing;
    /// the interval only backs them up, so it runs nowhere else.
    fn start_tick_interval(&self) {
        if self.state.borrow().disposed || self.state.borrow().tick_interval.is_some() {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        let timer = {
            let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
            let service = self.service.clone();
            let interval = Interval::new(TICK_MS, move || {
                if let Some(engine) = Self::upgrade(&weak, &service) {
                    engine.on_tick();
                }
            });
            TickTimer { _interval: interval }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let timer = TickTimer {};
        self.state.borrow_mut().tick_interval = Some(timer);
    }

    fn start_poll_interval(&self) {
        let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
        let service = self.service.clone();
        let interval = Interval::new(u32::try_from(LIVE_POLL_INTERVAL_MS).unwrap_or(15_000), move || {
            if let Some(engine) = Self::upgrade(&weak, &service) {
                engine.on_radio_poll_tick();
            }
        });
        self.state.borrow_mut().poll_interval = Some(interval);
    }

    /// Stops the backup position tick. Dropping the interval
    /// cancels its timer.
    fn stop_tick_interval(&self) { self.state.borrow_mut().tick_interval = None; }

    /// Publishes the current track metadata and the playback state
    /// to the browser media session, so lock screens and hardware
    /// keys follow the player. Browsers without a media session
    /// simply skip this.
    fn update_media_session(&self) {
        if self.is_disposed() {
            return;
        }
        let Some(session) = media_session() else { return };
        let snapshot = self.snapshot();
        let metadata = match (&snapshot.live, &snapshot.current_track) {
            (Some(station), _) => media_metadata_for_live(station),
            (None, Some(track)) => media_metadata_for(track),
            (None, None) => None,
        };
        match metadata {
            Some(metadata) => {
                let _ = js_sys::Reflect::set(&session, &JsValue::from("metadata"), &metadata);
            }
            None => {
                let _ = js_sys::Reflect::set(&session, &JsValue::from("metadata"), &JsValue::NULL);
            }
        }
        let state_name =
            media_session_state(snapshot.live.is_some() || snapshot.current_track.is_some(), snapshot.playing);
        let _ = js_sys::Reflect::set(&session, &JsValue::from("playbackState"), &JsValue::from(state_name));
    }

    fn register_media_session_handlers(&self) {
        let Some(session) = media_session() else { return };
        let Ok(handler) = js_sys::Reflect::get(&session, &JsValue::from("setActionHandler")) else { return };
        let Ok(handler) = handler.dyn_into::<js_sys::Function>() else { return };
        for (name, action) in [
            ("play", MediaAction::Play),
            ("pause", MediaAction::Pause),
            ("previoustrack", MediaAction::Previous),
            ("nexttrack", MediaAction::Next),
            ("seekto", MediaAction::SeekTo),
        ] {
            let weak: Weak<RefCell<EngineState>> = Rc::downgrade(&self.state);
            let service = self.service.clone();
            let closure = Closure::<dyn FnMut(JsValue)>::wrap(Box::new(move |details: JsValue| {
                if let Some(engine) = Self::upgrade(&weak, &service) {
                    match action {
                        MediaAction::Play => engine.play(),
                        MediaAction::Pause => engine.pause(),
                        MediaAction::Previous => engine.previous(),
                        MediaAction::Next => engine.next(),
                        MediaAction::SeekTo => {
                            if let Ok(seek) = js_sys::Reflect::get(&details, &JsValue::from("seekTime")) {
                                if let Some(seek) = seek.as_f64() {
                                    engine.seek_to(seek);
                                }
                            }
                        }
                    }
                }
            }));
            let callback: js_sys::Function = closure.as_ref().unchecked_ref::<js_sys::Function>().clone();
            let _ = handler.call2(&session, &JsValue::from(name), &JsValue::from(callback));
            self.state.borrow_mut().media_closures.push((name, closure));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaAction {
    Play,
    Pause,
    Previous,
    Next,
    SeekTo,
}

fn create_audio_element() -> Option<HtmlAudioElement> { HtmlAudioElement::new().ok() }

fn apply_volume(audio: Option<&HtmlAudioElement>, volume: f64, muted: bool) {
    if let Some(audio) = audio {
        audio.set_volume(clamp_volume(if muted { 0.0 } else { volume }));
        audio.set_muted(muted);
    }
}

fn is_current_audio(state: &EngineState, fired: &HtmlAudioElement) -> bool {
    state.current_audio.as_ref().is_some_and(|audio| JsValue::from(audio.clone()) == JsValue::from(fired.clone()))
}

/// The playback state name for the browser media session. With
/// no current track the session reads none, so a vanished track
/// never keeps showing as playing.
fn media_session_state(has_track: bool, playing: bool) -> &'static str {
    if !has_track {
        "none"
    } else if playing {
        "playing"
    } else {
        "paused"
    }
}

/// The browser media session object when the browser offers one.
/// The typed web-sys binding sits behind an unstable flag, so the
/// player reads the object dynamically instead.
fn media_session() -> Option<JsValue> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
    #[cfg(target_arch = "wasm32")]
    {
        let window = window()?;
        let navigator: js_sys::Object = window.navigator().unchecked_into();
        let session = js_sys::Reflect::get(&navigator, &JsValue::from("mediaSession")).ok()?;
        if session.is_undefined() || session.is_null() {
            None
        } else {
            Some(session)
        }
    }
}

/// Whether the document tab is visible. Browsers without the
/// visibility state count as visible, so the poll still runs.
fn document_visible() -> bool {
    let Some(document) = window().and_then(|win| win.document()) else { return true };
    js_sys::Reflect::get(&document, &JsValue::from("visibilityState"))
        .ok()
        .and_then(|state| state.as_string())
        .is_none_or(|state| state == "visible")
}

fn media_metadata_for_live(station: &LiveStation) -> Option<JsValue> {
    let window = window()?;
    let window_object: js_sys::Object = window.unchecked_into();
    let constructor = js_sys::Reflect::get(&window_object, &JsValue::from("MediaMetadata")).ok()?;
    let constructor = constructor.dyn_into::<js_sys::Function>().ok()?;
    let init = js_sys::Object::new();
    let (title, artist) = match &station.now_playing {
        Some(now_playing) => (now_playing.title.clone(), now_playing.artist.clone()),
        None => (station.name.clone(), String::new()),
    };
    let _ = js_sys::Reflect::set(&init, &JsValue::from("title"), &JsValue::from(&title));
    let _ = js_sys::Reflect::set(&init, &JsValue::from("artist"), &JsValue::from(&artist));
    let _ = js_sys::Reflect::set(&init, &JsValue::from("album"), &JsValue::from(&station.name));
    if let Some(logo) = station.logo.as_deref().filter(|logo| !logo.is_empty()) {
        let artwork = js_sys::Array::new();
        let image = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&image, &JsValue::from("src"), &JsValue::from(logo));
        artwork.push(&image);
        let _ = js_sys::Reflect::set(&init, &JsValue::from("artwork"), &JsValue::from(artwork));
    }
    let arguments = js_sys::Array::new();
    arguments.push(&init);
    js_sys::Reflect::construct(&constructor, &arguments).ok()
}

fn media_metadata_for(track: &MusicTrackDto) -> Option<JsValue> {
    let window = window()?;
    let window_object: js_sys::Object = window.unchecked_into();
    let constructor = js_sys::Reflect::get(&window_object, &JsValue::from("MediaMetadata")).ok()?;
    let constructor = constructor.dyn_into::<js_sys::Function>().ok()?;
    let init = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&init, &JsValue::from("title"), &JsValue::from(&track.title));
    let _ = js_sys::Reflect::set(
        &init,
        &JsValue::from("artist"),
        &JsValue::from(track.artist.as_deref().unwrap_or_default()),
    );
    let _ = js_sys::Reflect::set(
        &init,
        &JsValue::from("album"),
        &JsValue::from(track.album.as_deref().unwrap_or_default()),
    );
    if let Some(cover_url) = track.cover_url.as_deref() {
        let artwork = js_sys::Array::new();
        let image = js_sys::Object::new();
        let _ =
            js_sys::Reflect::set(&image, &JsValue::from("src"), &JsValue::from(cover_url_with_size(cover_url, 600)));
        let _ = js_sys::Reflect::set(&image, &JsValue::from("sizes"), &JsValue::from("600x600"));
        artwork.push(&image);
        let _ = js_sys::Reflect::set(&init, &JsValue::from("artwork"), &JsValue::from(artwork));
    }
    let arguments = js_sys::Array::new();
    arguments.push(&init);
    js_sys::Reflect::construct(&constructor, &arguments).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_targets_clamp_to_the_track_or_floor_at_zero() {
        assert_eq!(clamp_seek_target(-5.0, 100.0), 0.0);
        assert_eq!(clamp_seek_target(50.0, 100.0), 50.0);
        assert_eq!(clamp_seek_target(150.0, 100.0), 100.0);
        assert_eq!(clamp_seek_target(-5.0, 0.0), 0.0);
        assert_eq!(clamp_seek_target(50.0, 0.0), 50.0);
    }

    #[test]
    fn media_session_state_is_none_without_a_current_track() {
        assert_eq!(media_session_state(false, true), "none");
        assert_eq!(media_session_state(false, false), "none");
        assert_eq!(media_session_state(true, true), "playing");
        assert_eq!(media_session_state(true, false), "paused");
    }

    #[test]
    fn volume_clamps_to_the_audio_range() {
        assert_eq!(clamp_volume(-0.5), 0.0);
        assert_eq!(clamp_volume(0.0), 0.0);
        assert_eq!(clamp_volume(0.42), 0.42);
        assert_eq!(clamp_volume(1.5), 1.0);
        assert_eq!(clamp_volume(f64::NAN), 1.0);
        assert_eq!(clamp_volume(f64::INFINITY), 1.0);
    }

    #[test]
    fn snapshot_seek_text_uses_position_and_effective_duration() {
        let snapshot = PlayerSnapshot {
            queue_rows: Rc::new(Vec::new()),
            queue_offset: 0,
            queue_total: 0,
            current_index: None,
            current_track: None,
            playing: false,
            position_secs: 65.0,
            duration_secs: 0.0,
            volume: 1.0,
            muted: false,
            shuffle: false,
            live: None,
            queue_limit_notice: 0,
        };
        assert_eq!(snapshot.effective_duration_secs(), 0.0);
        assert_eq!(snapshot.seek_aria_value_text(), "1:05 / 0:00");

        let playing = PlayerSnapshot { position_secs: 5.0, duration_secs: 125.0, playing: true, ..snapshot };
        assert_eq!(playing.effective_duration_secs(), 125.0);
        assert_eq!(playing.seek_aria_value_text(), "0:05 / 2:05");
    }

    fn test_state() -> EngineState {
        EngineState {
            current_audio: None,
            next_audio: None,
            queue: MusicQueue::new(),
            playing: false,
            position_secs: 0.0,
            duration_secs: 0.0,
            volume: 1.0,
            muted: false,
            generation: 0,
            current_stream_url: None,
            current_is_transcode: false,
            remint_used: false,
            pending_seek: None,
            pending_play: false,
            preload: None,
            loading_next: false,
            scrobble_attempts: ScrobbleAttempts::new(),
            scrobble_in_flight: false,
            scrobble_timer: None,
            playback_confirmed_id: None,
            playback_confirmed_at_ms: None,
            stop_generation: 0,
            playback_id: None,
            playback_seq: 0,
            evidence_stale: false,
            position_debouncer: PositionSyncDebouncer::new(),
            queue_write_in_flight: None,
            seek_coalescer: SeekCoalescer::new(),
            seek_base: None,
            seek_timeout: None,
            position_preview: false,
            position_preview_before: None,
            position_timeout: None,
            tick_interval: None,
            poll_interval: None,
            live: LiveMode::new(),
            listeners: Vec::new(),
            next_listener_id: 1,
            dom_closures: Vec::new(),
            media_closures: Vec::new(),
            restore_guard: RestoreGuard::new(),
            restore_retry: None,
            queue_rows_snapshot: Rc::new(Vec::new()),
            source_play_refresh: None,
            queue_refresh_after_ops: false,
            queue_revision: 0,
            play_intents: SearchGuard::new(),
            ops_pending: VecDeque::new(),
            writer_read_in_flight: false,
            writer_read_retry: None,
            window_fetch_in_flight: false,
            queue_read_deferred: false,
            deferred_scroll: None,
            deferred_source_play: None,
            position_emit_second: None,
            pending_advance: None,
            older_page_retries: 0,
            structural_rollback_retries: 0,
            last_position_save_secs: 0.0,
            heard: HeardTracker::new(),
            transcode_offset_secs: 0.0,
            source_generation: 0,
            queue_limit_notice: 0,
            disposed: false,
        }
    }

    #[test]
    fn tick_reading_prefers_a_pending_seek_over_the_element_time() {
        assert_eq!(
            tick_reading_position(0.0, 60.0, Some(75.0)),
            75.0,
            "a stored seek wins over the not-yet-seeked element"
        );
        assert_eq!(tick_reading_position(12.5, 60.0, None), 72.5, "without a pending seek the element time counts");
        assert_eq!(tick_reading_position(12.5, 0.0, Some(0.0)), 0.0, "a pending seek to the start wins too");
    }

    #[test]
    fn clearing_a_position_preview_reports_whether_one_was_showing() {
        let mut state = test_state();
        state.position_preview = true;
        assert!(MusicPlayerEngine::clear_position_preview_locked(&mut state), "a showing preview clears");
        assert!(!state.position_preview);
        assert!(!MusicPlayerEngine::clear_position_preview_locked(&mut state), "a second clear is a no-op");
    }

    #[test]
    fn clearing_a_position_preview_restores_the_committed_position() {
        let mut state = test_state();
        state.position_secs = 80.0;
        state.position_preview = true;
        state.position_preview_before = Some(20.0);
        assert!(MusicPlayerEngine::clear_position_preview_locked(&mut state), "a showing preview clears");
        assert_eq!(state.position_secs, 20.0, "the committed position returns, not the previewed one");
        assert_eq!(state.position_preview_before, None, "the stored committed position drops");
        assert!(!MusicPlayerEngine::clear_position_preview_locked(&mut state), "a second clear is a no-op");
        assert_eq!(state.position_secs, 20.0, "a second clear keeps the committed position");
    }

    #[test]
    fn cancelling_a_preview_for_a_pause_restores_the_real_playhead() {
        assert_eq!(
            preview_cancel_restore(None, Some(27.0), 20.0),
            27.0,
            "the source position wins over the drag start"
        );
        assert_eq!(preview_cancel_restore(Some(5.0), Some(27.0), 20.0), 5.0, "a pending seek wins over the source");
        assert_eq!(preview_cancel_restore(Some(0.0), Some(27.0), 20.0), 0.0, "a pending seek to zero wins too");
        assert_eq!(preview_cancel_restore(None, None, 20.0), 20.0, "without a source the committed position returns");

        let mut state = test_state();
        state.position_secs = 80.0;
        state.position_preview = true;
        state.position_preview_before = Some(20.0);
        assert!(
            MusicPlayerEngine::cancel_preview_at_real_position_locked(&mut state, Some(27.0)),
            "a showing preview clears"
        );
        assert_eq!(state.position_secs, 27.0, "the pause save reads the real playhead, not the drag start");
        assert_eq!(state.position_preview_before, None);

        let mut pending_state = test_state();
        pending_state.position_secs = 80.0;
        pending_state.position_preview = true;
        pending_state.position_preview_before = Some(20.0);
        pending_state.pending_seek = Some(33.0);
        assert!(
            MusicPlayerEngine::cancel_preview_at_real_position_locked(&mut pending_state, Some(27.0)),
            "a showing preview clears"
        );
        assert_eq!(pending_state.position_secs, 33.0, "a pending committed seek wins when the source is not ready");
    }

    #[test]
    fn a_disposed_engine_stops_the_scrobble_drive_between_requests() {
        assert!(scrobble_may_continue(false), "a live engine keeps its bounded retries");
        assert!(!scrobble_may_continue(true), "a disposed engine starts no new request");
    }

    #[test]
    fn previous_publishes_the_restored_position_only_when_nothing_else_does() {
        assert!(previous_must_publish_restored(true, false, false), "a cancelled preview publishes when stuck");
        assert!(!previous_must_publish_restored(false, false, false), "no preview means nothing to publish");
        assert!(!previous_must_publish_restored(true, true, false), "a track change already publishes");
        assert!(!previous_must_publish_restored(true, true, true), "a restart seek already publishes");
        assert!(!previous_must_publish_restored(true, false, true), "a restart seek already publishes when stuck");
    }

    #[test]
    fn finishing_at_the_queue_end_resets_the_track_playback_state() {
        let mut state = test_state();
        state.playing = true;
        state.position_secs = 99.0;
        state.current_stream_url = Some("https://example.invalid/stream".to_string());
        state.current_is_transcode = true;
        state.transcode_offset_secs = 60.0;
        state.pending_seek = Some(5.0);
        state.position_preview = true;
        state.playback_id = Some("pb-old".to_string());
        state.playback_seq = 7;
        MusicPlayerEngine::finish_queue_end_locked(&mut state);
        assert!(!state.playing, "playback stops at the queue end");
        assert_eq!(state.position_secs, 0.0);
        assert_eq!(state.current_stream_url, None, "the next play mints a fresh stream url");
        assert!(!state.current_is_transcode);
        assert_eq!(state.transcode_offset_secs, 0.0, "the transcode seek offset resets");
        assert_eq!(state.pending_seek, None);
        assert!(!state.position_preview);
        assert_eq!(state.playback_id, Some("pb-0-8-0".to_string()), "the playback id resets to a fresh attempt");
    }

    #[test]
    fn disposing_the_engine_state_stops_playback_and_drops_listeners() {
        let mut state = test_state();
        state.playing = true;
        state.pending_play = true;
        state.generation = 5;
        state.source_generation = 5;
        state.listeners.push((1, Callback::from(|_| {})));
        let intent = state.play_intents.begin();
        let stop_generation = state.stop_generation;
        MusicPlayerEngine::dispose_locked(&mut state);
        assert!(state.disposed, "async completions see the disposed flag");
        assert_eq!(state.generation, 6, "captured generations no longer match");
        assert_eq!(state.source_generation, 0);
        assert!(!state.playing);
        assert!(!state.pending_play);
        assert!(state.listeners.is_empty(), "subscribers drop with the engine");
        assert!(!state.play_intents.is_current(intent), "a captured play intent no longer matches after disposal");
        assert_eq!(
            state.stop_generation,
            stop_generation.wrapping_add(1),
            "a captured stop generation no longer matches after disposal"
        );
    }

    #[test]
    fn effective_position_adds_the_transcode_seek_offset() {
        assert_eq!(effective_position(12.5, 60.0), 72.5, "a transcoded stream reports time from the seek point");
        assert_eq!(effective_position(12.5, 0.0), 12.5, "a plain stream reports the track position");
        assert_eq!(effective_position(f64::NAN, 60.0), 60.0, "an unknown element time keeps the seek offset");
        assert_eq!(effective_position(-3.0, 60.0), 60.0, "a negative element time clamps to the offset");
        assert_eq!(effective_position(f64::INFINITY, 0.0), 0.0);
    }

    #[test]
    fn stream_duration_of_a_transcoded_stream_never_replaces_the_track_duration() {
        assert_eq!(accepted_stream_duration(true, 60.0), None, "the remaining-audio duration is rejected");
        assert_eq!(accepted_stream_duration(false, 120.0), Some(120.0));
        assert_eq!(accepted_stream_duration(false, f64::INFINITY), None);
        assert_eq!(accepted_stream_duration(false, f64::NAN), None);
        assert_eq!(accepted_stream_duration(false, 0.0), None);
        assert_eq!(accepted_stream_duration(false, -1.0), None);
    }

    #[test]
    fn admin_source_blocks_engine_writes() {
        assert!(source_allows_writes(&MusicSource::Me), "the user source may write queue, scrobble and star");
        assert!(
            !source_allows_writes(&MusicSource::AdminTarget("music".to_string())),
            "the admin source stays read-only"
        );
    }

    #[test]
    fn queue_limit_notices_count_up_and_wrap_past_zero() {
        assert_eq!(next_queue_limit_notice(0), 1);
        assert_eq!(next_queue_limit_notice(1), 2);
        assert_eq!(next_queue_limit_notice(41), 42);
        assert_eq!(next_queue_limit_notice(u64::MAX), 1, "a wrapped notice never reads as no notice");
    }

    #[test]
    fn transcode_offset_param_keeps_the_fraction_of_the_display_position() {
        assert_eq!(time_offset_param(1.9), "1.9");
        assert_eq!(time_offset_param(2.0), "2");
        assert_eq!(time_offset_param(0.0), "0");
        assert_eq!(time_offset_param(12.25), "12.25");
        assert_eq!(time_offset_param(12.3456), "12.346");
        assert_eq!(time_offset_param(-3.0), "0", "a negative offset clamps to the start");
        assert_eq!(time_offset_param(f64::NAN), "0");
    }

    #[test]
    fn media_errors_remint_once_then_stop_with_the_url_cleared() {
        assert_eq!(media_error_action(false, true), MediaErrorAction::Remint);
        assert_eq!(media_error_action(true, true), MediaErrorAction::Exhausted);
        assert_eq!(media_error_action(false, false), MediaErrorAction::Ignore);
        assert_eq!(media_error_action(true, false), MediaErrorAction::Ignore);
    }

    #[test]
    fn read_only_engines_never_run_queue_sync() {
        assert!(queue_sync_allowed(false, false, true));
        assert!(!queue_sync_allowed(true, false, true), "admin preview has no server queue versions");
        assert!(!queue_sync_allowed(false, true, true));
        assert!(!queue_sync_allowed(false, false, false), "live mode already blocks queue sync");
    }

    #[test]
    fn live_errors_stop_once_the_remint_is_spent() {
        assert_eq!(live_remint_decision(false, true), LiveRemintDecision::Remint);
        assert_eq!(live_remint_decision(true, true), LiveRemintDecision::Stop);
        assert_eq!(live_remint_decision(false, false), LiveRemintDecision::Ignore);
        assert_eq!(live_remint_decision(true, false), LiveRemintDecision::Ignore);

        let mut state = test_state();
        state.playing = true;
        state.pending_play = true;
        state.remint_used = true;
        state.current_stream_url = Some("https://example.invalid/dead".to_string());
        MusicPlayerEngine::exhaust_live_error_locked(&mut state);
        assert!(!state.playing);
        assert!(!state.pending_play);
        assert_eq!(state.current_stream_url, None);
        assert!(!state.remint_used, "the next explicit Play may mint a fresh URL");
    }

    #[test]
    fn live_replay_after_exhaust_mints_a_fresh_url_on_play() {
        let mut state = test_state();
        let station = MusicRadioStationDto {
            id: "radio::jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            now_playing: None,
            stream_url: "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=1".to_string(),
        };
        MusicPlayerEngine::enter_live_station_locked(&mut state, &station);
        state.remint_used = true;
        MusicPlayerEngine::exhaust_live_error_locked(&mut state);
        assert!(state.live.is_live());
        assert_eq!(state.current_stream_url, None);
        let (station_id, generation, stop_generation) =
            MusicPlayerEngine::begin_live_replay_locked(&mut state).expect("exhausted station replays on play");
        assert_eq!(station_id, "radio::jazz");
        assert!(
            !MusicPlayerEngine::apply_live_replay_locked(
                &mut state,
                &station_id,
                generation - 1,
                "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2",
                stop_generation
            ),
            "a stale replay generation applies nothing"
        );
        assert!(MusicPlayerEngine::apply_live_replay_locked(
            &mut state,
            &station_id,
            generation,
            "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2",
            stop_generation
        ));
        assert!(state.playing);
        assert_eq!(state.current_stream_url.as_deref(), Some("/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2"));
        assert!(!state.remint_used);
        assert!(MusicPlayerEngine::source_is_current(&state));
        assert_eq!(
            MusicPlayerEngine::begin_live_replay_locked(&mut state),
            None,
            "a station with a stream needs no replay"
        );
    }

    #[test]
    fn blocked_kick_drains_read_only_queue_edits_instead_of_accumulating() {
        assert!(blocked_kick_drains_edits(true, false));
        assert!(!blocked_kick_drains_edits(false, false), "live mode keeps edits for the next sync");
        assert!(!blocked_kick_drains_edits(true, true), "a disposed engine drops state with itself");
        assert!(!blocked_kick_drains_edits(false, true));
        let mut state = test_state();
        state.queue.play_next(MusicTrackDto {
            id: "t1".to_string(),
            title: "Title t1".to_string(),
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
        });
        assert!(state.queue.has_pending_edits());
        let drained = state.queue.drain_pending_edits();
        assert_eq!(drained.len(), 1);
        assert!(!state.queue.has_pending_edits());
    }

    #[test]
    fn seeks_during_a_pending_source_wait_for_the_new_generation() {
        assert_eq!(seek_destination(false, true, true, true), SeekDest::Direct);
        assert_eq!(seek_destination(true, true, true, true), SeekDest::TranscodeReload);
        assert_eq!(seek_destination(false, false, false, true), SeekDest::PendingStore);
        assert_eq!(seek_destination(true, true, false, true), SeekDest::PendingStore);
        assert_eq!(seek_destination(false, true, false, true), SeekDest::PendingStore);
        assert_eq!(seek_destination(true, false, true, true), SeekDest::Direct);
        assert_eq!(
            seek_destination(false, true, true, false),
            SeekDest::PendingStore,
            "a direct seek before the metadata waits for the metadata handler"
        );
        assert_eq!(
            seek_destination(false, false, true, false),
            SeekDest::PendingStore,
            "no stream yet and no metadata also waits"
        );
        assert_eq!(
            seek_destination(true, true, true, false),
            SeekDest::TranscodeReload,
            "a transcoded reload carries its seek in the URL and needs no metadata"
        );
        assert_eq!(
            seek_destination(true, false, true, false),
            SeekDest::PendingStore,
            "a transcoded seek without a stream waits like a direct one"
        );
        assert_eq!(effective_remint_seek(10.0, Some(30.0)), 30.0, "the latest seek wins over the saved one");
        assert_eq!(effective_remint_seek(10.0, None), 10.0);
    }

    #[test]
    fn queue_write_deadline_is_exact_and_releases_the_sender() {
        assert_eq!(QUEUE_PUT_TIMEOUT_MS, 10_000);
        assert_eq!(QUEUE_GET_TIMEOUT_MS, 10_000, "the restore GET shares the queue write deadline");
    }

    #[test]
    fn play_next_on_an_empty_queue_retires_older_intents() {
        assert!(play_next_begins_intent(true, true));
        assert!(!play_next_begins_intent(false, true), "inserting into a queue keeps older intents");
        assert!(!play_next_begins_intent(true, false), "a rejected insert retires nothing");
        assert!(!play_next_begins_intent(false, false));
    }

    #[test]
    fn refresh_after_ops_waits_for_sender_and_reader() {
        let idle = (false, true, false, false);
        assert_eq!(
            refresh_after_ops(idle.0, idle.1, idle.2, idle.3, Some(9), true, None),
            RefreshAfterOps::SourcePlay(9)
        );
        assert_eq!(refresh_after_ops(idle.0, idle.1, idle.2, idle.3, None, true, None), RefreshAfterOps::Refetch);
        assert_eq!(refresh_after_ops(idle.0, idle.1, idle.2, idle.3, None, false, None), RefreshAfterOps::None);
        assert_eq!(
            refresh_after_ops(true, idle.1, idle.2, idle.3, Some(9), true, None),
            RefreshAfterOps::None,
            "a busy sender keeps the refresh pending"
        );
        assert_eq!(
            refresh_after_ops(idle.0, false, idle.2, idle.3, Some(9), true, None),
            RefreshAfterOps::None,
            "queued edits keep the refresh pending"
        );
        assert_eq!(
            refresh_after_ops(idle.0, idle.1, true, idle.3, None, true, None),
            RefreshAfterOps::None,
            "unsent local edits keep the refresh pending"
        );
        assert_eq!(
            refresh_after_ops(idle.0, idle.1, idle.2, true, Some(9), true, None),
            RefreshAfterOps::None,
            "a running queue read keeps the refresh pending"
        );
    }

    #[test]
    fn live_station_playback_remint_and_stop_keep_source_generation_current() {
        let mut state = test_state();
        let station = MusicRadioStationDto {
            id: "radio::jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            now_playing: None,
            stream_url: "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=1".to_string(),
        };

        MusicPlayerEngine::enter_live_station_locked(&mut state, &station);
        assert_eq!(state.generation, 1);
        assert_eq!(state.source_generation, 1);
        assert!(MusicPlayerEngine::source_is_current(&state));

        let (id, remint_gen, was_playing, stop_generation) =
            MusicPlayerEngine::begin_live_remint_locked(&mut state).expect("remint allowed once");
        assert_eq!((id.as_str(), remint_gen, was_playing), ("radio::jazz", 2, true));
        assert_eq!(state.source_generation, 0);
        assert!(!MusicPlayerEngine::source_is_current(&state));

        assert!(MusicPlayerEngine::apply_live_remint_locked(
            &mut state,
            "radio::jazz",
            remint_gen,
            "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2",
            was_playing,
            stop_generation,
        ));
        assert_eq!(state.source_generation, 2);
        assert!(MusicPlayerEngine::source_is_current(&state));

        MusicPlayerEngine::stop_live_locked(&mut state);
        assert_eq!(state.source_generation, 0);
        assert!(!MusicPlayerEngine::source_is_current(&state));
        assert!(!state.playing);
        assert!(!state.live.is_live());
        assert_eq!(state.current_stream_url, None);
    }

    #[test]
    fn pausing_and_resuming_a_live_station_keeps_station_and_stream_url() {
        let mut state = test_state();
        let station = MusicRadioStationDto {
            id: "radio::jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            now_playing: None,
            stream_url: "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=1".to_string(),
        };
        MusicPlayerEngine::enter_live_station_locked(&mut state, &station);
        assert!(MusicPlayerEngine::pause_live_locked(&mut state));
        assert!(state.live.is_live(), "pausing live keeps the station loaded");
        assert!(!state.playing);
        assert_eq!(state.current_stream_url.as_deref(), Some("/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=1"));

        let resumed_gen = MusicPlayerEngine::resume_live_locked(&mut state).expect("paused live station resumes");
        assert_eq!(resumed_gen, state.generation);
        assert!(state.live.is_live());
        assert!(state.playing);
        assert!(state.pending_play);
    }

    #[test]
    fn live_resume_restarts_tick_interval() {
        let engine = MusicPlayerEngine::from_state(
            Rc::new(RefCell::new(test_state())),
            Rc::new(MusicService::for_test(MusicSource::Me)),
        );
        let station = MusicRadioStationDto {
            id: "radio::jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            now_playing: None,
            stream_url: "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=1".to_string(),
        };
        engine.play_station(station.clone());
        assert!(engine.state.borrow().tick_interval.is_some(), "play_station starts tick interval");
        engine.pause();
        assert!(engine.state.borrow().tick_interval.is_none(), "live pause stops tick interval");
        engine.play();
        assert!(engine.state.borrow().tick_interval.is_some(), "live resume must restart tick interval");
        engine.stop();
        assert!(engine.state.borrow().tick_interval.is_none(), "live stop stops tick interval");
        engine.play_station(station);
        assert!(engine.state.borrow().tick_interval.is_some(), "play_station after stop restarts tick interval");
    }

    #[test]
    fn a_source_refetch_loads_its_track_even_when_a_pause_suppresses_autoplay() {
        assert!(source_refetch_should_load(true, false), "a current intent loads and plays");
        assert!(source_refetch_should_load(true, true), "a paused intent still loads the accepted track");
        assert!(!source_refetch_should_load(false, false), "a retired intent never loads");
        assert!(!source_refetch_should_load(false, true));
        assert!(source_refetch_autoplay(true, false), "no pause means autoplay");
        assert!(!source_refetch_autoplay(true, true), "a pause passes autoplay=false to the load");
        assert_eq!(source_refetch_load(false), SourceRefetchLoad::AcceptedSource, "a confirming page plays the source");
        assert_eq!(
            source_refetch_load(true),
            SourceRefetchLoad::RecoveredQueue,
            "a structural rollback recovers the saved queue instead"
        );
    }

    #[test]
    fn only_a_recorded_scrobble_answer_counts_as_played() {
        let recorded = shared::model::MusicScrobbleResponseDto { recorded: true };
        let dropped = shared::model::MusicScrobbleResponseDto { recorded: false };
        assert!(scrobble_was_recorded(Some(&recorded)), "a recorded answer marks the play");
        assert!(!scrobble_was_recorded(Some(&dropped)), "a dropped answer never marks the play");
        assert!(!scrobble_was_recorded(None), "an answer without a body never marks the play");
    }

    #[test]
    fn a_dropped_scrobble_retries_only_within_its_bounded_budget() {
        assert!(scrobble_keeps_retry(0), "a first dropped submission stays retryable");
        assert!(scrobble_keeps_retry(1));
        assert!(scrobble_keeps_retry(MAX_SCROBBLE_SUBMISSIONS - 1));
        assert!(!scrobble_keeps_retry(MAX_SCROBBLE_SUBMISSIONS), "the budget spent drops the retry");
        assert_eq!(MAX_SCROBBLE_SUBMISSIONS, 3);
    }

    #[test]
    fn one_attempt_keeps_one_budget_across_tick_and_retry_drives() {
        let mut attempts = ScrobbleAttempts::new();
        assert!(attempts.mark_qualifying("track-a", Some("pb-a")), "the first qualifying mark arms the attempt");
        assert!(
            !attempts.mark_qualifying("track-a", Some("pb-a")),
            "a second tick for the same playback does not arm a second sender"
        );
        let due = attempts.take_due(0).expect("the armed attempt is due");
        assert_eq!(due.track_id, "track-a");
        assert_eq!(due.playback_id.as_deref(), Some("pb-a"));
        assert_eq!(due.submissions_made, 0);
        assert_eq!(attempts.take_due(0), None, "an in-flight attempt is not driven twice");
        attempts.settle(&due.key, 1, false, 100);
        assert_eq!(attempts.take_due(100), None, "a kept retry waits out its delay");
        let due = attempts.take_due(100 + SCROBBLE_RETRY_DELAY_MS).expect("the kept retry is due after its delay");
        assert_eq!(due.submissions_made, 1, "the retry carries the spent budget, not a fresh one");
        attempts.settle(&due.key, MAX_SCROBBLE_SUBMISSIONS, false, 200);
        assert!(attempts.is_terminal(Some("pb-a")), "the spent attempt stays terminal");
        assert!(
            !attempts.mark_qualifying("track-a", Some("pb-a")),
            "later ticks cannot start a fresh budget for the spent playback"
        );
        assert_eq!(attempts.take_due(200 + SCROBBLE_RETRY_DELAY_MS), None);
    }

    #[test]
    fn a_recorded_attempt_stays_terminal_and_other_playbacks_keep_their_retry() {
        let mut attempts = ScrobbleAttempts::new();
        assert!(attempts.mark_qualifying("track-a", Some("pb-a")));
        assert!(attempts.mark_qualifying("track-b", Some("pb-b")));
        let first = attempts.take_due(0).expect("the oldest attempt drives first");
        assert_eq!(first.track_id, "track-a");
        attempts.settle(&first.key, 1, true, 10);
        assert!(attempts.is_terminal(Some("pb-a")), "a recorded attempt is terminal");
        assert!(
            !attempts.mark_qualifying("track-a", Some("pb-a")),
            "resubmitting a recorded playback never arms again on this client"
        );
        let second = attempts.take_due(10).expect("the other playback keeps its own retry");
        assert_eq!(second.track_id, "track-b");
        assert_eq!(second.playback_id.as_deref(), Some("pb-b"));
        assert_eq!(second.submissions_made, 0, "the other playback budget is untouched");
    }

    #[test]
    fn scrobble_attempts_evict_oldest_terminal_first_at_the_bound() {
        let mut attempts = ScrobbleAttempts::new();
        for index in 0..MAX_SCROBBLE_ATTEMPTS {
            let id = format!("pb-{index}");
            assert!(attempts.mark_qualifying("track-x", Some(&id)));
            let due = attempts.take_due(0).expect("each fresh attempt is due");
            assert_eq!(due.key, id);
            attempts.settle(&due.key, 1, true, 0);
        }
        assert_eq!(attempts.len(), MAX_SCROBBLE_ATTEMPTS);
        assert!(attempts.mark_qualifying("track-new", Some("pb-new")));
        assert_eq!(attempts.len(), MAX_SCROBBLE_ATTEMPTS, "the bound holds");
        assert!(
            attempts.mark_qualifying("track-x", Some("pb-0")),
            "the oldest terminal attempt was evicted, so its id can arm again"
        );
        assert!(
            !attempts.mark_qualifying("track-x", Some(&format!("pb-{}", MAX_SCROBBLE_ATTEMPTS - 1))),
            "the newest terminal attempt is still retained"
        );
    }

    #[test]
    fn the_single_queue_writer_gates_both_directions() {
        assert!(queue_write_may_send(false, true, true), "an idle writer with a known version sends");
        assert!(queue_write_may_send(false, false, true));
        assert!(queue_write_may_send(false, false, false), "a content-only batch sends without a known version");
        assert!(!queue_write_may_send(false, true, false), "a current-writing batch waits for a known version");
        assert!(!queue_write_may_send(true, false, true), "a position save waits behind an in-flight batch");
        assert!(
            !queue_write_may_send(true, true, true),
            "a current-writing batch waits behind an in-flight position save"
        );
    }

    #[test]
    fn the_writer_starts_a_version_read_only_when_no_reader_runs() {
        assert!(queue_writer_read_needed(false, false, false, false), "a missing version and no reader starts one");
        assert!(!queue_writer_read_needed(true, false, false, false), "both known versions need no read");
        assert!(!queue_writer_read_needed(false, true, false, false), "a running window read is the reader");
        assert!(!queue_writer_read_needed(false, false, true, false), "a running restore read is the reader");
        assert!(!queue_writer_read_needed(false, false, false, true), "an armed retry read suppresses a second read");
    }

    #[test]
    fn a_due_save_without_versions_recovers_only_when_no_reader_runs() {
        assert!(
            due_save_requests_version_recovery(false, false, false, false),
            "one missing version slot, no reader: recover"
        );
        assert!(!due_save_requests_version_recovery(true, false, false, false), "both known versions need no recovery");
        assert!(!due_save_requests_version_recovery(false, true, false, false), "a running read is the reader");
        assert!(!due_save_requests_version_recovery(false, false, true, false), "a restore read is the reader");
        assert!(
            !due_save_requests_version_recovery(false, false, false, true),
            "an armed retry suppresses a second read"
        );
    }

    #[test]
    fn a_source_refetch_without_a_current_track_stops_playback() {
        assert!(source_refetch_stops_without_current(false), "no current track stops audio and tick");
        assert!(!source_refetch_stops_without_current(true), "a recovered current track loads instead of stopping");
        assert_eq!(source_refetch_load(false), SourceRefetchLoad::AcceptedSource);
        assert_eq!(source_refetch_load(true), SourceRefetchLoad::RecoveredQueue);
    }

    #[test]
    fn scrobble_requests_carry_an_exact_deadline() {
        assert_eq!(SCROBBLE_REQUEST_TIMEOUT_MS, 10_000);
        assert_eq!(SCROBBLE_RETRY_DELAY_MS, 1_000);
        assert_eq!(MAX_SCROBBLE_ATTEMPTS, 16);
    }

    #[test]
    fn evidence_age_is_measured_from_dispatch_not_arrival() {
        let dispatched = 10_000;
        let arrived = dispatched + PLAYBACK_EVIDENCE_TTL_MS - 1_000;
        let stamp = playback_evidence_stamp(dispatched, arrived);
        assert_eq!(stamp, dispatched, "the confirmation stamp is the dispatch instant");
        assert!(
            evidence_expired(Some(stamp), dispatched + PLAYBACK_EVIDENCE_TTL_MS),
            "evidence confirmed by a slow answer still expires on the server schedule"
        );
        assert!(!evidence_expired(Some(stamp), arrived), "the stamp is fresh at arrival");
    }

    #[test]
    fn repeated_structural_rollbacks_reconcile_around_current_instead_of_replaying_the_scroll() {
        assert_eq!(
            queue_read_action(3, 3, false, 4, Some(5), 0),
            QueueReadAction::Defer,
            "a first older-revision page defers like a delayed answer"
        );
        assert_eq!(
            queue_read_action(3, 3, false, 4, Some(5), 1),
            QueueReadAction::Reconcile,
            "a repeated older-revision page reconciles around the current entry"
        );
        assert_eq!(
            queue_read_action(3, 3, false, 4, Some(5), 2),
            QueueReadAction::Reconcile,
            "the structural path stays bounded past the retry budget"
        );
        assert_eq!(
            queue_read_action(3, 4, false, 4, Some(5), 9),
            QueueReadAction::Defer,
            "a local edit during the read still defers and never reconciles over it"
        );
        assert_eq!(
            queue_read_action(3, 3, true, 4, Some(5), 9),
            QueueReadAction::Defer,
            "pending ops still defer an older-revision page"
        );
        assert_eq!(queue_read_action(3, 3, false, 5, Some(5), 9), QueueReadAction::Apply);
        assert_eq!(MAX_STRUCTURAL_ROLLBACK_RETRIES, 1);
        assert!(structural_defer(3, 3, false, 4, Some(5)), "only the older revision counts as structural");
        assert!(!structural_defer(3, 4, false, 4, Some(5)), "an edit-raced defer is not structural");
        assert!(!structural_defer(3, 3, true, 4, Some(5)), "an ops-raced defer is not structural");
        assert!(!structural_defer(3, 3, false, 5, Some(5)), "a current-revision page is not structural");
        assert!(!structural_defer(3, 3, false, 4, None), "an unknown revision is not structural");
    }

    #[test]
    fn a_version_fill_predates_conflict_recovery_never_lands() {
        assert!(version_fill_allowed(4, 4), "a fill from the current generation supplies a missing version");
        assert!(
            !version_fill_allowed(4, 5),
            "a fill captured before conflict recovery cleared the versions is dropped"
        );
        assert!(!version_fill_allowed(5, 4), "a fill from another generation never lands either");
    }

    #[test]
    fn a_position_acknowledgment_from_before_a_version_reset_never_applies() {
        assert!(position_ack_applies(4, 4), "same generation applies");
        assert!(!position_ack_applies(4, 5), "sent before a reset, the answer is stale");
        assert!(!position_ack_applies(5, 4), "a newer capture never matches an older holder");
    }

    #[test]
    fn queue_reads_defer_across_a_local_edit_or_a_stale_revision() {
        assert_eq!(queue_read_action(3, 3, false, 5, Some(5), 0), QueueReadAction::Apply);
        assert_eq!(
            queue_read_action(3, 4, false, 5, Some(5), 0),
            QueueReadAction::Defer,
            "an edit during the read defers it"
        );
        assert_eq!(queue_read_action(3, 3, true, 5, Some(5), 0), QueueReadAction::Defer, "pending ops defer the read");
        assert_eq!(
            queue_read_action(3, 3, false, 4, Some(5), 0),
            QueueReadAction::Defer,
            "a page captured before an acknowledged revision defers"
        );
        assert_eq!(
            queue_read_action(3, 3, false, 6, Some(5), 0),
            QueueReadAction::Apply,
            "a newer page from another client applies"
        );
        assert_eq!(queue_read_action(0, 0, false, 1, None, 0), QueueReadAction::Apply);
    }

    #[test]
    fn a_rejected_merge_reconciles_once_instead_of_prefetching_the_same_page() {
        assert_eq!(merge_outcome_action(true, 5, Some(5)), MergeOutcome::Merged);
        assert_eq!(merge_outcome_action(true, 9, Some(5)), MergeOutcome::Merged);
        assert_eq!(
            merge_outcome_action(false, 9, Some(5)),
            MergeOutcome::Reconcile,
            "a newer revision reconciles around the current entry"
        );
        assert_eq!(
            merge_outcome_action(false, 5, Some(5)),
            MergeOutcome::Dropped,
            "a disjoint page of the known revision drops without a refetch loop"
        );
        assert_eq!(merge_outcome_action(false, 5, None), MergeOutcome::Reconcile);
    }

    #[test]
    fn deferred_reads_rerun_only_when_the_sender_drains() {
        let idle = (false, true, false, false);
        assert_eq!(
            refresh_after_ops(idle.0, idle.1, idle.2, idle.3, None, false, Some(DeferredQueueRead::Read)),
            RefreshAfterOps::DeferredRead
        );
        assert_eq!(
            refresh_after_ops(idle.0, idle.1, idle.2, idle.3, None, false, Some(DeferredQueueRead::SourcePlay(9))),
            RefreshAfterOps::DeferredSourcePlay(9)
        );
        assert_eq!(
            refresh_after_ops(true, idle.1, idle.2, idle.3, None, false, Some(DeferredQueueRead::Read)),
            RefreshAfterOps::None,
            "a busy sender keeps the deferred read pending"
        );
        assert_eq!(
            refresh_after_ops(idle.0, idle.1, idle.2, idle.3, Some(9), false, Some(DeferredQueueRead::SourcePlay(4))),
            RefreshAfterOps::SourcePlay(9),
            "an acknowledged source play keeps priority"
        );
    }

    #[test]
    fn a_scrobble_registers_before_it_submits_until_the_attempt_is_confirmed() {
        let fresh = Some(10_000);
        assert!(
            scrobble_needs_registration(None, fresh, false, 11_000, Some("pb-1")),
            "an unconfirmed attempt registers first"
        );
        assert!(
            !scrobble_needs_registration(Some("pb-1"), fresh, false, 11_000, Some("pb-1")),
            "a confirmed fresh attempt submits at once"
        );
        assert!(
            scrobble_needs_registration(Some("pb-1"), fresh, true, 11_000, Some("pb-1")),
            "a stale confirmation refreshes first"
        );
        assert!(
            scrobble_needs_registration(Some("pb-0"), fresh, false, 11_000, Some("pb-1")),
            "another attempt does not confirm"
        );
        assert!(!scrobble_needs_registration(None, fresh, true, 11_000, None), "no attempt, no registration");
        assert!(!scrobble_needs_registration(None, fresh, true, 11_000, Some("")), "an empty attempt never registers");
        assert!(
            scrobble_needs_registration(Some("pb-1"), fresh, false, 10_000 + PLAYBACK_EVIDENCE_TTL_MS, Some("pb-1")),
            "continuous playback past the evidence window refreshes too"
        );
        assert!(
            !scrobble_needs_registration(
                Some("pb-1"),
                fresh,
                false,
                10_000 + PLAYBACK_EVIDENCE_TTL_MS - 1,
                Some("pb-1")
            ),
            "one millisecond inside the window still submits at once"
        );
        assert!(
            scrobble_needs_registration(Some("pb-1"), None, false, 11_000, Some("pb-1")),
            "a confirmation without a timestamp counts as expired"
        );
    }

    #[test]
    fn playback_evidence_expires_at_the_server_window() {
        assert!(!evidence_expired(Some(5_000), 5_000), "the confirmation instant is fresh");
        assert!(!evidence_expired(Some(5_000), 5_000 + PLAYBACK_EVIDENCE_TTL_MS - 1));
        assert!(evidence_expired(Some(5_000), 5_000 + PLAYBACK_EVIDENCE_TTL_MS), "the window edge expires");
        assert!(evidence_expired(None, 5_000), "no confirmation time is expired");
        assert!(!evidence_expired(Some(9_000), 5_000), "a clock step backwards stays fresh");
        assert_eq!(PLAYBACK_EVIDENCE_TTL_MS, 60_000, "the client window matches the shortest server attempt window");
    }

    #[test]
    fn an_exhausted_deferred_scroll_still_drains_the_owed_refresh() {
        assert_eq!(
            deferred_scroll_outcome(QueueBrowse::Down, 0, 100, 250, false),
            DeferredScrollOutcome::Load(100),
            "a downward scroll with a next page loads it"
        );
        assert_eq!(
            deferred_scroll_outcome(QueueBrowse::Down, 100, 100, 200, true),
            DeferredScrollOutcome::Refetch,
            "clear upcoming can strand the scroll but never the refresh"
        );
        assert_eq!(deferred_scroll_outcome(QueueBrowse::Down, 100, 100, 200, false), DeferredScrollOutcome::Drop);
        assert_eq!(
            deferred_scroll_outcome(QueueBrowse::Up, 0, 100, 500, true),
            DeferredScrollOutcome::Refetch,
            "the head edge drains the refresh as well"
        );
        assert_eq!(deferred_scroll_outcome(QueueBrowse::Up, 250, 100, 500, false), DeferredScrollOutcome::Load(150));
        assert_eq!(deferred_scroll_outcome(QueueBrowse::Plain, 0, 100, 500, true), DeferredScrollOutcome::Refetch);
    }

    #[test]
    fn a_local_selection_survives_a_reconcile_only_when_it_changed_during_the_read() {
        assert!(should_preserve_selection(Some(5), Some(7)), "a click during the read wins over the server current");
        assert!(!should_preserve_selection(Some(5), Some(5)), "an untouched selection adopts the server current");
        assert!(should_preserve_selection(None, Some(7)), "a first selection during the read wins");
        assert!(!should_preserve_selection(Some(5), None), "a cleared selection adopts the server current");
        assert!(!should_preserve_selection(None, None));
    }

    #[test]
    fn reconciliation_honors_the_latest_play_intent() {
        assert!(!reconciled_autoplay(true, false), "pausing during the read keeps the reload paused");
        assert!(reconciled_autoplay(false, true), "playing during the read starts the reload");
        assert!(reconciled_autoplay(true, true));
        assert!(!reconciled_autoplay(false, false));
        assert!(source_refetch_autoplay(true, false), "a current source intent autoplays");
        assert!(!source_refetch_autoplay(true, true), "a pause during the source read stops the autoplay");
        assert!(!source_refetch_autoplay(false, false), "a retired intent never autoplays");
    }

    #[test]
    fn paused_metadata_publishes_only_when_the_duration_or_seek_changes() {
        assert!(metadata_publish_needed(0.0, 180.0, false), "learning the duration wakes the seek control");
        assert!(!metadata_publish_needed(180.0, 180.0, false), "routine metadata stays silent");
        assert!(metadata_publish_needed(180.0, 190.0, false), "a changed duration publishes");
        assert!(metadata_publish_needed(180.0, 180.0, true), "an applied pending seek publishes");
        assert!(!metadata_publish_needed(0.0, 0.0, false));
        assert!(tick_wanted(true, false, false), "playing ticks");
        assert!(tick_wanted(false, true, false), "a pending play ticks until the element starts");
        assert!(tick_wanted(false, false, true), "a seek preview ticks");
        assert!(!tick_wanted(false, false, false), "paused and idle never tick");
    }

    #[test]
    fn only_a_now_playing_answer_with_the_sent_attempt_confirms_registration() {
        let dto =
            |playback_id: Option<&str>| MusicNowPlayingResponseDto { playback_id: playback_id.map(str::to_string) };
        assert!(playback_registration_confirmed(Some(&dto(Some("pb-1"))), Some("pb-1")));
        assert!(playback_registration_confirmed(Some(&dto(Some("pb-9"))), None), "a minted answer confirms");
        assert!(!playback_registration_confirmed(Some(&dto(None)), Some("pb-1")), "a dropped report confirms nothing");
        assert!(
            !playback_registration_confirmed(Some(&dto(Some(""))), Some("pb-1")),
            "an empty answer confirms nothing"
        );
        assert!(
            !playback_registration_confirmed(Some(&dto(Some("pb-2"))), Some("pb-1")),
            "another attempt does not confirm"
        );
        assert!(!playback_registration_confirmed(None, Some("pb-1")), "no answer confirms nothing");
    }

    #[test]
    fn a_confirmed_answer_adopts_the_server_attempt_id() {
        let dto =
            |playback_id: Option<&str>| MusicNowPlayingResponseDto { playback_id: playback_id.map(str::to_string) };
        assert_eq!(
            adopted_playback_id(Some(&dto(Some("pb-1"))), Some("pb-1")),
            Some("pb-1".to_string()),
            "the sent attempt confirms itself"
        );
        assert_eq!(
            adopted_playback_id(Some(&dto(Some("pb-9"))), None),
            Some("pb-9".to_string()),
            "an unnamed registration adopts the server-minted id"
        );
        assert_eq!(adopted_playback_id(Some(&dto(None)), Some("pb-1")), None, "a dropped report binds nothing");
        assert_eq!(adopted_playback_id(Some(&dto(Some("pb-2"))), Some("pb-1")), None, "another attempt binds nothing");
        assert_eq!(adopted_playback_id(None, Some("pb-1")), None);
    }

    #[test]
    fn mint_if_missing_names_an_empty_slot_once() {
        let mut slot: Option<String> = None;
        let mut sequence = 0u64;
        let minted = mint_if_missing(&mut slot, &mut sequence, |seq| format!("pb-test-{seq}"));
        assert_eq!(minted, "pb-test-1");
        assert_eq!(sequence, 1, "the first mint spends one sequence");
        assert_eq!(slot.as_deref(), Some("pb-test-1"), "the slot holds the minted id");
        let again = mint_if_missing(&mut slot, &mut sequence, |seq| format!("pb-test-{seq}"));
        assert_eq!(again, minted, "a named slot keeps its attempt");
        assert_eq!(sequence, 1, "a named slot spends no sequence");
    }

    #[test]
    fn an_unnamed_attempt_takes_a_minted_or_returned_name_once() {
        let mut attempts = ScrobbleAttempts::new();
        assert!(attempts.mark_qualifying("track-a", None), "the unnamed play qualifies");
        assert!(attempts.set_playback_id("", "pb-minted"), "the drive mint names the attempt");
        assert!(attempts.set_playback_id("", "pb-minted"), "the same name sets again");
        assert!(!attempts.set_playback_id("", "pb-other"), "a different mint never renames it");
        assert!(!attempts.set_playback_id("", ""), "an empty name sets nothing");
        assert!(!attempts.set_playback_id("missing", "pb-x"), "an unknown attempt stays unknown");
        let due = attempts.take_due(0).expect("the named attempt drives");
        assert_eq!(due.playback_id.as_deref(), Some("pb-minted"), "the drive sends the minted id");
        assert!(attempts.replace_playback_id("", "pb-returned"), "a returned server id replaces the name");
        assert!(!attempts.replace_playback_id("missing", "pb-x"));
        attempts.settle("", 1, false, 0);
        let retry = attempts.take_due(SCROBBLE_RETRY_DELAY_MS).expect("the kept retry drives again");
        assert_eq!(retry.playback_id.as_deref(), Some("pb-returned"), "the retry sends the returned id");
    }

    #[test]
    fn the_current_track_id_reads_out_of_the_borrowed_queue() {
        fn track(id: &str) -> MusicTrackDto {
            MusicTrackDto {
                id: id.to_string(),
                title: format!("Title {id}"),
                artist: None,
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
        let page = MusicQueuePageDto {
            revision: 1,
            total: 2,
            current_entry_id: Some(2),
            current_index: None,
            position_ms: 0,
            offset: 0,
            limit: 100,
            entries: vec![
                shared::model::MusicQueueEntryDto { entry_id: 1, track: track("t1") },
                shared::model::MusicQueueEntryDto { entry_id: 2, track: track("t2") },
            ],
            position_version: 0,
        };
        let queue = MusicQueue::restore_window(&page);
        assert_eq!(
            MusicPlayerEngine::current_track_id_of(&queue),
            Some("t2".to_string()),
            "the id leaves the borrowed queue as an owned value"
        );
        assert_eq!(
            MusicPlayerEngine::current_track_id_of(&MusicQueue::new()),
            None,
            "an empty queue has no current id"
        );
    }

    #[test]
    fn an_older_page_reconciles_once_then_recovers_instead_of_looping() {
        assert_eq!(
            older_page_action(0),
            OlderPageAction::RetryOnce,
            "a first older page may be a delayed answer and earns one fresh read"
        );
        assert_eq!(
            older_page_action(1),
            OlderPageAction::Recover,
            "a second older page recovers to the server page instead of looping"
        );
        assert_eq!(older_page_action(2), OlderPageAction::Recover);
        assert_eq!(older_page_action(u8::MAX), OlderPageAction::Recover);
        assert_eq!(MAX_OLDER_PAGE_RETRIES, 1);
    }

    #[test]
    fn explicit_play_publishes_now_playing_on_both_load_paths() {
        assert_eq!(
            explicit_play_now_playing_action(false),
            ExplicitPlayNowPlaying::Direct,
            "resuming a loaded stream publishes now playing directly"
        );
        assert_eq!(
            explicit_play_now_playing_action(true),
            ExplicitPlayNowPlaying::ViaLoad,
            "an unloaded stream publishes when its load lands playing"
        );
    }

    #[test]
    fn failed_page_read_releases_the_pending_advance() {
        let pending = Some((PendingAdvance::Next, 1));
        assert_eq!(settle_pending_advance(pending, true), pending, "a landed page keeps the move");
        assert_eq!(settle_pending_advance(pending, false), None, "a failed read releases the move");
        assert_eq!(settle_pending_advance(None, true), None);
        assert_eq!(settle_pending_advance(None, false), None);
    }

    #[test]
    fn position_events_fire_once_per_displayed_second_while_playing() {
        assert_eq!(position_emit_second(0.0), 0);
        assert_eq!(position_emit_second(0.9), 0);
        assert_eq!(position_emit_second(1.0), 1);
        assert_eq!(position_emit_second(61.7), 61);
        assert_eq!(position_emit_second(-5.0), 0);
        assert_eq!(position_emit_second(f64::NAN), 0);
        assert_eq!(position_emit_second(f64::INFINITY), 0);
        assert!(should_emit_position(true, false, None, 0.0), "the first tick emits");
        assert!(should_emit_position(true, false, Some(0), 1.2), "a new second emits");
        assert!(!should_emit_position(true, false, Some(1), 1.9), "the same second stays quiet");
        assert!(!should_emit_position(false, false, None, 1.2), "paused ticks never emit");
        assert!(!should_emit_position(true, true, None, 1.2), "a preview never emits from the tick");
        assert!(!should_emit_position(false, true, Some(0), 9.0));
    }

    #[test]
    fn a_reconciled_selection_changes_only_when_the_entry_moves() {
        assert!(!selection_changed(Some(5), Some(5), Some("t5"), Some("t5")), "the same entry stays");
        assert!(
            selection_changed(Some(5), Some(5), Some("t5"), Some("t6")),
            "the same entry with another track reloads"
        );
        assert!(selection_changed(Some(5), Some(6), Some("t5"), Some("t6")), "another entry reloads");
        assert!(
            selection_changed(Some(5), Some(6), Some("t"), Some("t")),
            "the same track at another entry still reloads"
        );
        assert!(!selection_changed(None, None, Some("a"), Some("a")), "an unacknowledged row compares by track");
        assert!(selection_changed(None, Some(6), Some("a"), Some("b")), "an acknowledged other entry reloads");
        assert!(!selection_changed(None, None, None, None), "no selection on either side stays");
        assert!(!selection_changed(Some(5), Some(5), None, None));
    }

    #[test]
    fn a_deferred_scroll_resumes_at_a_fresh_offset_in_its_direction() {
        assert_eq!(deferred_scroll_offset(QueueBrowse::Down, 0, 100, 250), Some(100));
        assert_eq!(deferred_scroll_offset(QueueBrowse::Down, 100, 100, 200), None, "the tail has no next page");
        assert_eq!(deferred_scroll_offset(QueueBrowse::Up, 250, 100, 500), Some(150));
        assert_eq!(deferred_scroll_offset(QueueBrowse::Up, 50, 100, 500), Some(0));
        assert_eq!(deferred_scroll_offset(QueueBrowse::Up, 0, 100, 500), None, "the head has no previous page");
        assert_eq!(deferred_scroll_offset(QueueBrowse::Plain, 0, 100, 500), None);
        let idle = (false, true, false, false);
        assert_eq!(
            refresh_after_ops(
                idle.0,
                idle.1,
                idle.2,
                idle.3,
                None,
                false,
                Some(DeferredQueueRead::Scroll(QueueBrowse::Down))
            ),
            RefreshAfterOps::DeferredScroll(QueueBrowse::Down),
            "a deferred scroll reruns as a scroll, not around the current entry"
        );
        assert_eq!(
            refresh_after_ops(
                true,
                idle.1,
                idle.2,
                idle.3,
                None,
                false,
                Some(DeferredQueueRead::Scroll(QueueBrowse::Up))
            ),
            RefreshAfterOps::None,
            "a busy sender keeps the deferred scroll pending"
        );
    }

    fn jazz_station() -> MusicRadioStationDto {
        MusicRadioStationDto {
            id: "radio::jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            now_playing: None,
            stream_url: "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=1".to_string(),
        }
    }

    #[test]
    fn live_replay_completion_after_pause_does_not_restart_playback() {
        let mut state = test_state();
        MusicPlayerEngine::enter_live_station_locked(&mut state, &jazz_station());
        MusicPlayerEngine::exhaust_live_error_locked(&mut state);
        let (station_id, generation, stop_generation) =
            MusicPlayerEngine::begin_live_replay_locked(&mut state).expect("exhausted station replays on play");
        assert!(MusicPlayerEngine::pause_live_locked(&mut state));
        assert!(
            !MusicPlayerEngine::apply_live_replay_locked(
                &mut state,
                &station_id,
                generation,
                "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2",
                stop_generation
            ),
            "a replay that finishes after Pause applies nothing"
        );
        assert!(!state.playing);
        assert!(!state.pending_play);
        assert_eq!(state.current_stream_url, None);
    }

    #[test]
    fn live_remint_completion_after_pause_stays_paused() {
        let mut state = test_state();
        MusicPlayerEngine::enter_live_station_locked(&mut state, &jazz_station());
        let (station_id, generation, was_playing, stop_generation) =
            MusicPlayerEngine::begin_live_remint_locked(&mut state).expect("remint allowed once");
        assert!(was_playing);
        assert!(MusicPlayerEngine::pause_live_locked(&mut state));
        let applied = MusicPlayerEngine::apply_live_remint_locked(
            &mut state,
            &station_id,
            generation,
            "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2",
            was_playing,
            stop_generation,
        );
        assert!(!applied, "a remint that finishes after Pause installs no stream");
        assert!(!state.playing);
        assert!(!state.pending_play, "the paused station stays paused");
        assert_eq!(state.current_stream_url, None, "the failed source is cleared, not left to resume");
        assert!(!state.remint_used, "the next Play may remint again");
        assert!(
            MusicPlayerEngine::begin_live_replay_locked(&mut state).is_some(),
            "the next Play replays instead of resuming the failed URL"
        );
    }

    #[test]
    fn stopping_the_audio_clears_the_radio_stream_marker() {
        let mut state = test_state();
        state.current_stream_url = Some("https://example.invalid/radio".to_string());
        state.source_generation = 7;
        MusicPlayerEngine::stop_current_audio_locked(&mut state);
        assert_eq!(state.current_stream_url, None, "no stale radio URL survives the stop");
        assert_eq!(state.source_generation, 0);
    }

    #[test]
    fn failed_remint_settles_after_a_pause_and_resume_cycle() {
        let engine = MusicPlayerEngine::from_state(
            Rc::new(RefCell::new(test_state())),
            Rc::new(MusicService::for_test(MusicSource::Me)),
        );
        let (station_id, generation, stop_generation) = {
            let mut state = engine.state.borrow_mut();
            MusicPlayerEngine::enter_live_station_locked(&mut state, &jazz_station());
            let (station_id, generation, _was_playing, stop_generation) =
                MusicPlayerEngine::begin_live_remint_locked(&mut state).expect("remint allowed once");
            assert!(MusicPlayerEngine::pause_live_locked(&mut state));
            assert!(MusicPlayerEngine::resume_live_locked(&mut state).is_some(), "resume during the remint");
            assert!(state.playing, "the resumed press reads as playing until the fetch settles");
            (station_id, generation, stop_generation)
        };
        engine.stop_live_after_failed_remint(&station_id, generation, stop_generation);
        let state = engine.state.borrow();
        assert!(!state.playing, "the failed request settles instead of staying playing");
        assert_eq!(state.current_stream_url, None, "the failed URL is cleared");
        assert!(!state.remint_used);
        assert_eq!(state.source_generation, 0);
    }

    #[test]
    fn live_remint_completion_after_pause_and_resume_adopts_the_stream() {
        let mut state = test_state();
        MusicPlayerEngine::enter_live_station_locked(&mut state, &jazz_station());
        let (station_id, generation, was_playing, stop_generation) =
            MusicPlayerEngine::begin_live_remint_locked(&mut state).expect("remint allowed once");
        assert!(MusicPlayerEngine::pause_live_locked(&mut state));
        assert!(MusicPlayerEngine::resume_live_locked(&mut state).is_some(), "resume restarts the loaded station");
        assert!(MusicPlayerEngine::apply_live_remint_locked(
            &mut state,
            &station_id,
            generation,
            "/api/v1/music/radio/radio%3A%3Ajazz?s=a&token=2",
            was_playing,
            stop_generation,
        ));
        assert!(state.pending_play, "the resumed station plays the fresh stream");
    }

    #[test]
    fn entering_live_station_retires_pending_source_edits() {
        let mut state = test_state();
        let source = MusicQueueSourceDto {
            source: "album".to_string(),
            id: "alb-1".to_string(),
            start_index: None,
            shuffle_seed: None,
        };
        state.queue.push_edit(PendingEdit::PlaySource { source: source.clone(), intent: 1 });
        state.queue.push_edit(PendingEdit::AppendSource { source });
        state.queue.push_edit(PendingEdit::Append { local_keys: vec![7], track_ids: vec!["t1".to_string()] });
        MusicPlayerEngine::enter_live_station_locked(&mut state, &jazz_station());
        let remaining = state.queue.drain_pending_edits();
        assert_eq!(remaining.len(), 1, "only the plain append edit survives live entry: {remaining:?}");
        assert!(matches!(remaining[0], PendingEdit::Append { .. }), "source edits retire on live entry");
    }

    #[test]
    fn periodic_position_save_never_fires_while_live() {
        let due = POSITION_SAVE_INTERVAL_SECS + 5.0;
        assert!(periodic_position_due(true, false, false, true, due, 0.0), "a playing track saves on the interval");
        assert!(!periodic_position_due(true, false, true, true, due, 0.0), "the radio stream position never saves");
        assert!(!periodic_position_due(false, false, false, true, due, 0.0));
        assert!(!periodic_position_due(true, false, false, false, due, 0.0));
        assert!(!periodic_position_due(true, false, false, true, 1.0, 0.0));
    }
}
