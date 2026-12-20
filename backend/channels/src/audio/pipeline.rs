//! ffmpeg audio pipeline: per-track decoders, one station encoder.
//!
//! [`AudioPipeline`] implements [`Pipeline`] for one station. Each start
//! spawns one long-lived encoder ffmpeg and a feeder task. The feeder
//! spawns one short-lived decoder ffmpeg per track, paces its PCM into
//! the encoder stdin by sample count, and writes silence whenever a
//! decoder stalls, ends early, or its file is missing. A reader task
//! owns the encoder stdout, splits encoded frames, and stamps fan-out
//! chunks with the track title at the first frame carrying that track.

use crate::{
    audio::{
        frames::{pop_frame, title_for_range, FrameKind, Pacer},
        icy::{cap_title, MAX_TITLE_BYTES},
    },
    collection::CollectionResolver,
    fanout::RingFanout,
    limits::{TranscodeLimiter, TranscodePermit},
    playout::Playout,
    process_util::{log_stderr_tail, shared_vec, spawn_stderr_drain, SessionCore, SharedVec},
    supervisor::{Pipeline, PipelineError},
};
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
    time::Instant,
};

/// PCM format between decoder, feeder, and encoder.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channel count of the PCM bus.
pub const CHANNELS: u16 = 2;
/// Bytes per PCM sample frame (s16le times channels).
const BYTES_PER_SAMPLE: usize = 2 * CHANNELS as usize;
/// Feeder quantum: 20 ms of PCM per paced write.
const SILENCE_CHUNK_SAMPLES: usize = 960;
const PCM_CHUNK_SAMPLES: u64 = SILENCE_CHUNK_SAMPLES as u64;
/// Read size for decoder and encoder stdout.
const READ_BUF: usize = 8192;
/// Encoder output format of one station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    Mp3,
    Aac,
}

impl CodecKind {
    pub fn frame_kind(self) -> FrameKind {
        match self {
            Self::Mp3 => FrameKind::Mp3,
            Self::Aac => FrameKind::Aac,
        }
    }

    fn encoder_name(self) -> &'static str {
        match self {
            Self::Mp3 => "libmp3lame",
            Self::Aac => "aac",
        }
    }

    fn container(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Aac => "adts",
        }
    }
}

/// Station audio settings. `ffmpeg_path` defaults to a plain `ffmpeg`
/// PATH lookup, matching how the core crate spawns its probing and
/// transcode children; hosts pass a resolved path when one is known.
#[derive(Debug, Clone)]
pub struct AudioSettings {
    pub ffmpeg_path: PathBuf,
    pub codec: CodecKind,
    pub bitrate_kbps: u32,
    /// How far ahead of real time the feeder may run.
    pub lead: Duration,
    /// No PCM byte within this window counts as a decoder stall.
    pub stall_timeout: Duration,
    /// Wait for a transcode permit before the start fails.
    pub acquire_timeout: Duration,
    /// Fan-out chunks retained for joining listeners.
    pub fanout_capacity: usize,
    /// Grace for feeder and reader tasks to end after a stop signal
    /// before they are aborted.
    pub stop_timeout: Duration,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            ffmpeg_path: PathBuf::from("ffmpeg"),
            codec: CodecKind::Mp3,
            bitrate_kbps: 192,
            lead: Duration::from_secs(2),
            stall_timeout: Duration::from_secs(5),
            acquire_timeout: Duration::from_secs(5),
            fanout_capacity: 1024,
            stop_timeout: Duration::from_secs(5),
        }
    }
}

/// One playable file behind a candidate id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub path: PathBuf,
    /// Display title stamped on fan-out chunks, usually `Artist - Title`.
    pub title: String,
    pub duration_ms: u64,
}

impl TrackInfo {
    pub fn new(path: impl Into<PathBuf>, title: impl Into<String>, duration_ms: u64) -> Self {
        Self { path: path.into(), title: title.into(), duration_ms }
    }
}

/// Resolves candidate ids to playable files. Hosts implement this over
/// their library; tests and fixed catalogs use [`StaticTrackSource`].
pub trait TrackSource: Send + Sync {
    fn track(&self, candidate_id: &str) -> Option<TrackInfo>;
}

/// Track source over a fixed candidate map.
#[derive(Debug, Clone, Default)]
pub struct StaticTrackSource {
    tracks: HashMap<String, TrackInfo>,
}

impl StaticTrackSource {
    pub fn new(entries: Vec<(impl Into<String>, TrackInfo)>) -> Self {
        Self { tracks: entries.into_iter().map(|(id, info)| (id.into(), info)).collect() }
    }
}

impl TrackSource for StaticTrackSource {
    fn track(&self, candidate_id: &str) -> Option<TrackInfo> { self.tracks.get(candidate_id).cloned() }
}

/// Joins artist and title into the `Artist - Title` display form,
/// trimming whitespace and dropping an empty side. The result is
/// capped at the ICY title bound, so an oversized tag cannot make
/// every fan-out ring chunk carry a copy of it.
pub fn format_track_title(artist: &str, title: &str) -> String {
    let artist = artist.trim();
    let title = title.trim();
    let joined = match (artist.is_empty(), title.is_empty()) {
        (false, false) => format!("{artist} - {title}"),
        (false, true) => artist.to_string(),
        (true, _) => title.to_string(),
    };
    cap_title(&joined, MAX_TITLE_BYTES).to_string()
}

/// Decoder arguments for one track: fast seek to the offset, then raw
/// PCM s16le at 48 kHz stereo on stdout. A zero offset adds no `-ss`.
/// The path stays an `OsString` so non-UTF-8 Unix file names reach
/// ffmpeg byte for byte instead of a lossy substitution.
pub fn decoder_args(path: &Path, offset_ms: u64) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    if offset_ms > 0 {
        args.push("-ss".into());
        args.push(format!("{}.{:03}", offset_ms / 1000, offset_ms % 1000).into());
    }
    args.push("-i".into());
    args.push(path.as_os_str().to_owned());
    args.extend(["-vn", "-f", "s16le", "-ac", "2", "-ar", "48000", "pipe:1"].iter().map(OsString::from));
    args
}

/// Encoder arguments for one station: PCM s16le 48 kHz stereo on stdin,
/// CBR MP3 (libmp3lame) or AAC ADTS on stdout, packets flushed at once.
pub fn encoder_args(settings: &AudioSettings) -> Vec<OsString> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "s16le".into(),
        "-ar".into(),
        SAMPLE_RATE.to_string(),
        "-ac".into(),
        CHANNELS.to_string(),
        "-i".into(),
        "pipe:0".into(),
        "-c:a".into(),
        settings.codec.encoder_name().into(),
        "-b:a".into(),
        format!("{}k", settings.bitrate_kbps),
        "-ar".into(),
        SAMPLE_RATE.to_string(),
        "-flush_packets".into(),
        "1".into(),
    ];
    if settings.codec == CodecKind::Mp3 {
        // Suppress ID3v2/ID3v1 tags so stdout starts directly with MP3 frames.
        args.extend(["-id3v2_version", "0", "-write_id3v1", "0"].into_iter().map(str::to_string));
    }
    args.extend(["-f".into(), settings.codec.container().into(), "pipe:1".into()]);
    args.into_iter().map(OsString::from).collect()
}

/// Shared state of one pipeline session (one encoder lifetime). The
/// feeder writes title transitions keyed by PCM sample position; the
/// reader reads them under the same short lock.
struct Session {
    core: SessionCore,
    encoder_done: AtomicBool,
    /// The reader saw the encoder end on its own (EOF or read
    /// error), as opposed to a stop signal ending the loop. The
    /// fan-out must close for this session even when cleanup races
    /// the reader and signals stop first.
    encoder_died: AtomicBool,
    transitions: SharedVec<(u64, String)>,
    /// Item the feeder is currently feeding. The supervisor reads
    /// the live position from it when an idle stop pauses the
    /// channel mid-track.
    current_item: std::sync::Mutex<Option<CurrentItem>>,
    /// Recent item starts in feed order. The feeder runs ahead of
    /// playback by the pacer lead, so the live position selects the
    /// item containing the lead-adjusted sample position, which can
    /// be the previous item while the feeder already feeds the next.
    item_history: std::sync::Mutex<Vec<CurrentItem>>,
    fed_samples: AtomicU64,
    lead_samples: AtomicU64,
    /// The transcode permit of this session. It lives here, not on
    /// the handle, so it frees only when both tasks and the handle
    /// are gone: an aborted task still owns its ffmpeg children
    /// until the runtime polls and drops it.
    _permit: Option<TranscodePermit>,
    #[cfg(test)]
    spawned_pids: SharedVec<u32>,
}

impl std::ops::Deref for Session {
    type Target = SessionCore;

    fn deref(&self) -> &Self::Target { &self.core }
}

/// The item the feeder is currently feeding.
#[derive(Debug, Clone)]
struct CurrentItem {
    candidate_id: String,
    offset_ms: u64,
    start_samples: u64,
    duration_ms: u64,
    start_utc_ms: Option<u64>,
}

impl Session {
    fn new() -> Self {
        Self {
            core: SessionCore::new(),
            encoder_done: AtomicBool::new(false),
            encoder_died: AtomicBool::new(false),
            transitions: shared_vec(),
            current_item: std::sync::Mutex::new(None),
            item_history: std::sync::Mutex::new(Vec::new()),
            fed_samples: AtomicU64::new(0),
            lead_samples: AtomicU64::new(0),
            _permit: None,
            #[cfg(test)]
            spawned_pids: shared_vec(),
        }
    }

    fn new_with_permit(permit: Option<TranscodePermit>) -> Self { Self { _permit: permit, ..Self::new() } }

    #[cfg(test)]
    fn with_spawned_pids(spawned_pids: SharedVec<u32>) -> Self {
        let mut session = Self::new();
        session.spawned_pids = spawned_pids;
        session
    }

    fn mark_encoder_done(&self) {
        self.encoder_done.store(true, Ordering::SeqCst);
        self.core.mark_done();
    }

    fn encoder_finished(&self) -> bool { self.encoder_done.load(Ordering::SeqCst) }

    fn mark_encoder_died(&self) { self.encoder_died.store(true, Ordering::SeqCst); }

    fn encoder_died(&self) -> bool { self.encoder_died.load(Ordering::SeqCst) }

    async fn wait_halt(&self) { self.core.wait_done().await; }

    fn record_transition(&self, samples: u64, title: &str) {
        let mut transitions = self.transitions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        transitions.push((samples, cap_title(title, MAX_TITLE_BYTES).to_string()));
    }

    fn record_item_start(
        &self,
        samples: u64,
        candidate_id: &str,
        offset_ms: u64,
        duration_ms: u64,
        start_utc_ms: Option<u64>,
    ) {
        let item = CurrentItem {
            candidate_id: candidate_id.to_string(),
            offset_ms,
            start_samples: samples,
            duration_ms,
            start_utc_ms,
        };
        {
            let mut current = self.current_item.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *current = Some(item.clone());
        }
        let adjusted = self.fed_samples.load(Ordering::SeqCst).saturating_sub(self.lead_samples.load(Ordering::SeqCst));
        let mut history = self.item_history.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        history.retain(|previous| {
            previous.start_samples.saturating_add(previous.duration_ms.saturating_mul(u64::from(SAMPLE_RATE / 1000)))
                > adjusted
        });
        history.push(item);
    }

    fn clear_current_item(&self) {
        let mut current = self.current_item.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = None;
        drop(current);
        self.item_history.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Clears the current item once the lead-adjusted playback
    /// position reaches its end. The feeder runs ahead of playback
    /// by the lead, so an exhausted schedule must keep reporting
    /// the playing track's tail until that point: an idle stop in
    /// the window would otherwise save the last boundary position
    /// and restart the track instead of resuming its tail.
    /// Returns true when the item was cleared.
    fn clear_current_item_if_ended(&self, total_samples: u64) -> bool {
        let ended = {
            let current = self.current_item.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match current.as_ref() {
                None => true,
                Some(item) => {
                    let adjusted = total_samples.saturating_sub(self.lead_samples.load(Ordering::SeqCst));
                    let end_samples = item
                        .start_samples
                        .saturating_add(item.duration_ms.saturating_mul(u64::from(SAMPLE_RATE / 1000)));
                    adjusted >= end_samples
                }
            }
        };
        if ended {
            self.clear_current_item();
        }
        ended
    }

    fn set_fed_samples(&self, samples: u64) { self.fed_samples.store(samples, Ordering::SeqCst); }

    fn set_lead_samples(&self, samples: u64) { self.lead_samples.store(samples, Ordering::SeqCst); }

    /// Live playback position inside the item being fed, derived
    /// from the paced fed-sample count minus the pacer lead (the
    /// feeder writes that far ahead of real time). Capped at the
    /// item end; `None` outside an item (silence spans).
    fn position(&self) -> Option<(String, u64, Option<u64>)> {
        let history = self.item_history.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = self.current_item.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()?;
        let fed = self.fed_samples.load(Ordering::SeqCst);
        let lead = self.lead_samples.load(Ordering::SeqCst);
        let adjusted = fed.saturating_sub(lead);
        // The item containing the lead-adjusted position wins; only
        // before the first item starts does the latest item (at its
        // start offset) stand in.
        let current = history.iter().rev().find(|item| item.start_samples <= adjusted).unwrap_or(&latest);
        let elapsed_ms = adjusted.saturating_sub(current.start_samples) / u64::from(SAMPLE_RATE / 1000);
        let position_ms = current.offset_ms.saturating_add(elapsed_ms).min(current.duration_ms);
        Some((current.candidate_id.clone(), position_ms, current.start_utc_ms))
    }

    fn title_at(&self, start: u64, end: u64) -> Option<String> {
        let mut transitions = self.transitions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let title = title_for_range(&transitions, start, end);
        if title.is_some() {
            while transitions.len() > 1 && transitions[1].0 < end {
                transitions.remove(0);
            }
        }
        title
    }

    #[cfg(test)]
    fn transitions_len(&self) -> usize {
        self.transitions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    #[cfg(test)]
    fn register_pid(&self, pid: u32) {
        self.spawned_pids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(pid);
    }
}

/// One scheduled track in feeder order.
#[derive(Debug, Clone)]
struct SeqItem {
    candidate_id: String,
    title: String,
    path: Option<PathBuf>,
    duration_ms: u64,
    offset_ms: u64,
    start_utc_ms: Option<u64>,
}

/// Called from the feeder task at the start of every scheduled item
/// with the item candidate id and its start offset. The hook must
/// not block the feeder; hosts spawn their boundary handling.
/// `(session_id, candidate_id, offset_ms, start_utc_ms)`. The
/// session id tags the callback with the emitting session so the
/// host can reject callbacks from a replaced runtime.
type TransitionHook = Arc<dyn Fn(u64, String, u64, Option<u64>) + Send + Sync>;

/// Called from the reader task when the encoder exits without a stop
/// signal, with the id of the session that ended. Hosts report the
/// failure for that session to the supervisor, which ignores reports
/// whose session no longer owns the installed handle.
pub type FailureHook = Arc<dyn Fn(u64) + Send + Sync>;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

enum FeederCursor {
    Start { candidate_id: String, offset_ms: u64, start_utc_ms: Option<u64> },
    AtUtcMs(u64),
    Exhausted,
}

fn seq_item(
    source: &dyn TrackSource,
    candidate_id: String,
    duration_ms: u64,
    offset_ms: u64,
    start_utc_ms: Option<u64>,
) -> SeqItem {
    let (path, title) = match source.track(&candidate_id) {
        Some(info) => (Some(info.path), info.title),
        None => (None, candidate_id.clone()),
    };
    SeqItem { candidate_id, title, path, duration_ms, offset_ms, start_utc_ms }
}

/// Index of the slot a feeder start joins. An explicit
/// occurrence wins outright: the heuristic cannot tell a cold
/// start at a slot boundary from a boundary restart joining the
/// next slot when both carry offset 0. Without one, a boundary
/// restart fires one lead ahead of the new item, so at offset 0
/// a future slot inside the lead window wins over the covering
/// slot.
fn feeder_start_index(
    items: &[crate::playout::PlayoutItem],
    candidate_id: &str,
    offset_ms: u64,
    start_utc_ms: Option<u64>,
    now_ms: u64,
    lead_ms: u64,
) -> Option<usize> {
    let matches: Vec<usize> =
        items.iter().enumerate().filter(|(_, item)| item.candidate_id == candidate_id).map(|(i, _)| i).collect();
    let exact = start_utc_ms.and_then(|start| {
        items.iter().position(|item| item.candidate_id == candidate_id && item.start_utc_ms == start)
    });
    let covering = matches.iter().copied().find(|&i| items[i].start_utc_ms <= now_ms && now_ms < items[i].end_utc_ms());
    exact.or_else(|| {
        if offset_ms == 0 {
            let lead_end = now_ms.saturating_add(lead_ms);
            matches
                .iter()
                .copied()
                .find(|&i| items[i].start_utc_ms >= now_ms && items[i].start_utc_ms <= lead_end)
                .or(covering)
                .or_else(|| matches.iter().copied().find(|&i| items[i].start_utc_ms >= now_ms))
                .or_else(|| matches.first().copied())
        } else {
            covering
                .or_else(|| matches.iter().copied().find(|&i| items[i].end_utc_ms() > now_ms))
                .or_else(|| matches.first().copied())
        }
    })
}

/// Fetches the next scheduled track for the feeder from the shared playout,
/// extending the horizon dynamically past the initial 48h window.
/// The requested track at its paused offset, for a paused
/// occurrence that schedule pruning already dropped.
fn pruned_occurrence_item(
    source: &dyn TrackSource,
    candidate_id: &str,
    offset_ms: u64,
    wanted_start: u64,
) -> Option<SeqItem> {
    let info = source.track(candidate_id)?;
    Some(SeqItem {
        candidate_id: candidate_id.to_string(),
        title: info.title,
        path: Some(info.path),
        duration_ms: info.duration_ms,
        offset_ms,
        start_utc_ms: Some(wanted_start),
    })
}

fn next_feeder_item(
    playout: &Mutex<Playout>,
    source: &dyn TrackSource,
    resolver: &dyn CollectionResolver,
    cursor: &mut FeederCursor,
    lead_ms: u64,
) -> Option<SeqItem> {
    loop {
        match std::mem::replace(cursor, FeederCursor::Exhausted) {
            FeederCursor::Start { candidate_id, offset_ms, start_utc_ms } => {
                let now_ms = epoch_ms_now();
                let (found, exact_found) = {
                    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let items = guard.items();
                    let exact_found = start_utc_ms.is_some_and(|wanted| {
                        items.iter().any(|item| item.candidate_id == candidate_id && item.start_utc_ms == wanted)
                    });
                    (
                        feeder_start_index(items, &candidate_id, offset_ms, start_utc_ms, now_ms, lead_ms).map(
                            |index| {
                                let item = &items[index];
                                (
                                    item.candidate_id.clone(),
                                    item.duration_ms,
                                    item.end_utc_ms(),
                                    Some(item.start_utc_ms),
                                )
                            },
                        ),
                        exact_found,
                    )
                };
                // The exact paused occurrence is gone (pruned during
                // the pause). Resume the requested track at its
                // offset and continue at its original end, instead
                // of taking a later occurrence of the same track and
                // whatever followed that one.
                if let (Some(wanted_start), false) = (start_utc_ms, exact_found) {
                    if let Some(item) = pruned_occurrence_item(source, &candidate_id, offset_ms, wanted_start) {
                        *cursor = FeederCursor::AtUtcMs(wanted_start.saturating_add(item.duration_ms));
                        return Some(item);
                    }
                }
                if let Some((id, duration_ms, end_utc_ms, item_start_utc_ms)) = found {
                    *cursor = FeederCursor::AtUtcMs(end_utc_ms);
                    return Some(seq_item(source, id, duration_ms, offset_ms, item_start_utc_ms));
                }
                if let Some(info) = source.track(&candidate_id) {
                    // Resume the playout right after this track instead
                    // of staying exhausted on silence forever.
                    let remaining = info.duration_ms.saturating_sub(offset_ms);
                    *cursor = FeederCursor::AtUtcMs(now_ms.saturating_add(remaining));
                    return Some(SeqItem {
                        candidate_id,
                        title: info.title,
                        path: Some(info.path),
                        duration_ms: info.duration_ms,
                        offset_ms,
                        start_utc_ms: None,
                    });
                }
                *cursor = FeederCursor::AtUtcMs(now_ms);
            }
            FeederCursor::AtUtcMs(cursor_ms) => {
                let collection = resolver.resolve();
                let wall_now = epoch_ms_now();
                let prune_before = cursor_ms.min(wall_now);
                let next = {
                    let mut guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.ensure_horizon_from(&collection, prune_before, cursor_ms);
                    guard
                        .item_at(cursor_ms)
                        .map(|(item, offset_ms)| {
                            (
                                item.candidate_id.clone(),
                                item.duration_ms,
                                offset_ms,
                                item.end_utc_ms(),
                                Some(item.start_utc_ms),
                            )
                        })
                        .or_else(|| {
                            guard.items().iter().find(|item| item.end_utc_ms() > cursor_ms).map(|item| {
                                let offset_ms = cursor_ms.saturating_sub(item.start_utc_ms);
                                (
                                    item.candidate_id.clone(),
                                    item.duration_ms,
                                    offset_ms,
                                    item.end_utc_ms(),
                                    Some(item.start_utc_ms),
                                )
                            })
                        })
                };
                if let Some((id, duration_ms, offset_ms, end_utc_ms, item_start_utc_ms)) = next {
                    if end_utc_ms > cursor_ms {
                        *cursor = FeederCursor::AtUtcMs(end_utc_ms);
                    } else {
                        *cursor = FeederCursor::AtUtcMs(cursor_ms.max(wall_now));
                    }
                    return Some(seq_item(source, id, duration_ms, offset_ms, item_start_utc_ms));
                }
                // Stay retryable: the feeder loop streams silence and
                // queries the playout again, so an empty or pruned
                // schedule that gains items later is picked up instead
                // of streaming silence forever beside it.
                *cursor = FeederCursor::AtUtcMs(cursor_ms.max(wall_now));
                return None;
            }
            FeederCursor::Exhausted => return None,
        }
    }
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// One spawned ffmpeg child with its pipes split for the feeder and
/// reader tasks. Dropping the child kills it (`kill_on_drop`); owners
/// still wait on every exit path so no zombie is left behind.
struct Spawned {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr_tail: SharedVec<u8>,
    stderr_task: JoinHandle<()>,
}

impl Drop for Spawned {
    fn drop(&mut self) { self.stderr_task.abort(); }
}

fn spawn_ffmpeg(
    settings: &AudioSettings,
    args: &[OsString],
    with_stdin: bool,
    session: &Session,
) -> Result<Spawned, PipelineError> {
    let mut command = Command::new(&settings.ffmpeg_path);
    command
        .args(args)
        .stdin(if with_stdin { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| PipelineError::new(format!("failed to start ffmpeg: {err}")))?;
    #[cfg(test)]
    if let Some(pid) = child.id() {
        session.register_pid(pid);
    }
    #[cfg(not(test))]
    let _ = session;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let Some(stderr) = child.stderr.take() else {
        return Err(PipelineError::new("ffmpeg stderr unavailable"));
    };
    let (stderr_tail, stderr_task) = spawn_stderr_drain(stderr);
    Ok(Spawned { child, stdin, stdout, stderr_tail, stderr_task })
}

/// Kills a child and waits for it, joining the stderr drain after the
/// pipe closes. The drain join is bounded so a wedged pipe cannot hang
/// the feeder. The child wait itself has no give-up path: a timeout
/// re-sends the kill and waits again, so this returns only after the
/// child was actually reaped (task abort still drops the child, and
/// tokio reaps it in the background, as the handle drop path notes).
async fn reap(role: &str, spawned: Spawned) { reap_with_timeout(role, spawned, Duration::from_secs(2)).await; }

/// The wait and kill halves of one child reap, behind futures so a
/// test can control the first wait result exactly.
trait ChildReaper: Send {
    fn wait(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Send + '_>>;
    fn kill(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + '_>>;
}

impl ChildReaper for Child {
    fn wait(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Send + '_>>
    {
        Box::pin(self.wait())
    }

    fn kill(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + '_>> {
        Box::pin(self.kill())
    }
}

async fn reap_loop(role: &str, wait_timeout: Duration, child: &mut dyn ChildReaper) {
    loop {
        match tokio::time::timeout(wait_timeout, child.wait()).await {
            Ok(Ok(_)) => break,
            Ok(Err(err)) => {
                log::warn!("audio {role} child wait failed: {err}");
                break;
            }
            Err(_) => {
                log::warn!("audio {role} child did not exit within {wait_timeout:?}; killing again and waiting");
                if tokio::time::timeout(wait_timeout, child.kill()).await.is_ok() {
                    break;
                }
            }
        }
    }
}

async fn reap_with_timeout(role: &str, mut spawned: Spawned, wait_timeout: Duration) {
    // start_kill only sends the signal; kill().await would wait without
    // a bound and make the timeout below unreachable.
    let _ = spawned.child.start_kill();
    reap_loop(role, wait_timeout, &mut spawned.child).await;
    if tokio::time::timeout(Duration::from_secs(1), &mut spawned.stderr_task).await.is_err() {
        spawned.stderr_task.abort();
    }
    log_stderr_tail("audio", role, &spawned.stderr_tail);
}

/// Writes one PCM chunk and then sleeps until its absolute pacing
/// deadline. Returns false when the session is stopping or the encoder
/// pipe is gone; the caller then unwinds without blocking anyone.
async fn write_paced(
    stdin: &mut ChildStdin,
    bytes: &[u8],
    pacer: &Pacer,
    total_samples: &mut u64,
    session: &Session,
) -> bool {
    if session.stop_requested() || session.encoder_finished() {
        return false;
    }
    tokio::select! {
        biased;
        () = session.wait_halt() => return false,
        result = stdin.write_all(bytes) => {
            if result.is_err() {
                return false;
            }
        }
    }
    *total_samples = total_samples.saturating_add((bytes.len() / BYTES_PER_SAMPLE) as u64);
    session.set_fed_samples(*total_samples);
    let deadline = pacer.deadline(*total_samples);
    tokio::select! {
        biased;
        () = session.wait_halt() => return false,
        () = tokio::time::sleep_until(deadline) => {}
    }
    true
}

/// Feeds `samples` of silence at the pacing rate. Returns false when
/// the session is stopping or the encoder pipe is gone.
async fn feed_silence(
    stdin: &mut ChildStdin,
    mut samples: u64,
    pacer: &Pacer,
    total_samples: &mut u64,
    session: &Session,
) -> bool {
    const SILENCE_CHUNK: [u8; SILENCE_CHUNK_SAMPLES * BYTES_PER_SAMPLE] =
        [0u8; SILENCE_CHUNK_SAMPLES * BYTES_PER_SAMPLE];
    while samples > 0 {
        let chunk = samples.min(PCM_CHUNK_SAMPLES);
        let byte_len = usize::try_from(chunk).unwrap_or(SILENCE_CHUNK_SAMPLES) * BYTES_PER_SAMPLE;
        if !write_paced(stdin, &SILENCE_CHUNK[..byte_len], pacer, total_samples, session).await {
            return false;
        }
        samples -= chunk;
    }
    true
}

/// Feeder task: fetches each scheduled track from the shared playout,
/// decodes it to PCM, and paces every sample into the encoder stdin.
#[allow(clippy::too_many_arguments)]
async fn run_feeder(
    mut stdin: ChildStdin,
    playout: Arc<Mutex<Playout>>,
    source: Arc<dyn TrackSource>,
    resolver: Arc<dyn CollectionResolver>,
    start_id: String,
    start_offset_ms: u64,
    start_utc_ms: Option<u64>,
    settings: AudioSettings,
    session: Arc<Session>,
    session_id: u64,
    transition_hook: Option<TransitionHook>,
) {
    let pacer = Pacer::new(Instant::now(), settings.lead, SAMPLE_RATE);
    let lead_samples =
        u64::try_from(settings.lead.as_millis()).unwrap_or(u64::MAX).saturating_mul(u64::from(SAMPLE_RATE / 1000));
    session.set_lead_samples(lead_samples);
    let lead_ms = u64::try_from(settings.lead.as_millis()).unwrap_or(u64::MAX);
    let mut total_samples: u64 = 0;
    let mut cursor = FeederCursor::Start { candidate_id: start_id, offset_ms: start_offset_ms, start_utc_ms };
    let mut cleared_title = false;
    'outer: loop {
        while let Some(item) = next_feeder_item(&playout, source.as_ref(), resolver.as_ref(), &mut cursor, lead_ms) {
            if session.stop_requested() || session.encoder_finished() {
                break 'outer;
            }
            cleared_title = false;
            session.record_transition(total_samples, &item.title);
            session.record_item_start(
                total_samples,
                &item.candidate_id,
                item.offset_ms,
                item.duration_ms,
                item.start_utc_ms,
            );
            if let Some(hook) = &transition_hook {
                hook(session_id, item.candidate_id.clone(), item.offset_ms, item.start_utc_ms);
            }
            let offset_samples = item.offset_ms.saturating_mul(u64::from(SAMPLE_RATE) / 1000);
            let target = item.duration_ms.saturating_mul(u64::from(SAMPLE_RATE) / 1000).saturating_sub(offset_samples);
            let mut fed: u64 = 0;
            if let Some(path) = &item.path {
                fed = run_decoder(
                    path,
                    item.offset_ms,
                    target,
                    &settings,
                    &session,
                    &mut stdin,
                    &pacer,
                    &mut total_samples,
                )
                .await;
                if session.stop_requested() || session.encoder_finished() {
                    break 'outer;
                }
            }
            if fed < target && !feed_silence(&mut stdin, target - fed, &pacer, &mut total_samples, &session).await {
                break 'outer;
            }
        }
        // The schedule is exhausted (or empty): clear any stale track
        // title once, hold the station with silence at the pacing rate,
        // and retry the playout so added items resume cleanly.
        if !cleared_title {
            session.record_transition(total_samples, "");
            cleared_title = true;
        }
        // The last item still plays out its lead-adjusted tail
        // after the feeder exhausts the schedule: keep reporting
        // its position until playback reaches the item end.
        session.clear_current_item_if_ended(total_samples);
        for _ in 0..50 {
            if !feed_silence(&mut stdin, PCM_CHUNK_SAMPLES, &pacer, &mut total_samples, &session).await {
                break 'outer;
            }
        }
    }
}

/// The read deadline for one decoder chunk: the earlier of the
/// stall bound (no PCM within `stall_timeout` ends the track) and
/// the next chunk's paced delivery instant (`lead` ahead of real
/// time plus one chunk). At the chunk deadline the feeder owes the
/// encoder a chunk, so silence goes out instead of waiting for a
/// stalled decoder (and its cleanup) to produce or fail.
fn decoder_read_deadline(last_pcm_at: Instant, stall_timeout: Duration, lead: Duration) -> Instant {
    let stall_deadline = last_pcm_at + stall_timeout;
    let chunk_deadline = last_pcm_at + lead + crate::audio::frames::samples_duration(PCM_CHUNK_SAMPLES, SAMPLE_RATE);
    chunk_deadline.min(stall_deadline)
}

/// Runs one decoder for one track and feeds its PCM. Returns the
/// samples fed for this track; anything short of the target is the
/// caller's cue to write silence. The decoder is always reaped here.
#[allow(clippy::too_many_arguments)]
async fn run_decoder(
    path: &Path,
    offset_ms: u64,
    target: u64,
    settings: &AudioSettings,
    session: &Arc<Session>,
    stdin: &mut ChildStdin,
    pacer: &Pacer,
    total_samples: &mut u64,
) -> u64 {
    const SILENCE_CHUNK: [u8; SILENCE_CHUNK_SAMPLES * BYTES_PER_SAMPLE] =
        [0u8; SILENCE_CHUNK_SAMPLES * BYTES_PER_SAMPLE];
    if target == 0 {
        return 0;
    }
    let args = decoder_args(path, offset_ms);
    let Ok(mut spawned) = spawn_ffmpeg(settings, &args, false, session) else {
        return 0;
    };
    let Some(mut stdout) = spawned.stdout.take() else {
        reap("decoder", spawned).await;
        return 0;
    };
    let mut fed: u64 = 0;
    let mut pending: Vec<u8> = Vec::new();
    let mut buffer = vec![0u8; READ_BUF];
    let mut halted = false;
    let mut last_pcm_at = Instant::now();
    while fed < target && !halted {
        if session.stop_requested() || session.encoder_finished() {
            break;
        }
        let deadline = decoder_read_deadline(last_pcm_at, settings.stall_timeout, settings.lead);
        let read = tokio::select! {
            biased;
            () = session.wait_halt() => None,
            result = tokio::time::timeout_at(deadline, stdout.read(&mut buffer)) => Some(result),
        };
        let Some(read) = read else { break };
        match read {
            Err(_) => {
                // No PCM by the chunk deadline: the encoder lead is
                // spent, so paced silence goes out now instead of
                // after the stall bound and decoder cleanup. The
                // stall bound still ends a decoder that never resumes.
                if Instant::now() >= last_pcm_at + settings.stall_timeout {
                    break;
                }
                if !write_paced(stdin, &SILENCE_CHUNK, pacer, total_samples, session).await {
                    halted = true;
                }
            }
            Ok(Err(_) | Ok(0)) => break, // read error or EOF ends the track
            Ok(Ok(count)) => {
                last_pcm_at = Instant::now();
                pending.extend_from_slice(&buffer[..count]);
                // Emit only whole sample frames, never past the target.
                while fed < target {
                    let by_target =
                        usize::try_from((target - fed).saturating_mul(BYTES_PER_SAMPLE as u64)).unwrap_or(usize::MAX);
                    let aligned = pending.len() & !(BYTES_PER_SAMPLE - 1);
                    let take = aligned.min(by_target).min(READ_BUF);
                    if take == 0 {
                        break;
                    }
                    let samples = (take / BYTES_PER_SAMPLE) as u64;
                    if !write_paced(stdin, &pending[..take], pacer, total_samples, session).await {
                        halted = true;
                        break;
                    }
                    pending.drain(..take);
                    fed += samples;
                }
            }
        }
    }
    reap("decoder", spawned).await;
    fed
}

/// Reader task: owns the encoder child, splits its stdout into frames,
/// and writes one fan-out chunk per frame with the owning track title.
/// An exit without a stop signal closes the fan-out so connected
/// listeners finish and calls the failure hook so the supervisor backs off.
async fn run_reader(
    mut spawned: Spawned,
    kind: FrameKind,
    fanout: RingFanout<Vec<u8>>,
    session: Arc<Session>,
    session_id: u64,
    failure_hook: Option<FailureHook>,
) {
    let Some(mut stdout) = spawned.stdout.take() else {
        session.mark_encoder_died();
        fanout.close();
        session.mark_encoder_done();
        reap("encoder", spawned).await;
        if !session.stop_requested() {
            if let Some(hook) = &failure_hook {
                hook(session_id);
            }
        }
        return;
    };
    let mut buffer: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; READ_BUF];
    let mut samples_seen: u64 = 0;
    let mut last_tag: Option<String> = None;
    let mut unexpected_eof = false;
    loop {
        if session.stop_requested() {
            break;
        }
        let read = tokio::select! {
            biased;
            () = session.wait_stop() => None,
            result = stdout.read(&mut chunk) => Some(result),
        };
        let Some(read) = read else { break };
        match read {
            Ok(0) | Err(_) => {
                unexpected_eof = true;
                break;
            }
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                while let Some((frame, samples)) = pop_frame(&mut buffer, kind) {
                    let start = samples_seen;
                    let end = start.saturating_add(samples);
                    samples_seen = end;
                    let tag = session.title_at(start, end).or_else(|| last_tag.clone());
                    if let Some(tag) = &tag {
                        last_tag = Some(tag.clone());
                    }
                    fanout.write(frame, tag);
                }
            }
        }
    }
    if unexpected_eof {
        // Close now, before publishing the dead state: cleanup that
        // stops this session during the reap below must not keep
        // the ring open with no writer left.
        session.mark_encoder_died();
        fanout.close();
    }
    session.mark_encoder_done();
    reap("encoder", spawned).await;
    if unexpected_eof && !session.stop_requested() {
        if let Some(hook) = &failure_hook {
            hook(session_id);
        }
    }
}

/// Running audio session handle. Owns the feeder and reader tasks.
/// The transcode permit lives on the session both tasks share, so
/// it frees only when the tasks and this handle are all gone.
/// Stop signals both tasks and joins them, so every child is
/// reaped before `shutdown` returns. Dropping the handle signals
/// stop and aborts the tasks; their children carry `kill_on_drop`,
/// and tokio reaps dropped children in the background.
pub struct AudioHandle {
    session: Arc<Session>,
    session_id: u64,
    feeder: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    encoder_pid: Option<u32>,
    fanout: RingFanout<Vec<u8>>,
    stop_timeout: Duration,
}

impl AudioHandle {
    /// The fan-out this session writes encoded frames into.
    pub fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }

    /// Process id of the station encoder ffmpeg.
    pub fn encoder_pid(&self) -> Option<u32> { self.encoder_pid }

    /// Id of this session, carried by failure reports so the supervisor
    /// can fence late reports from older sessions.
    pub fn session_id(&self) -> u64 { self.session_id }

    /// True when the encoder already ended and the fan-out is closed,
    /// so installing this handle would only wedge listeners on EOF.
    pub fn is_dead(&self) -> bool { self.fanout.is_closed() || self.session.encoder_finished() }

    /// Live playback position inside the item being fed.
    pub fn position(&self) -> Option<(String, u64, Option<u64>)> { self.session.position() }

    /// Signals stop and joins both tasks. Consumes the handle so a
    /// session cannot be shut down twice.
    pub async fn shutdown(mut self) {
        self.session.signal_stop();
        self.join_tasks().await;
        // A reader aborted during its reap never ran its close; a
        // session whose encoder died still closes its ring here.
        // Intentional stops never set the flag, so a same-format
        // handoff keeps the shared ring open.
        if self.session.encoder_died() {
            self.fanout.close();
        }
    }

    async fn join_tasks(&mut self) {
        // Await in place and take only after each task finished or was
        // aborted: if the caller cancels this future, the handles must
        // still be here for Drop to abort the tasks and hold the permit
        // until the handle itself is gone.
        if let Some(task) = self.feeder.as_mut() {
            if tokio::time::timeout(self.stop_timeout, &mut *task).await.is_err() {
                task.abort();
                // An abort only schedules cancellation: wait for the
                // task to exit so its ffmpeg child is dropped before
                // the permit frees and a replacement can start.
                let _ = (&mut *task).await;
            }
        }
        self.feeder.take();
        if let Some(task) = self.reader.as_mut() {
            if tokio::time::timeout(self.stop_timeout, &mut *task).await.is_err() {
                task.abort();
                let _ = (&mut *task).await;
            }
        }
        self.reader.take();
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.session.signal_stop();
        if let Some(task) = self.feeder.take() {
            task.abort();
        }
        if let Some(task) = self.reader.take() {
            task.abort();
        }
    }
}

/// One radio station pipeline: fixed settings, track source, playout,
/// and fan-out. The supervisor drives it through [`Pipeline`]; the host
/// reads encoded frames from [`AudioPipeline::fanout`].
pub struct AudioPipeline {
    settings: AudioSettings,
    source: Arc<dyn TrackSource>,
    resolver: Arc<dyn CollectionResolver>,
    playout: Arc<Mutex<Playout>>,
    limiter: Option<TranscodeLimiter>,
    fanout: Mutex<RingFanout<Vec<u8>>>,
    #[cfg(test)]
    spawned_pids: SharedVec<u32>,
    transition_hook: std::sync::Mutex<Option<TransitionHook>>,
    failure_hook: std::sync::Mutex<Option<FailureHook>>,
}

impl AudioPipeline {
    pub fn new(
        settings: AudioSettings,
        source: Arc<dyn TrackSource>,
        resolver: Arc<dyn CollectionResolver>,
        playout: Arc<Mutex<Playout>>,
        limiter: Option<TranscodeLimiter>,
    ) -> Self {
        let fanout = RingFanout::new(settings.fanout_capacity);
        Self::with_fanout(settings, source, resolver, playout, limiter, fanout)
    }

    /// Builds a pipeline that writes encoded frames into a fan-out a
    /// previous pipeline instance already feeds. Listeners keep their
    /// reader cursors across an encoder restart, so a settings change
    /// at an item boundary does not drop connected listeners.
    pub fn with_fanout(
        settings: AudioSettings,
        source: Arc<dyn TrackSource>,
        resolver: Arc<dyn CollectionResolver>,
        playout: Arc<Mutex<Playout>>,
        limiter: Option<TranscodeLimiter>,
        fanout: RingFanout<Vec<u8>>,
    ) -> Self {
        Self {
            settings,
            source,
            resolver,
            playout,
            limiter,
            fanout: Mutex::new(fanout),
            #[cfg(test)]
            spawned_pids: shared_vec(),
            transition_hook: std::sync::Mutex::new(None),
            failure_hook: std::sync::Mutex::new(None),
        }
    }

    pub fn settings(&self) -> &AudioSettings { &self.settings }

    /// Registers the item-boundary hook the feeder calls at the
    /// start of every scheduled item. Set it before the first start;
    /// a hook set later applies from the next start. The hook runs
    /// on the feeder task and must spawn any heavier handling.
    pub fn set_transition_hook(&self, hook: TransitionHook) {
        let mut slot = self.transition_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(hook);
    }

    /// Registers the failure hook the reader calls when the encoder
    /// exits without a stop signal.
    pub fn set_failure_hook(&self, hook: FailureHook) {
        let mut slot = self.failure_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(hook);
    }

    /// The station fan-out. Subscribe before start to catch every
    /// frame, or with a lead to replay the retained window.
    pub fn fanout(&self) -> RingFanout<Vec<u8>> {
        self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Every ffmpeg process id spawned by this pipeline, oldest first.
    /// Tests use it to prove that stop leaves no child behind.
    #[cfg(test)]
    pub fn spawned_pids(&self) -> Vec<u32> {
        self.spawned_pids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

impl Pipeline for AudioPipeline {
    type Handle = AudioHandle;

    async fn start(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, PipelineError> {
        let permit = match &self.limiter {
            Some(limiter) => Some(
                limiter
                    .acquire(self.settings.acquire_timeout)
                    .await
                    .map_err(|err| PipelineError::new(err.to_string()))?,
            ),
            None => None,
        };
        #[cfg(test)]
        let session = {
            let mut session = Session::new_with_permit(permit);
            session.spawned_pids = Arc::clone(&self.spawned_pids);
            Arc::new(session)
        };
        #[cfg(not(test))]
        let session = Arc::new(Session::new_with_permit(permit));
        let args = encoder_args(&self.settings);
        let mut spawned = spawn_ffmpeg(&self.settings, &args, true, &session)?;
        let encoder_pid = spawned.child.id();
        let Some(stdin) = spawned.stdin.take() else {
            reap("encoder", spawned).await;
            return Err(PipelineError::new("ffmpeg encoder stdin unavailable"));
        };
        // Reopen with a fresh fan-out after an unexpected encoder crash
        // closed the previous one, while preserving a shared open fan-out.
        let reader_fanout = {
            let mut slot = self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_closed() {
                *slot = RingFanout::new(self.settings.fanout_capacity);
            }
            slot.clone()
        };
        let reader_session = Arc::clone(&session);
        let kind = self.settings.codec.frame_kind();
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
        let failure_hook = self.failure_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let reader =
            tokio::spawn(run_reader(spawned, kind, reader_fanout.clone(), reader_session, session_id, failure_hook));
        let feeder_session = Arc::clone(&session);
        let feeder_settings = self.settings.clone();
        let transition_hook = self.transition_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let feeder = tokio::spawn(run_feeder(
            stdin,
            Arc::clone(&self.playout),
            Arc::clone(&self.source),
            Arc::clone(&self.resolver),
            candidate_id.to_string(),
            offset_ms,
            start_utc_ms,
            feeder_settings,
            feeder_session,
            session_id,
            transition_hook,
        ));
        Ok(AudioHandle {
            session,
            session_id,
            feeder: Some(feeder),
            reader: Some(reader),
            encoder_pid,
            fanout: reader_fanout,
            stop_timeout: self.settings.stop_timeout,
        })
    }

    async fn stop(&self, handle: Self::Handle) { handle.shutdown().await; }

    fn session_id(&self, handle: &Self::Handle) -> u64 { handle.session_id() }

    fn is_dead(&self, handle: &Self::Handle) -> bool { handle.is_dead() }

    fn position(&self, handle: &Self::Handle) -> Option<(String, u64, Option<u64>)> { handle.position() }

    fn resolve_on_demand_position(&self) -> Option<(String, u64, Option<u64>)> {
        let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.item_at(epoch_ms_now()).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        collection::{PlayoutCandidate, StaticResolver},
        enumerator::AnyEnumerator,
        fanout::Chunk,
        supervisor::{ChannelSupervisor, IdlePolicy, SupervisorConfig},
    };
    use std::time::Instant as StdInstant;

    #[test]
    fn decoder_args_seek_only_with_an_offset() {
        fn os_args(parts: &[&str]) -> Vec<OsString> { parts.iter().map(OsString::from).collect() }
        let path = Path::new("/music/track one.flac");
        assert_eq!(
            decoder_args(path, 0),
            os_args(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                "/music/track one.flac",
                "-vn",
                "-f",
                "s16le",
                "-ac",
                "2",
                "-ar",
                "48000",
                "pipe:1"
            ])
        );
        assert_eq!(
            decoder_args(path, 61_500),
            os_args(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                "61.500",
                "-i",
                "/music/track one.flac",
                "-vn",
                "-f",
                "s16le",
                "-ac",
                "2",
                "-ar",
                "48000",
                "pipe:1"
            ])
        );
        assert_eq!(decoder_args(path, 1)[3..5], [OsString::from("-ss"), OsString::from("0.001")]);
    }

    #[cfg(unix)]
    #[test]
    fn decoder_args_keep_non_utf8_path_bytes() {
        use std::{ffi::OsString as UnixOsString, os::unix::ffi::OsStringExt};
        let raw: Vec<u8> = vec![b'/', b'm', 0xFF, b'.', b'w', b'a', b'v'];
        let path = PathBuf::from(UnixOsString::from_vec(raw.clone()));
        let args = decoder_args(&path, 0);
        assert_eq!(args[4], UnixOsString::from_vec(raw));
    }

    #[tokio::test(start_paused = true)]
    async fn reap_loop_retries_with_a_kill_when_the_first_wait_times_out() {
        use std::sync::atomic::AtomicUsize;
        struct FakeChild {
            waits: Arc<AtomicUsize>,
            kills: Arc<AtomicUsize>,
        }
        impl ChildReaper for FakeChild {
            fn wait(
                &mut self,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Send + '_>,
            > {
                self.waits.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::pending())
            }

            fn kill(
                &mut self,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send + '_>> {
                self.kills.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        }
        let waits = Arc::new(AtomicUsize::new(0));
        let kills = Arc::new(AtomicUsize::new(0));
        let mut fake = FakeChild { waits: Arc::clone(&waits), kills: Arc::clone(&kills) };
        // The first wait never completes, so only the retry-and-kill
        // path can return; a real child could exit inside the first
        // budget and never exercise it.
        reap_loop("sleep", Duration::from_millis(1), &mut fake).await;
        assert_eq!(waits.load(Ordering::SeqCst), 1);
        assert_eq!(kills.load(Ordering::SeqCst), 1, "the retry kill runs before cleanup returns");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reap_of_a_sleeping_child_returns_promptly() {
        let spawned_pids: SharedVec<u32> = shared_vec();
        let session = Session::with_spawned_pids(spawned_pids);
        let settings = AudioSettings { ffmpeg_path: PathBuf::from("sleep"), ..AudioSettings::default() };
        let spawned = spawn_ffmpeg(&settings, &[OsString::from("60")], false, &session).unwrap();
        let started = StdInstant::now();
        reap("sleep", spawned).await;
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn encoder_args_for_mp3_and_aac_are_exact() {
        let mp3 = AudioSettings { codec: CodecKind::Mp3, bitrate_kbps: 192, ..AudioSettings::default() };
        assert_eq!(
            encoder_args(&mp3),
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "s16le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "-i",
                "pipe:0",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "192k",
                "-ar",
                "48000",
                "-flush_packets",
                "1",
                "-id3v2_version",
                "0",
                "-write_id3v1",
                "0",
                "-f",
                "mp3",
                "pipe:1"
            ]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
        );
        let aac = AudioSettings { codec: CodecKind::Aac, bitrate_kbps: 128, ..AudioSettings::default() };
        let args = encoder_args(&aac);
        assert_eq!(
            &args[args.len() - 5..],
            [
                OsString::from("-flush_packets"),
                OsString::from("1"),
                OsString::from("-f"),
                OsString::from("adts"),
                OsString::from("pipe:1")
            ]
        );
        assert!(args.iter().any(|arg| arg == "aac"));
        assert!(args.iter().any(|arg| arg == "128k"));
        assert_eq!(AudioSettings::default().ffmpeg_path, PathBuf::from("ffmpeg"));
        assert_eq!(AudioSettings::default().codec, CodecKind::Mp3);
        assert_eq!(AudioSettings::default().lead, Duration::from_secs(2));
    }

    fn two_track_resolver() -> StaticResolver {
        StaticResolver::new(vec![PlayoutCandidate::new("a", 2_000, "A"), PlayoutCandidate::new("b", 2_000, "B")])
    }

    fn two_track_playout(anchor_ms: u64) -> Playout {
        Playout::build_with_horizon(&two_track_resolver(), AnyEnumerator::chronological(), anchor_ms, 4_000)
    }

    #[test]
    fn sequence_starts_at_the_offset_and_follows_the_playout() {
        let resolver = two_track_resolver();
        let playout = Mutex::new(two_track_playout(epoch_ms_now()));
        let source = StaticTrackSource::new(vec![
            ("a".to_string(), TrackInfo::new("/a.wav", "Artist A - Title A", 2_000)),
            ("b".to_string(), TrackInfo::new("/b.wav", "Artist B - Title B", 2_000)),
        ]);
        let mut cursor = FeederCursor::Start { candidate_id: "a".to_string(), offset_ms: 500, start_utc_ms: None };
        let first = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        let second = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!((first.candidate_id.as_str(), second.candidate_id.as_str()), ("a", "b"));
        assert_eq!(first.title, "Artist A - Title A");
        assert_eq!(first.path, Some(PathBuf::from("/a.wav")));
        assert_eq!((first.duration_ms, first.offset_ms), (2_000, 500));
        assert_eq!((second.title.as_str(), second.offset_ms), ("Artist B - Title B", 0));
    }

    #[test]
    fn sequence_without_a_playout_match_plays_the_single_track() {
        let resolver = StaticResolver::default();
        let playout = Mutex::new(Playout::build_with_horizon(&resolver, AnyEnumerator::chronological(), 0, 1_000));
        let source = StaticTrackSource::new(vec![("x".to_string(), TrackInfo::new("/x.wav", "X - Y", 3_000))]);
        let mut cursor = FeederCursor::Start { candidate_id: "x".to_string(), offset_ms: 250, start_utc_ms: None };
        let item = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(item.candidate_id, "x");
        assert_eq!((item.title.as_str(), item.duration_ms, item.offset_ms), ("X - Y", 3_000, 250));
        assert!(next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).is_none());
        let mut missing_cursor =
            FeederCursor::Start { candidate_id: "missing".to_string(), offset_ms: 0, start_utc_ms: None };
        assert!(next_feeder_item(&playout, &source, &resolver, &mut missing_cursor, 2_000).is_none());
    }

    #[test]
    fn feeder_start_prefers_the_future_slot_for_a_repeated_candidate() {
        use crate::playout::{PlayoutData, PlayoutItem};
        let now = epoch_ms_now();
        let data = PlayoutData {
            anchor_utc_ms: now - 1_000,
            horizon_ms: 30_000,
            items: vec![
                PlayoutItem { candidate_id: "x".to_string(), start_utc_ms: now - 1_000, duration_ms: 10_000 },
                PlayoutItem { candidate_id: "x".to_string(), start_utc_ms: now + 2_000, duration_ms: 20_000 },
            ],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![PlayoutCandidate::new("x", 10_000, "X")];
        let playout = Mutex::new(Playout::from_data(data, &collection));
        let source = StaticTrackSource::new(vec![("x".to_string(), TrackInfo::new("/x.wav", "X", 10_000))]);
        let resolver = StaticResolver::new(collection);
        let mut cursor = FeederCursor::Start { candidate_id: "x".to_string(), offset_ms: 0, start_utc_ms: None };
        let item = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(item.duration_ms, 20_000);
    }

    #[test]
    fn feeder_start_missing_from_playout_resumes_on_the_playout_after_the_track() {
        use crate::playout::{PlayoutData, PlayoutItem};
        let now = epoch_ms_now();
        let data = PlayoutData {
            anchor_utc_ms: now - 500,
            horizon_ms: 200_000,
            items: vec![PlayoutItem { candidate_id: "a".to_string(), start_utc_ms: now - 500, duration_ms: 100_000 }],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![PlayoutCandidate::new("a", 100_000, "A")];
        let playout = Mutex::new(Playout::from_data(data, &collection));
        let source = StaticTrackSource::new(vec![
            ("a".to_string(), TrackInfo::new("/a.wav", "A", 100_000)),
            ("x".to_string(), TrackInfo::new("/x.wav", "X", 3_000)),
        ]);
        let resolver = StaticResolver::new(collection);
        let mut cursor = FeederCursor::Start { candidate_id: "x".to_string(), offset_ms: 250, start_utc_ms: None };
        let first = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(first.candidate_id, "x");
        let second = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(second.candidate_id, "a");
        assert!(second.offset_ms >= 3_250);
    }

    #[test]
    fn feeder_start_with_pruned_occurrence_resumes_at_its_original_end() {
        use crate::playout::{PlayoutData, PlayoutItem};
        let now = epoch_ms_now();
        // The paused occurrence A started at old_start and was followed
        // by B. Pruning dropped A itself (and a later A occurrence is
        // the only A left), but B is still in the schedule.
        let old_start = now - 120_000;
        let data = PlayoutData {
            anchor_utc_ms: old_start,
            horizon_ms: 600_000,
            items: vec![
                PlayoutItem { candidate_id: "b".to_string(), start_utc_ms: old_start + 10_000, duration_ms: 10_000 },
                PlayoutItem { candidate_id: "a".to_string(), start_utc_ms: now + 30_000, duration_ms: 10_000 },
                PlayoutItem { candidate_id: "c".to_string(), start_utc_ms: now + 40_000, duration_ms: 10_000 },
            ],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![
            PlayoutCandidate::new("a", 10_000, "A"),
            PlayoutCandidate::new("b", 10_000, "B"),
            PlayoutCandidate::new("c", 10_000, "C"),
        ];
        let playout = Mutex::new(Playout::from_data(data, &collection));
        let source = StaticTrackSource::new(vec![
            ("a".to_string(), TrackInfo::new("/a.wav", "A", 10_000)),
            ("b".to_string(), TrackInfo::new("/b.wav", "B", 10_000)),
            ("c".to_string(), TrackInfo::new("/c.wav", "C", 10_000)),
        ]);
        let resolver = StaticResolver::new(collection);
        let mut cursor =
            FeederCursor::Start { candidate_id: "a".to_string(), offset_ms: 4_000, start_utc_ms: Some(old_start) };
        let first = next_feeder_item(&playout, &source, &resolver, &mut cursor, 0).unwrap();
        assert_eq!((first.candidate_id.as_str(), first.offset_ms, first.start_utc_ms), ("a", 4_000, Some(old_start)));
        let second = next_feeder_item(&playout, &source, &resolver, &mut cursor, 0).unwrap();
        assert_eq!(
            (second.candidate_id.as_str(), second.start_utc_ms),
            ("b", Some(old_start + 10_000)),
            "resume must continue with the item that followed the paused occurrence, not a later one"
        );
    }

    #[tokio::test]
    async fn cancelling_join_tasks_keeps_handles_for_the_drop_abort() {
        use std::sync::atomic::AtomicBool;
        struct SignalOnDrop(Arc<AtomicBool>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let limiter = TranscodeLimiter::new(1);
        let permit = limiter.acquire(Duration::from_secs(1)).await.unwrap();
        let feeder_ended = Arc::new(AtomicBool::new(false));
        let feeder = tokio::spawn({
            let ended = Arc::clone(&feeder_ended);
            async move {
                let _guard = SignalOnDrop(ended);
                tokio::time::sleep(Duration::from_secs(3_600)).await;
            }
        });
        let mut handle = AudioHandle {
            session: Arc::new(Session::new_with_permit(Some(permit))),
            session_id: 7,
            feeder: Some(feeder),
            reader: None,
            encoder_pid: None,
            fanout: RingFanout::new(4),
            stop_timeout: Duration::from_secs(3_600),
        };
        let task = tokio::spawn(async move {
            handle.join_tasks().await;
            handle
        });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        task.abort();
        let _ = task.await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert!(feeder_ended.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn permit_outlives_handle_until_session_tasks_exit() {
        let limiter = TranscodeLimiter::new(1);
        let permit = limiter.acquire(Duration::from_secs(1)).await.unwrap();
        let session = Arc::new(Session::new_with_permit(Some(permit)));
        let task_session = Arc::clone(&session);
        let task = tokio::spawn(async move {
            let _session = task_session;
            tokio::time::sleep(Duration::from_secs(3_600)).await;
        });
        let handle = AudioHandle {
            session: Arc::clone(&session),
            session_id: 9,
            feeder: None,
            reader: None,
            encoder_pid: None,
            fanout: RingFanout::new(4),
            stop_timeout: Duration::from_secs(1),
        };
        drop(handle);
        assert_eq!(limiter.available(), 0, "permit stays held while a session task still owns the session");
        task.abort();
        let _ = task.await;
        drop(session);
        for _ in 0..32 {
            if limiter.available() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(limiter.available(), 1, "permit frees once handle and tasks are gone");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zero_target_decoder_spawns_no_child() {
        if !ffmpeg_available() {
            return;
        }
        let spawned_pids: SharedVec<u32> = shared_vec();
        let session = Arc::new(Session::with_spawned_pids(Arc::clone(&spawned_pids)));
        let mut cat = tokio::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = cat.stdin.take().unwrap();
        let pacer = Pacer::new(Instant::now(), Duration::ZERO, SAMPLE_RATE);
        let mut total_samples = 0u64;
        let fed = run_decoder(
            Path::new("/nonexistent.wav"),
            1_500,
            0,
            &AudioSettings::default(),
            &session,
            &mut stdin,
            &pacer,
            &mut total_samples,
        )
        .await;
        assert_eq!(fed, 0);
        assert_eq!(spawned_pids.lock().unwrap().len(), 0);
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn mp3_encoder_available() -> bool {
        let Ok(output) = std::process::Command::new("ffmpeg").args(["-hide_banner", "-encoders"]).output() else {
            return false;
        };
        String::from_utf8_lossy(&output.stdout).contains("libmp3lame")
    }

    /// Generates one sine WAV next to the test; returns false when the
    /// test must skip because ffmpeg is not installed.
    fn generate_wav(path: &Path, freq_hz: u32, secs: u32) -> bool {
        let status = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg(format!("sine=frequency={freq_hz}:sample_rate=48000"))
            .args(["-t"])
            .arg(secs.to_string())
            .args(["-ac", "2", "-c:a", "pcm_s16le", "-y"])
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        status.is_ok_and(|code| code.success())
    }

    #[cfg(unix)]
    fn pid_alive(pid: u32) -> bool { Path::new(&format!("/proc/{pid}")).exists() }

    #[cfg(not(unix))]
    fn pid_alive(_pid: u32) -> bool { false }

    async fn wait_all_dead(pids: &[u32]) {
        let started = StdInstant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if pids.iter().all(|pid| !pid_alive(*pid)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Collects chunks until `done` accepts the collected vec or the
    /// deadline passes; returns whatever arrived by then.
    async fn collect_until(
        reader: &mut crate::fanout::FanoutReader<Vec<u8>>,
        deadline: Duration,
        mut done: impl FnMut(&[Chunk<Vec<u8>>]) -> bool,
    ) -> Vec<Chunk<Vec<u8>>> {
        let mut collected: Vec<Chunk<Vec<u8>>> = Vec::new();
        let started = StdInstant::now();
        while started.elapsed() < deadline {
            let remaining = deadline.checked_sub(started.elapsed()).unwrap_or(Duration::ZERO);
            match tokio::time::timeout(remaining, reader.recv()).await {
                Ok(Ok(Some(chunk))) => {
                    collected.push(chunk);
                    if done(&collected) {
                        return collected;
                    }
                }
                Ok(Ok(None) | Err(_)) | Err(_) => break,
            }
        }
        collected
    }

    fn distinct_tags(chunks: &[Chunk<Vec<u8>>]) -> Vec<Option<String>> {
        let mut seen: Vec<Option<String>> = Vec::new();
        for chunk in chunks {
            if seen.last() != Some(&chunk.tag) {
                seen.push(chunk.tag.clone());
            }
        }
        seen
    }

    fn test_settings() -> AudioSettings { AudioSettings { bitrate_kbps: 128, ..AudioSettings::default() } }

    #[tokio::test]
    async fn station_streams_mp3_switches_title_and_reaps_every_child() {
        if !ffmpeg_available() || !mp3_encoder_available() {
            eprintln!("ffmpeg unavailable; pipeline integration test skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("a.wav");
        let file_b = dir.path().join("b.wav");
        if !generate_wav(&file_a, 440, 2) || !generate_wav(&file_b, 880, 2) {
            eprintln!("sine WAV generation unavailable; pipeline integration test skipped");
            return;
        }
        let playout = Arc::new(Mutex::new(two_track_playout(epoch_ms_now())));
        let resolver: Arc<dyn CollectionResolver> = Arc::new(two_track_resolver());
        let source: Arc<dyn TrackSource> = Arc::new(StaticTrackSource::new(vec![
            ("a".to_string(), TrackInfo::new(&file_a, "Artist A - Title A", 2_000)),
            ("b".to_string(), TrackInfo::new(&file_b, "Artist B - Title B", 2_000)),
        ]));
        let titles: std::collections::HashMap<&str, &str> =
            [("a", "Artist A - Title A"), ("b", "Artist B - Title B")].into_iter().collect();
        let (first_id, expected_tags): (String, Vec<Option<String>>) = {
            let guard = playout.lock().unwrap();
            let first = guard.items()[0].candidate_id.clone();
            let tags = guard.items().iter().map(|item| Some(titles[item.candidate_id.as_str()].to_string())).collect();
            (first, tags)
        };
        assert_eq!(expected_tags.len(), 2);
        let limiter = TranscodeLimiter::new(2);
        let pipeline = Arc::new(AudioPipeline::new(test_settings(), source, resolver, playout, Some(limiter.clone())));
        let mut reader = pipeline.fanout().subscribe_live();
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig { idle_policy: IdlePolicy::OnDemand, ..SupervisorConfig::default() },
        );
        supervisor.subscribe(&first_id, 0).await.unwrap();
        assert!(supervisor.is_running().await);
        assert_eq!(limiter.available(), 1);
        let chunks = collect_until(&mut reader, Duration::from_secs(20), |chunks| {
            distinct_tags(chunks) == expected_tags && chunks.len() >= 40
        })
        .await;
        supervisor.stop().await;
        assert!(!supervisor.is_running().await);
        // Every chunk is one whole MP3 frame from the first byte on.
        assert_ne!(chunks.len(), 0);
        for chunk in &chunks {
            let header = crate::audio::frames::mp3_frame_header(&chunk.data).unwrap();
            assert_eq!(header.len, chunk.data.len());
            assert_eq!(header.samples, 1152);
        }
        assert_eq!(distinct_tags(&chunks), expected_tags);
        assert!(chunks.len() >= 40);
        let pids = pipeline.spawned_pids();
        assert!(pids.len() >= 3, "encoder plus two decoders: {pids:?}");
        wait_all_dead(&pids).await;
        for pid in &pids {
            assert!(!pid_alive(*pid), "ffmpeg pid {pid} still runs after stop");
        }
        assert_eq!(limiter.available(), 2);
    }

    #[tokio::test]
    async fn missing_file_feeds_silence_then_the_next_track() {
        if !ffmpeg_available() || !mp3_encoder_available() {
            eprintln!("ffmpeg unavailable; pipeline integration test skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.wav");
        if !generate_wav(&good, 660, 2) {
            eprintln!("sine WAV generation unavailable; pipeline integration test skipped");
            return;
        }
        let missing = dir.path().join("does-not-exist.wav");
        let resolver_val = StaticResolver::new(vec![
            PlayoutCandidate::new("missing", 1_000, "Missing"),
            PlayoutCandidate::new("good", 2_000, "Good"),
        ]);
        let playout = Arc::new(Mutex::new(Playout::build_with_horizon(
            &resolver_val,
            AnyEnumerator::chronological(),
            epoch_ms_now(),
            3_000,
        )));
        let resolver: Arc<dyn CollectionResolver> = Arc::new(resolver_val);
        let source: Arc<dyn TrackSource> = Arc::new(StaticTrackSource::new(vec![
            ("missing".to_string(), TrackInfo::new(&missing, "Artist M - Missing", 1_000)),
            ("good".to_string(), TrackInfo::new(&good, "Artist G - Good", 2_000)),
        ]));
        let titles: std::collections::HashMap<&str, &str> =
            [("missing", "Artist M - Missing"), ("good", "Artist G - Good")].into_iter().collect();
        let (first_id, expected_tags): (String, Vec<Option<String>>) = {
            let guard = playout.lock().unwrap();
            let first = guard.items()[0].candidate_id.clone();
            let tags = guard.items().iter().map(|item| Some(titles[item.candidate_id.as_str()].to_string())).collect();
            (first, tags)
        };
        assert_eq!(expected_tags.len(), 2);
        let pipeline = AudioPipeline::new(test_settings(), source, resolver, playout, None);
        let mut reader = pipeline.fanout().subscribe_live();
        let handle = pipeline.start(&first_id, 0, None).await.unwrap();
        assert!(handle.encoder_pid().is_some());
        let chunks = collect_until(&mut reader, Duration::from_secs(20), |chunks| {
            distinct_tags(chunks) == expected_tags
                && chunks.len() >= 30
                && chunks.iter().filter(|chunk| chunk.tag.as_deref() == Some("Artist M - Missing")).count() >= 5
        })
        .await;
        pipeline.stop(handle).await;
        // The missing track still produced its silent slot as valid
        // MP3 frames under its own title before the good track began.
        let silent = chunks.iter().filter(|chunk| chunk.tag.as_deref() == Some("Artist M - Missing")).count();
        assert!(silent >= 5, "silent slot frames: {silent}");
        assert!(
            chunks.iter().any(|chunk| chunk.tag.as_deref() == Some("Artist G - Good")),
            "no good-track chunk arrived; tags={:?} chunks={}",
            distinct_tags(&chunks),
            chunks.len()
        );
        assert_eq!(distinct_tags(&chunks), expected_tags);
        for chunk in &chunks {
            assert!(crate::audio::frames::mp3_frame_header(&chunk.data).is_some());
        }
        let pids = pipeline.spawned_pids();
        assert_ne!(pids.len(), 0);
        wait_all_dead(&pids).await;
        for pid in &pids {
            assert!(!pid_alive(*pid), "ffmpeg pid {pid} still runs after stop");
        }
    }

    #[tokio::test]
    async fn feeder_reports_each_item_start_to_the_hook() {
        if !ffmpeg_available() || !mp3_encoder_available() {
            eprintln!("ffmpeg unavailable; pipeline integration test skipped");
            return;
        }
        // Missing files feed silence, so the test needs no decoders
        // and no generated audio; only the encoder runs.
        let resolver =
            StaticResolver::new(vec![PlayoutCandidate::new("a", 600, "A"), PlayoutCandidate::new("b", 600, "B")]);
        let playout = Arc::new(Mutex::new(Playout::build_with_horizon(
            &resolver,
            AnyEnumerator::chronological(),
            epoch_ms_now(),
            1_200,
        )));
        let (first_id, second_id) = {
            let guard = playout.lock().unwrap();
            assert_eq!(guard.items().len(), 2, "horizon holds exactly the two items");
            (guard.items()[0].candidate_id.clone(), guard.items()[1].candidate_id.clone())
        };
        let resolver: Arc<dyn CollectionResolver> = Arc::new(resolver);
        let source: Arc<dyn TrackSource> = Arc::new(StaticTrackSource::new(vec![
            ("a".to_string(), TrackInfo::new("/nonexistent/a.wav", "Artist A - Title A", 600)),
            ("b".to_string(), TrackInfo::new("/nonexistent/b.wav", "Artist B - Title B", 600)),
        ]));
        let pipeline = AudioPipeline::new(test_settings(), source, resolver, playout, None);
        let events = Arc::new(std::sync::Mutex::new(Vec::<(String, u64)>::new()));
        let recorded = Arc::clone(&events);
        pipeline.set_transition_hook(Arc::new(move |_session_id, candidate_id, offset_ms, _start_utc_ms| {
            recorded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((candidate_id, offset_ms));
        }));
        let handle = pipeline.start(&first_id, 0, None).await.unwrap();
        let started = StdInstant::now();
        while started.elapsed() < Duration::from_secs(15) {
            if events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        pipeline.stop(handle).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let events = events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        // The feeder extends the schedule past the initial horizon,
        // so a third start can land before the poll notices the
        // second; assert the exact expected prefix.
        assert_eq!(
            events.into_iter().take(2).collect::<Vec<_>>(),
            vec![(first_id, 0), (second_id, 0)],
            "feeder reports each item start in order at offset zero"
        );
    }

    /// An encoder stand-in that stays alive until the gate file
    /// named by `TULIPROX_TEST_ENCODER_GATE` appears, then exits.
    /// Tests release the gate only after subscription installed the
    /// session, so the exit cannot race the install check.
    #[cfg(unix)]
    fn gated_encoder_script(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("gated-encoder.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nwhile [ ! -e \"$TULIPROX_TEST_ENCODER_GATE\" ]; do sleep 0.02; done\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dead_encoder_exits_and_stops_immediately() {
        let directory = tempfile::tempdir().unwrap();
        let gate = directory.path().join("encoder-gate");
        std::env::set_var("TULIPROX_TEST_ENCODER_GATE", &gate);
        let resolver = StaticResolver::new(vec![PlayoutCandidate::new("a", 2_000, "A")]);
        let playout =
            Arc::new(Mutex::new(Playout::build_with_horizon(&resolver, AnyEnumerator::chronological(), 0, 2_000)));
        let resolver: Arc<dyn CollectionResolver> = Arc::new(resolver);
        let source: Arc<dyn TrackSource> =
            Arc::new(StaticTrackSource::new(vec![("a".to_string(), TrackInfo::new("/nonexistent/a.wav", "A", 2_000))]));
        let settings = AudioSettings {
            ffmpeg_path: gated_encoder_script(directory.path()),
            stall_timeout: Duration::from_secs(30),
            stop_timeout: Duration::from_secs(5),
            ..AudioSettings::default()
        };
        let pipeline = Arc::new(AudioPipeline::new(settings, source, resolver, playout, None));
        let mut reader = pipeline.fanout().subscribe_live();
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig {
                idle_policy: IdlePolicy::KeepRunning,
                backoff_base: Duration::from_millis(20),
                backoff_cap: Duration::from_millis(40),
                ..SupervisorConfig::default()
            },
        );
        let sup_weak = Arc::downgrade(&supervisor);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(sup) = sup_weak.upgrade() {
                tokio::spawn(async move { sup.report_failure_for(session_id).await });
            }
        }));
        supervisor.subscribe("a", 0).await.unwrap();
        assert!(supervisor.is_running().await);

        // Release the encoder only after the session is installed.
        std::fs::write(&gate, b"").unwrap();
        let started = StdInstant::now();
        while started.elapsed() < Duration::from_secs(2) {
            if !supervisor.is_running().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!supervisor.is_running().await, "dead encoder must notify supervisor");
        let end = tokio::time::timeout(Duration::from_secs(2), reader.recv()).await.expect("fanout must not hang");
        assert_eq!(end, Ok(None), "dead encoder must close fanout for connected listeners");

        // Exact retry timing is covered by the paused-clock supervisor
        // tests. Remove the gate before the retry can start another
        // encoder, then subscribe until the retry succeeds (bounded
        // polling, no fixed-interval assumption), reopening the fanout.
        std::fs::remove_file(&gate).unwrap();
        let retry_deadline = StdInstant::now() + Duration::from_secs(2);
        loop {
            match supervisor.subscribe("a", 0).await {
                Ok(()) => break,
                Err(crate::supervisor::SupervisorError::Backoff { .. }) if StdInstant::now() < retry_deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("retry subscribe must succeed within the deadline: {error:?}"),
            }
        }
        assert!(supervisor.is_running().await, "second session is installed and running");
        let mut next_reader = pipeline.fanout().subscribe_live();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), next_reader.recv()).await.is_err(),
            "the reopened fanout stays open while the encoder runs"
        );
        std::fs::write(&gate, b"").unwrap();
        supervisor.stop().await;
    }

    #[tokio::test]
    async fn session_signal_stop_before_wait_never_loses_wakeup() {
        let session = Session::new();
        session.signal_stop();
        assert!(session.stop_requested());
        tokio::time::timeout(Duration::from_millis(50), session.wait_stop())
            .await
            .expect("wait_stop must resolve immediately after signal_stop");
        tokio::time::timeout(Duration::from_millis(50), session.wait_halt())
            .await
            .expect("wait_halt must resolve immediately after signal_stop");

        let session2 = Session::new();
        session2.mark_encoder_done();
        assert!(session2.encoder_finished());
        tokio::time::timeout(Duration::from_millis(50), session2.wait_halt())
            .await
            .expect("wait_halt must resolve immediately after mark_encoder_done");
    }

    #[test]
    fn session_position_tracks_the_fed_offset_and_caps_at_the_item_end() {
        let session = Session::new();
        assert_eq!(session.position(), None);
        session.record_item_start(4_800, "a", 1_000, 100_000, Some(1_700_000_000_000));
        session.set_fed_samples(4_800 + 48 * 2_000);
        assert_eq!(session.position(), Some(("a".to_string(), 3_000, Some(1_700_000_000_000))));
        session.set_fed_samples(4_800 + 48 * 200_000);
        assert_eq!(session.position(), Some(("a".to_string(), 100_000, Some(1_700_000_000_000))));
        session.clear_current_item();
        assert_eq!(session.position(), None);
    }

    #[test]
    fn clear_current_item_if_ended_keeps_the_lead_adjusted_tail() {
        let session = Session::new();
        session.set_lead_samples(96_000);
        session.record_item_start(4_800, "a", 1_000, 100_000, Some(1_700_000_000_000));
        // Feeder exhausted the track and fed 1 s past its end, but
        // playback (fed - lead) is still inside the final second.
        let fed_inside_tail = 4_800 + 48 * 100_000 + 48_000;
        session.set_fed_samples(fed_inside_tail);
        assert!(!session.clear_current_item_if_ended(fed_inside_tail), "the tail still plays");
        assert_eq!(
            session.position(),
            Some(("a".to_string(), 100_000, Some(1_700_000_000_000))),
            "position caps at the item duration through the tail"
        );
        // Once playback reaches the item end the item clears.
        let fed_at_end = 4_800 + 48 * 100_000 + 96_000;
        assert!(session.clear_current_item_if_ended(fed_at_end), "the ended item clears");
        assert_eq!(session.position(), None);
    }

    #[test]
    fn decoder_read_deadline_is_the_earlier_of_chunk_and_stall() {
        let base = Instant::now();
        let lead = Duration::from_secs(2);
        let chunk = base + lead + crate::audio::frames::samples_duration(PCM_CHUNK_SAMPLES, SAMPLE_RATE);
        assert_eq!(decoder_read_deadline(base, Duration::from_secs(5), lead), chunk);
        assert_eq!(
            decoder_read_deadline(base, Duration::from_millis(500), lead),
            base + Duration::from_millis(500),
            "a stall bound inside the lead wins"
        );
    }

    #[test]
    fn session_position_subtracts_the_pacer_lead() {
        // The feeder runs 2 s ahead of real time, so samples inside
        // the lead window must not count as played yet.
        let session = Session::new();
        session.set_lead_samples(96_000);
        session.record_item_start(4_800, "a", 1_000, 100_000, Some(1_700_000_000_000));
        session.set_fed_samples(4_800 + 48 * 1_000);
        assert_eq!(session.position(), Some(("a".to_string(), 1_000, Some(1_700_000_000_000))));
        session.set_fed_samples(4_800 + 96_000 + 48 * 2_000);
        assert_eq!(session.position(), Some(("a".to_string(), 3_000, Some(1_700_000_000_000))));
        session.set_fed_samples(4_800 + 96_000 + 48 * 200_000);
        assert_eq!(session.position(), Some(("a".to_string(), 100_000, Some(1_700_000_000_000))));
    }

    #[test]
    fn session_position_selects_item_containing_lead_adjusted_position() {
        let session = Session::new();
        session.set_lead_samples(96_000);
        session.record_item_start(4_800, "a", 1_000, 100_000, Some(1_700_000_000_000));
        let b_start = 4_800 + 48 * 100_000;
        session.record_item_start(b_start, "b", 500, 200_000, Some(1_700_000_100_000));
        // Feeder is 1 s into B, but playback (fed - lead) is still 1 s before A's end.
        session.set_fed_samples(b_start + 48 * 1_000);
        assert_eq!(
            session.position(),
            Some(("a".to_string(), 101_000 - 1_000, Some(1_700_000_000_000))),
            "lead-adjusted position still belongs to A"
        );
        // Once playback reaches B, B reports as usual.
        session.set_fed_samples(b_start + 96_000 + 48 * 2_000);
        assert_eq!(session.position(), Some(("b".to_string(), 2_500, Some(1_700_000_100_000))));
    }

    #[test]
    fn session_title_at_prunes_obsolete_transitions() {
        let session = Session::new();
        session.record_transition(0, "T0");
        session.record_transition(1_000, "T1000");
        session.record_transition(2_000, "T2000");
        session.record_transition(3_000, "T3000");
        session.record_transition(4_000, "T4000");

        assert_eq!(session.title_at(2_500, 3_500).as_deref(), Some("T3000"));
        assert_eq!(session.transitions_len(), 2, "obsolete transitions before active item must be pruned");
        assert_eq!(session.title_at(3_500, 4_500).as_deref(), Some("T4000"));
        assert_eq!(session.transitions_len(), 1);
    }

    #[test]
    fn oversized_titles_are_capped_before_they_reach_the_fanout_ring() {
        use crate::audio::icy::MAX_TITLE_BYTES;
        let session = Session::new();
        let huge = "x".repeat(200_000);
        session.record_transition(0, &huge);
        let stored = session.title_at(0, 1_152).expect("transition title");
        assert_eq!(stored.len(), MAX_TITLE_BYTES, "recorded transition title is capped at the ICY bound");
        assert_eq!(
            format_track_title("artist", &huge).len(),
            MAX_TITLE_BYTES,
            "formatted display title is capped at the ICY bound"
        );
        assert_eq!(format_track_title(&huge, "title").len(), MAX_TITLE_BYTES, "an oversized artist side is capped too");
    }

    #[tokio::test]
    async fn feeder_extends_past_initial_horizon_without_streaming_silence() {
        if !ffmpeg_available() || !mp3_encoder_available() {
            eprintln!("ffmpeg unavailable; pipeline integration test skipped");
            return;
        }
        let resolver =
            StaticResolver::new(vec![PlayoutCandidate::new("a", 500, "A"), PlayoutCandidate::new("b", 500, "B")]);
        let playout = Arc::new(Mutex::new(Playout::build_with_horizon(
            &resolver,
            AnyEnumerator::chronological(),
            epoch_ms_now(),
            1_000,
        )));
        let first_id = {
            let guard = playout.lock().unwrap();
            assert_eq!(guard.items().len(), 2, "initial horizon holds two 500 ms tracks");
            guard.items()[0].candidate_id.clone()
        };
        let resolver: Arc<dyn CollectionResolver> = Arc::new(resolver);
        let source: Arc<dyn TrackSource> = Arc::new(StaticTrackSource::new(vec![
            ("a".to_string(), TrackInfo::new("/nonexistent/a.wav", "Artist A - Title A", 500)),
            ("b".to_string(), TrackInfo::new("/nonexistent/b.wav", "Artist B - Title B", 500)),
        ]));
        let pipeline = AudioPipeline::new(test_settings(), source, resolver, playout, None);
        let events = Arc::new(std::sync::Mutex::new(Vec::<(String, u64)>::new()));
        let recorded = Arc::clone(&events);
        pipeline.set_transition_hook(Arc::new(move |_session_id, candidate_id, offset_ms, _start_utc_ms| {
            recorded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((candidate_id, offset_ms));
        }));
        let handle = pipeline.start(&first_id, 0, None).await.unwrap();
        let started = StdInstant::now();
        while started.elapsed() < Duration::from_secs(6) {
            if events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        pipeline.stop(handle).await;
        let events = events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        assert_eq!(
            events.into_iter().take(4).collect::<Vec<_>>(),
            vec![("a".to_string(), 0), ("b".to_string(), 0), ("a".to_string(), 0), ("b".to_string(), 0)],
            "feeder must extend playout past its initial horizon instead of stalling on silence"
        );
    }

    #[test]
    fn feeder_cursor_stays_retryable_after_an_empty_lookup() {
        use crate::playout::{PlayoutData, PlayoutItem};
        let resolver = StaticResolver::default();
        let playout = Mutex::new(Playout::build_with_horizon(&resolver, AnyEnumerator::chronological(), 0, 1_000));
        let source = StaticTrackSource::new(vec![("a".to_string(), TrackInfo::new("/a.wav", "A", 100_000))]);
        let now = epoch_ms_now();
        let mut cursor = FeederCursor::AtUtcMs(now);
        assert!(next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).is_none());
        assert!(
            matches!(cursor, FeederCursor::AtUtcMs(_)),
            "an empty lookup must leave the cursor retryable, not exhausted"
        );
        // Items appearing later must be picked up by the retry loop.
        let data = PlayoutData {
            anchor_utc_ms: now,
            horizon_ms: 200_000,
            items: vec![PlayoutItem { candidate_id: "a".to_string(), start_utc_ms: now, duration_ms: 100_000 }],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![PlayoutCandidate::new("a", 100_000, "A")];
        *playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Playout::from_data(data, &collection);
        let retry_resolver = StaticResolver::new(collection);
        let item = next_feeder_item(&playout, &source, &retry_resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(item.candidate_id, "a");
    }

    #[test]
    fn feeder_start_at_zero_offset_does_not_jump_past_lead_to_future_slot() {
        use crate::playout::{PlayoutData, PlayoutItem};
        let now = epoch_ms_now();
        let data = PlayoutData {
            anchor_utc_ms: now - 10,
            horizon_ms: 60_000,
            items: vec![
                PlayoutItem { candidate_id: "x".to_string(), start_utc_ms: now - 10, duration_ms: 10_000 },
                PlayoutItem { candidate_id: "y".to_string(), start_utc_ms: now + 9_990, duration_ms: 10_000 },
                PlayoutItem { candidate_id: "x".to_string(), start_utc_ms: now + 30_000, duration_ms: 20_000 },
            ],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![PlayoutCandidate::new("x", 10_000, "X"), PlayoutCandidate::new("y", 10_000, "Y")];
        let playout = Mutex::new(Playout::from_data(data, &collection));
        let source = StaticTrackSource::new(vec![
            ("x".to_string(), TrackInfo::new("/x.wav", "X", 10_000)),
            ("y".to_string(), TrackInfo::new("/y.wav", "Y", 10_000)),
        ]);
        let resolver = StaticResolver::new(collection);
        let mut cursor = FeederCursor::Start { candidate_id: "x".to_string(), offset_ms: 0, start_utc_ms: None };
        let first = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(first.duration_ms, 10_000);
        let second = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(second.candidate_id, "y");
    }

    #[test]
    fn feeder_start_at_zero_with_a_repeat_inside_the_lead() {
        use crate::playout::{PlayoutData, PlayoutItem};
        // Cold start just past X1's start (spawn latency): X1 is
        // the requested occurrence, Y and a second X follow inside
        // the lead window. The feeder must still play X1, then Y.
        let now = epoch_ms_now();
        let data = PlayoutData {
            anchor_utc_ms: now - 100,
            horizon_ms: 60_000,
            items: vec![
                PlayoutItem { candidate_id: "x".to_string(), start_utc_ms: now - 100, duration_ms: 1_000 },
                PlayoutItem { candidate_id: "y".to_string(), start_utc_ms: now + 900, duration_ms: 500 },
                PlayoutItem { candidate_id: "x".to_string(), start_utc_ms: now + 1_400, duration_ms: 20_000 },
            ],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![PlayoutCandidate::new("x", 1_000, "X"), PlayoutCandidate::new("y", 500, "Y")];
        let playout = Mutex::new(Playout::from_data(data, &collection));
        let source = StaticTrackSource::new(vec![
            ("x".to_string(), TrackInfo::new("/x.wav", "X", 20_000)),
            ("y".to_string(), TrackInfo::new("/y.wav", "Y", 500)),
        ]);
        let resolver = StaticResolver::new(collection);
        let mut cursor =
            FeederCursor::Start { candidate_id: "x".to_string(), offset_ms: 0, start_utc_ms: Some(now - 100) };
        let first = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(first.candidate_id, "x");
        assert_eq!(first.duration_ms, 1_000, "the requested first x must play, not the repeat inside the lead");
        assert_eq!(first.start_utc_ms, Some(now - 100));
        let second = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(second.candidate_id, "y", "y after the first x must not be skipped");
        // The boundary direction: an explicit occurrence for the
        // second x joins that slot directly.
        let mut boundary =
            FeederCursor::Start { candidate_id: "x".to_string(), offset_ms: 0, start_utc_ms: Some(now + 1_400) };
        let joined = next_feeder_item(&playout, &source, &resolver, &mut boundary, 2_000).unwrap();
        assert_eq!(joined.duration_ms, 20_000, "the boundary occurrence must join the second x");
    }

    #[test]
    fn feeder_start_missing_candidate_queries_live_playout_immediately() {
        use crate::playout::{PlayoutData, PlayoutItem};
        let now = epoch_ms_now();
        let data = PlayoutData {
            anchor_utc_ms: now - 500,
            horizon_ms: 200_000,
            items: vec![PlayoutItem { candidate_id: "a".to_string(), start_utc_ms: now - 500, duration_ms: 100_000 }],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let collection = vec![PlayoutCandidate::new("a", 100_000, "A")];
        let playout = Mutex::new(Playout::from_data(data, &collection));
        let source = StaticTrackSource::new(vec![("a".to_string(), TrackInfo::new("/a.wav", "A", 100_000))]);
        let resolver = StaticResolver::new(collection);
        let mut cursor = FeederCursor::Start { candidate_id: "deleted".to_string(), offset_ms: 0, start_utc_ms: None };
        let item = next_feeder_item(&playout, &source, &resolver, &mut cursor, 2_000).unwrap();
        assert_eq!(item.candidate_id, "a");
        assert!(item.offset_ms >= 500);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn dropping_spawned_aborts_stderr_task() {
        struct SignalOnDrop(Arc<AtomicBool>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let child = Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let aborted = Arc::new(AtomicBool::new(false));
        let task_flag = Arc::clone(&aborted);
        let stderr_task = tokio::spawn(async move {
            let _guard = SignalOnDrop(task_flag);
            tokio::time::sleep(Duration::from_secs(3_600)).await;
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let spawned = Spawned { child, stdin: None, stdout: None, stderr_tail: shared_vec(), stderr_task };
        drop(spawned);
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(aborted.load(Ordering::SeqCst), "dropping Spawned must abort stderr_task");
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn empty_schedule_silence_clears_stale_icy_title() {
        let mut cat = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdin = cat.stdin.take().unwrap();
        let resolver_val = StaticResolver::default();
        let now = epoch_ms_now();
        let data = crate::playout::PlayoutData {
            anchor_utc_ms: now,
            horizon_ms: 200,
            items: vec![crate::playout::PlayoutItem {
                candidate_id: "a".to_string(),
                start_utc_ms: now,
                duration_ms: 200,
            }],
            enumerator: crate::enumerator::EnumeratorState::Chronological { position: 0 },
        };
        let playout = Arc::new(Mutex::new(Playout::from_data(data, &[])));
        let resolver: Arc<dyn CollectionResolver> = Arc::new(resolver_val);
        let source: Arc<dyn TrackSource> = Arc::new(StaticTrackSource::new(vec![(
            "a".to_string(),
            TrackInfo::new("/nonexistent/a.wav", "Artist A - Title A", 200),
        )]));
        let settings = AudioSettings {
            ffmpeg_path: PathBuf::from("/nonexistent/ffmpeg"),
            lead: Duration::ZERO,
            ..AudioSettings::default()
        };
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            stdin,
            playout,
            source,
            resolver,
            "a".to_string(),
            0,
            None,
            settings,
            Arc::clone(&session),
            0,
            None,
        ));
        for _ in 0..80 {
            tokio::time::advance(Duration::from_millis(20)).await;
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        }
        session.signal_stop();
        feeder.await.unwrap();
        assert_eq!(session.transitions_len(), 2, "empty silence loop must record empty title once");
        let track_samples = 200 * u64::from(SAMPLE_RATE) / 1000;
        assert_eq!(session.title_at(0, 1152).as_deref(), Some("Artist A - Title A"));
        assert_eq!(
            session.title_at(track_samples, track_samples + 1152).as_deref(),
            Some(""),
            "empty schedule silence must emit empty ICY title transition"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feed_silence_writes_exact_zero_pcm_across_multi_and_partial_chunks() {
        let mut cat = Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = cat.stdin.take().unwrap();
        let mut stdout = cat.stdout.take().unwrap();
        let pacer = Pacer::new(Instant::now(), Duration::from_secs(10), SAMPLE_RATE);
        let session = Session::new();
        let mut total_samples = 0u64;
        let samples = PCM_CHUNK_SAMPLES + 123;
        assert!(feed_silence(&mut stdin, samples, &pacer, &mut total_samples, &session).await);
        assert_eq!(total_samples, samples);
        drop(stdin);
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, vec![0u8; usize::try_from(samples).unwrap() * BYTES_PER_SAMPLE]);
        let _ = cat.wait().await;
    }
}
