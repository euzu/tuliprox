//! Supervised TV encoder worker.
//!
//! [`TvHlsPipeline`] implements [`Pipeline`] for one channel. Each
//! start cleans the channel directory, plans the chunk sequence
//! from the playout snapshot, and spawns one worker task. The
//! worker runs one ffmpeg process per chunk (see [`super::encoder`]),
//! registers every closed segment into the shared [`HlsOrigin`]
//! from the segmenter's temporary playlist, and paces chunk starts
//! against the wall clock (see the module doc of [`super`]). Stop
//! signals the worker, joins it, reaps every child, and removes the
//! channel directory.

use super::{
    build_ffmpeg_args_with_options, clean_channel_dir, pace_wait_ms, parse_ffmpeg_playlist, parse_segment_index,
    remove_channel_dir, ChunkPlan, HlsOrigin, SegmentRecord, TvHlsSettings, TvHwaccel,
};
use crate::{
    limits::{TranscodeLimiter, TranscodePermit},
    process_util::{log_stderr_tail, shared_vec, spawn_stderr_drain, SessionCore, SharedVec},
    supervisor::{Pipeline, PipelineError, SupervisorError},
    tv::{TvItemKind, TvPlayout, TvPlayoutItem, SLATE_CANDIDATE_ID},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::watch,
    task::JoinHandle,
    time::Instant,
};

/// `PipelineError` message of a saturated transcode limit. The
/// viewer route turns it into a 503 with `Retry-After`.
pub const SATURATED_MESSAGE: &str = "transcode limit saturated";

/// True when a pipeline start failed only because the global
/// transcode limit was saturated.
pub fn is_saturated(error: &PipelineError) -> bool { error.0 == SATURATED_MESSAGE }

/// True when a supervisor error carries the saturation failure.
pub fn is_saturation_error(error: &SupervisorError) -> bool {
    matches!(error, SupervisorError::Pipeline(inner) if is_saturated(inner))
}

/// One playable video file behind a candidate id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvVideoInfo {
    pub path: PathBuf,
    pub title: String,
    pub duration_ms: u64,
}

impl TvVideoInfo {
    pub fn new(path: impl Into<PathBuf>, title: impl Into<String>, duration_ms: u64) -> Self {
        Self { path: path.into(), title: title.into(), duration_ms }
    }
}

/// Resolves candidate ids to playable video files. Hosts implement
/// this over their library; tests and fixed catalogs use
/// [`StaticTvVideoSource`].
pub trait TvVideoSource: Send + Sync {
    fn video(&self, candidate_id: &str) -> Option<TvVideoInfo>;
}

/// Video source over a fixed candidate map.
#[derive(Debug, Clone, Default)]
pub struct StaticTvVideoSource {
    videos: HashMap<String, TvVideoInfo>,
}

impl StaticTvVideoSource {
    pub fn new(entries: Vec<(impl Into<String>, TvVideoInfo)>) -> Self {
        Self { videos: entries.into_iter().map(|(id, info)| (id.into(), info)).collect() }
    }
}

impl TvVideoSource for StaticTvVideoSource {
    fn video(&self, candidate_id: &str) -> Option<TvVideoInfo> { self.videos.get(candidate_id).cloned() }
}

/// One scheduled playout item pulled dynamically by the encoder worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvPlayoutItemPlan {
    pub candidate_id: String,
    pub is_slate: bool,
    pub duration_ms: u64,
    pub offset_ms: u64,
    pub end_utc_ms: Option<u64>,
    pub start_utc_ms: Option<u64>,
}

/// Resolves scheduled items dynamically across the playout horizon.
/// Hosts implement this over a shared, extensible [`TvPlayout`]; tests
/// and static snapshots use [`TvPlayout`] directly.
pub trait TvPlayoutSource: Send + Sync {
    fn initial_item(
        &self,
        start_id: &str,
        start_offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Option<TvPlayoutItemPlan>;
    fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan>;
}

/// Index of the slot a worker start joins. A boundary restart
/// fires one lead ahead of the new item, so at offset 0 the slot
/// whose start is nearest wins: the upcoming slot when the start
/// is imminent, the covering slot when it just began. With an
/// offset the covering slot wins.
fn initial_item_index(items: &[TvPlayoutItem], start_id: &str, start_offset_ms: u64, now_ms: u64) -> Option<usize> {
    let covering = items
        .iter()
        .position(|item| item.candidate_id == start_id && item.start_utc_ms <= now_ms && now_ms < item.end_utc_ms());
    let upcoming = items.iter().position(|item| item.candidate_id == start_id && item.start_utc_ms >= now_ms);
    let picked = if start_offset_ms == 0 {
        match (covering, upcoming) {
            (Some(covering_index), Some(upcoming_index)) => {
                let covering_distance = now_ms.saturating_sub(items[covering_index].start_utc_ms);
                let upcoming_distance = items[upcoming_index].start_utc_ms.saturating_sub(now_ms);
                if upcoming_distance <= covering_distance {
                    Some(upcoming_index)
                } else {
                    Some(covering_index)
                }
            }
            (covering_index, upcoming_index) => upcoming_index.or(covering_index),
        }
    } else {
        covering.or(upcoming)
    };
    picked
        .or_else(|| items.iter().position(|item| item.candidate_id == start_id && now_ms < item.end_utc_ms()))
        .or_else(|| items.iter().rposition(|item| item.candidate_id == start_id))
}

impl TvPlayoutSource for TvPlayout {
    fn initial_item(
        &self,
        start_id: &str,
        start_offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Option<TvPlayoutItemPlan> {
        let now_ms = epoch_ms_now();
        let items = self.items();
        // An explicit occurrence wins outright; the nearest-slot
        // guess below replays the covering slot when a boundary
        // restart joins the next slot of the same candidate.
        let index = start_utc_ms
            .and_then(|start| items.iter().position(|item| item.candidate_id == start_id && item.start_utc_ms == start))
            .or_else(|| initial_item_index(items, start_id, start_offset_ms, now_ms))?;
        let item = &items[index];
        Some(TvPlayoutItemPlan {
            candidate_id: item.candidate_id.clone(),
            is_slate: item.kind == TvItemKind::Slate || item.candidate_id == SLATE_CANDIDATE_ID,
            duration_ms: item.duration_ms,
            offset_ms: start_offset_ms,
            end_utc_ms: Some(item.end_utc_ms()),
            start_utc_ms: Some(item.start_utc_ms),
        })
    }

    fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
        let (item, offset_ms) = self.item_at(cursor_ms).or_else(|| {
            self.items()
                .iter()
                .find(|item| item.end_utc_ms() > cursor_ms)
                .map(|item| (item, cursor_ms.saturating_sub(item.start_utc_ms)))
        })?;
        Some(TvPlayoutItemPlan {
            candidate_id: item.candidate_id.clone(),
            is_slate: item.kind == TvItemKind::Slate || item.candidate_id == SLATE_CANDIDATE_ID,
            duration_ms: item.duration_ms,
            offset_ms,
            end_utc_ms: Some(item.end_utc_ms()),
            start_utc_ms: Some(item.start_utc_ms),
        })
    }
}

/// One scheduled item in worker order. `path` is `None` for slate
/// spans: slate items, unknown candidates, and files that do not
/// exist on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeqItem {
    candidate_id: String,
    path: Option<PathBuf>,
    duration_ms: u64,
    offset_ms: u64,
    start_utc_ms: Option<u64>,
}

fn epoch_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Media path of one video, canonicalized so a relative path
/// keeps resolving after the chunk process changes into the
/// channel directory.
fn existing_path(info: &TvVideoInfo) -> Option<PathBuf> {
    info.path.is_file().then(|| std::fs::canonicalize(&info.path).unwrap_or_else(|_| info.path.clone()))
}

/// Absolutizes a path that carries a separator. A bare program
/// name stays a PATH lookup; a relative path with a separator
/// resolves against the process directory, not the channel
/// directory the chunk process runs in.
fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let has_separator = path.parent().is_some_and(|parent| !parent.as_os_str().is_empty());
    if !has_separator {
        return path.to_path_buf();
    }
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
}

/// True when a chunk span cannot hold one output frame: the
/// segmenter writes no segment for it, so running ffmpeg would
/// only look like an encoder failure.
fn chunk_below_frame(take_ms: u64, fps: u32) -> bool { fps > 0 && take_ms < 1000u64.div_ceil(u64::from(fps)) }

enum WorkerCursor {
    Start { candidate_id: String, offset_ms: u64, start_utc_ms: Option<u64> },
    AtUtcMs(u64),
    Exhausted,
}

fn resolve_seq_item(plan: TvPlayoutItemPlan, source: &dyn TvVideoSource) -> SeqItem {
    let path =
        if plan.is_slate { None } else { source.video(&plan.candidate_id).and_then(|info| existing_path(&info)) };
    SeqItem {
        candidate_id: plan.candidate_id,
        path,
        duration_ms: plan.duration_ms,
        offset_ms: plan.offset_ms,
        start_utc_ms: plan.start_utc_ms,
    }
}

fn next_worker_item(
    playout: &dyn TvPlayoutSource,
    source: &dyn TvVideoSource,
    cursor: &mut WorkerCursor,
) -> Option<SeqItem> {
    match std::mem::replace(cursor, WorkerCursor::Exhausted) {
        WorkerCursor::Start { candidate_id, offset_ms, start_utc_ms } => {
            if let Some(plan) = playout.initial_item(&candidate_id, offset_ms, start_utc_ms) {
                if let Some(end_utc_ms) = plan.end_utc_ms {
                    *cursor = WorkerCursor::AtUtcMs(end_utc_ms);
                }
                Some(resolve_seq_item(plan, source))
            } else {
                source.video(&candidate_id).map(|info| SeqItem {
                    candidate_id,
                    path: existing_path(&info),
                    duration_ms: info.duration_ms,
                    offset_ms,
                    start_utc_ms: None,
                })
            }
        }
        WorkerCursor::AtUtcMs(cursor_ms) => {
            let plan = playout.item_after(cursor_ms)?;
            if let Some(end_utc_ms) = plan.end_utc_ms.filter(|end| *end > cursor_ms) {
                *cursor = WorkerCursor::AtUtcMs(end_utc_ms);
            }
            Some(resolve_seq_item(plan, source))
        }
        WorkerCursor::Exhausted => None,
    }
}

/// Builds the worker sequence from the playout snapshot at start
/// time: the item covering now first (with the start offset), then
/// every following item at offset zero. Slate items and items
/// whose file is missing resolve to `path: None` and play the
/// generated slate for their span. Without a playout match, the
/// single start candidate from the source plays once.
#[cfg(test)]
fn build_sequence(
    playout: &TvPlayout,
    source: &dyn TvVideoSource,
    start_id: &str,
    start_offset_ms: u64,
) -> Vec<SeqItem> {
    let now_ms = epoch_ms_now();
    let items = playout.items();
    let start_index = initial_item_index(items, start_id, start_offset_ms, now_ms);
    let Some(index) = start_index else {
        return match source.video(start_id) {
            Some(info) => {
                vec![SeqItem {
                    candidate_id: start_id.to_string(),
                    path: existing_path(&info),
                    duration_ms: info.duration_ms,
                    offset_ms: start_offset_ms,
                    start_utc_ms: None,
                }]
            }
            None => Vec::new(),
        };
    };
    items[index..]
        .iter()
        .enumerate()
        .map(|(pos, item)| {
            let path = if item.kind == TvItemKind::Slate || item.candidate_id == SLATE_CANDIDATE_ID {
                None
            } else {
                source.video(&item.candidate_id).and_then(|info| existing_path(&info))
            };
            SeqItem {
                candidate_id: item.candidate_id.clone(),
                path,
                duration_ms: item.duration_ms,
                offset_ms: if pos == 0 { start_offset_ms } else { 0 },
                start_utc_ms: Some(item.start_utc_ms),
            }
        })
        .collect()
}

/// Splits one item into media chunks of at most `chunk_ms` (0 means
/// one chunk for the item), advancing `timeline_ms`.
fn plan_item_chunks(item: &SeqItem, chunk_ms: u64, timeline_ms: &mut u64) -> Vec<ChunkPlan> {
    let mut chunks = Vec::new();
    let span = item.duration_ms.saturating_sub(item.offset_ms);
    if span == 0 {
        return chunks;
    }
    let step = if chunk_ms == 0 { span } else { chunk_ms.max(1) };
    let mut taken: u64 = 0;
    while taken < span {
        let take = step.min(span - taken);
        chunks.push(ChunkPlan {
            candidate_id: item.candidate_id.clone(),
            source_path: item.path.clone(),
            seek_ms: item.offset_ms.saturating_add(taken),
            take_ms: take,
            ts_offset_ms: *timeline_ms,
            discontinuity: taken == 0 && *timeline_ms > 0,
            first_in_item: taken == 0,
        });
        taken = taken.saturating_add(take);
        *timeline_ms = (*timeline_ms).saturating_add(take);
    }
    chunks
}

/// Splits the sequence into media chunks of at most `chunk_ms`
/// (0 means one chunk per item). Offsets continue exactly: each
/// chunk starts where the previous one ended on the output
/// timeline, and the first chunk of every item after the first
/// carries the discontinuity flag.
#[cfg(test)]
fn plan_chunks(sequence: &[SeqItem], chunk_ms: u64) -> Vec<ChunkPlan> {
    let mut chunks = Vec::new();
    let mut timeline_ms: u64 = 0;
    for item in sequence {
        chunks.extend(plan_item_chunks(item, chunk_ms, &mut timeline_ms));
    }
    chunks
}

struct Session {
    core: SessionCore,
    exited_tx: watch::Sender<bool>,
    exited_rx: watch::Receiver<bool>,
    /// Chunk the worker is encoding. `PauseOnIdle` reads the
    /// live position from it at idle stop.
    current_item: Mutex<Option<CurrentChunk>>,
}

impl std::ops::Deref for Session {
    type Target = SessionCore;

    fn deref(&self) -> &Self::Target { &self.core }
}

/// The chunk the worker is currently encoding.
#[derive(Debug, Clone)]
struct CurrentChunk {
    candidate_id: String,
    seek_ms: u64,
    take_ms: u64,
    started: Instant,
    start_utc_ms: Option<u64>,
}

impl Session {
    fn new() -> Self {
        let (exited_tx, exited_rx) = watch::channel(false);
        Self { core: SessionCore::new(), exited_tx, exited_rx, current_item: Mutex::new(None) }
    }

    fn mark_worker_done(&self) {
        self.core.mark_done();
        let _ = self.exited_tx.send(true);
    }

    fn worker_finished(&self) -> bool { self.core.done() }

    fn set_current_item(&self, candidate_id: &str, seek_ms: u64, take_ms: u64, start_utc_ms: Option<u64>) {
        let mut current = self.current_item.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = Some(CurrentChunk {
            candidate_id: candidate_id.to_string(),
            seek_ms,
            take_ms,
            started: Instant::now(),
            start_utc_ms,
        });
    }

    /// Live position inside the item being encoded, from the
    /// chunk seek plus wall time since the chunk started, capped
    /// at the chunk end. Encoding runs ahead of realtime, so this
    /// reads low inside a chunk but never below its seek.
    fn position(&self) -> Option<(String, u64, Option<u64>)> {
        let current = self.current_item.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()?;
        let elapsed_ms = u64::try_from(current.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let position_ms =
            current.seek_ms.saturating_add(elapsed_ms).min(current.seek_ms.saturating_add(current.take_ms));
        Some((current.candidate_id, position_ms, current.start_utc_ms))
    }

    /// Resolves when the worker task actually ended (its done
    /// guard dropped), as opposed to a stop signal alone.
    async fn wait_worker_done(&self) {
        let mut rx = self.exited_rx.clone();
        let _ = rx.wait_for(|&exited| exited).await;
    }
}

/// Marks the session finished when the worker task ends, on the
/// natural exit paths and on abort alike.
struct WorkerDoneGuard {
    session: Arc<Session>,
}

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) { self.session.mark_worker_done(); }
}

/// One chunk ffmpeg child. Dropping the child kills it
/// (`kill_on_drop`); the worker still waits on every exit path so
/// no zombie is left behind. A drop before the exit was
/// confirmed (abort path) hands the child to a retention task
/// that kills and waits it, so ownership survives the drop.
struct SpawnedChunk {
    child: Option<Child>,
    exit_confirmed: bool,
    stderr_tail: SharedVec<u8>,
    stderr_task: JoinHandle<()>,
}

impl Drop for SpawnedChunk {
    fn drop(&mut self) {
        self.stderr_task.abort();
        if !self.exit_confirmed {
            if let Some(mut child) = self.child.take() {
                let _ = child.start_kill();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = child.wait().await;
                    });
                }
            }
        }
    }
}

fn spawn_chunk(
    settings: &TvHlsSettings,
    args: &[String],
    dir: &Path,
    spawned_pids: &SharedVec<u32>,
) -> Result<SpawnedChunk, PipelineError> {
    let mut command = Command::new(absolutize_path(&settings.ffmpeg_path));
    command
        .current_dir(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| PipelineError::new(format!("failed to start ffmpeg: {err}")))?;
    #[cfg(test)]
    if let Some(pid) = child.id() {
        spawned_pids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(pid);
    }
    #[cfg(not(test))]
    let _ = spawned_pids;
    let Some(stderr) = child.stderr.take() else {
        return Err(PipelineError::new("ffmpeg stderr unavailable"));
    };
    let (stderr_tail, stderr_task) = spawn_stderr_drain(stderr);
    Ok(SpawnedChunk { child: Some(child), exit_confirmed: false, stderr_tail, stderr_task })
}

fn stderr_has_missing_audio(tail: &SharedVec<u8>) -> bool {
    let tail = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if tail.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(&tail);
    text.contains("matches no streams") && text.contains(":a")
}

/// Kills a child when it still runs, waits for it, and joins the
/// stderr drain. The drain join is bounded so a wedged pipe cannot
/// hang the worker. Returns whether ffmpeg failed because the
/// input has no audio stream, plus whether the child exit was
/// confirmed by a successful wait. An unconfirmed exit keeps the
/// child under a retention task (see the Drop impl) and reports
/// false, so the caller fences directory reuse instead of
/// starting the next chunk beside a possibly live child.
async fn reap_chunk(role: &str, mut spawned: SpawnedChunk) -> (bool, bool) {
    let mut confirmed = spawned.child.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
    if !confirmed {
        if let Some(child) = spawned.child.as_mut() {
            let still_running = matches!(child.try_wait(), Ok(None));
            if still_running {
                let _ = child.start_kill();
            }
        }
        if let Some(child) = spawned.child.as_mut() {
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                confirmed = true;
            }
        }
    }
    spawned.exit_confirmed = confirmed;
    if tokio::time::timeout(Duration::from_secs(1), &mut spawned.stderr_task).await.is_err() {
        spawned.stderr_task.abort();
    }
    log_stderr_tail("tv", role, &spawned.stderr_tail);
    (stderr_has_missing_audio(&spawned.stderr_tail), confirmed)
}

/// Reads the segmenter playlist and registers every segment the
/// origin has not seen yet. Returns how many were newly registered
/// and their total media duration.
async fn register_new_segments(
    origin: &HlsOrigin,
    dir: &Path,
    chunk: &ChunkPlan,
    generation: u64,
    next_index: &mut u64,
    first_in_chunk: &mut bool,
) -> (usize, u64) {
    if origin.generation().await != generation {
        return (0, 0);
    }
    let Ok(text) = tokio::fs::read_to_string(dir.join("ffmpeg.m3u8")).await else { return (0, 0) };
    let mut registered = 0usize;
    let mut covered_ms = 0u64;
    for entry in parse_ffmpeg_playlist(&text) {
        let Some(index) = parse_segment_index(&entry.name) else { continue };
        if index < *next_index {
            continue;
        }
        *next_index = index.saturating_add(1);
        let discontinuity = chunk.discontinuity && *first_in_chunk;
        *first_in_chunk = false;
        if origin.register_as(SegmentRecord::new(index, entry.duration_ms, discontinuity), generation).await {
            registered += 1;
            covered_ms = covered_ms.saturating_add(entry.duration_ms);
        }
    }
    (registered, covered_ms)
}

/// Removes segment files at or after `from_index` (a partial file
/// of a failed process) and the temporary segmenter playlist, so
/// the retry writes a clean span.
async fn remove_unregistered(dir: &Path, from_index: u64) {
    let _ = tokio::fs::remove_file(dir.join("ffmpeg.m3u8")).await;
    if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            if let Some(index) = name.to_str().and_then(parse_segment_index) {
                if index >= from_index {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
    }
}

/// [`remove_unregistered`] fenced on the origin generation, so a
/// superseded worker never deletes files of the run that replaced
/// it.
async fn remove_unregistered_if_current(origin: &HlsOrigin, generation: u64, from_index: u64) {
    if origin.generation().await == generation {
        remove_unregistered(origin.dir(), from_index).await;
    }
}

struct ChunkOutcome {
    registered: usize,
    covered_ms: u64,
    missing_audio: bool,
    /// False when the chunk child exit was not confirmed; the
    /// worker must not reuse the directory for another chunk.
    reap_confirmed: bool,
}

/// Covered media span of one chunk after all fallback
/// attempts. The worker covers any span the registered
/// segments do not reach with a slate.
struct ChunkRunResult {
    covered_ms: u64,
    /// False when a chunk child exit stayed unconfirmed; the
    /// worker fails instead of reusing the directory.
    reap_confirmed: bool,
}

/// Media span of a chunk that still needs a slate cover: the
/// part of `take_ms` the registered segments do not cover. A
/// remainder below one output frame is rounding noise between
/// the segmenter durations and the planned span, not a hole.
fn partial_remainder_ms(take_ms: u64, covered_ms: u64, fps: u32) -> Option<u64> {
    let remainder = take_ms.checked_sub(covered_ms)?;
    (!chunk_below_frame(remainder, fps)).then_some(remainder)
}

/// Encode choices of one chunk attempt: the hardware path, whether
/// a slate chunk carries its drawtext card, and whether the source
/// file has an audio stream.
struct ChunkAttempt {
    hwaccel: TvHwaccel,
    slate_text: bool,
    has_audio: bool,
}

/// Runs one chunk process to its end. A process that produces no
/// segment within the startup timeout counts as a failed start:
/// it is killed, which is how a broken hardware encoder surfaces.
#[allow(clippy::too_many_arguments)]
async fn run_chunk(
    settings: &TvHlsSettings,
    chunk: &ChunkPlan,
    first_segment: u64,
    generation: u64,
    attempt: ChunkAttempt,
    origin: &HlsOrigin,
    session: &Session,
    spawned_pids: &SharedVec<u32>,
) -> ChunkOutcome {
    let dir = origin.dir();
    let args = build_ffmpeg_args_with_options(
        settings,
        chunk,
        dir,
        first_segment,
        attempt.hwaccel,
        attempt.slate_text,
        attempt.has_audio,
    );
    let mut spawned = match spawn_chunk(settings, &args, dir, spawned_pids) {
        Ok(spawned) => spawned,
        Err(error) => {
            log::debug!("tv chunk spawn failed for {}: {error}", chunk.candidate_id);
            // A spawn failure of a hardware attempt retries as
            // software in the caller; a software spawn failure is
            // final for this chunk. Zero segments marks both.
            return ChunkOutcome { registered: 0, covered_ms: 0, missing_audio: false, reap_confirmed: true };
        }
    };
    let mut next_index = first_segment;
    let mut first_in_chunk = true;
    let mut registered = 0usize;
    let mut covered_ms = 0u64;
    let started = Instant::now();
    let mut last_progress = started;
    let mut seen_registered = 0usize;
    let stall_bound = settings.startup_timeout.max(Duration::from_millis(settings.segment_ms.saturating_mul(3)));
    loop {
        let (count, covered) =
            register_new_segments(origin, dir, chunk, generation, &mut next_index, &mut first_in_chunk).await;
        registered += count;
        covered_ms = covered_ms.saturating_add(covered);
        if registered > seen_registered {
            seen_registered = registered;
            last_progress = Instant::now();
        }
        if session.stop_requested() {
            let (_, reap_confirmed) = reap_chunk("chunk", spawned).await;
            return ChunkOutcome { registered, covered_ms, missing_audio: false, reap_confirmed };
        }
        match spawned
            .child
            .as_mut()
            .map_or_else(|| Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)), Child::try_wait)
        {
            Ok(Some(_status)) => {
                let (count, covered) =
                    register_new_segments(origin, dir, chunk, generation, &mut next_index, &mut first_in_chunk).await;
                registered += count;
                covered_ms = covered_ms.saturating_add(covered);
                let (missing_audio, reap_confirmed) = reap_chunk("chunk", spawned).await;
                return ChunkOutcome { registered, covered_ms, missing_audio, reap_confirmed };
            }
            Ok(None) => {
                if registered == 0 && started.elapsed() > settings.startup_timeout {
                    let (missing_audio, reap_confirmed) = reap_chunk("chunk", spawned).await;
                    return ChunkOutcome { registered, covered_ms, missing_audio, reap_confirmed };
                }
                if registered > 0 && last_progress.elapsed() > stall_bound {
                    let (missing_audio, reap_confirmed) = reap_chunk("chunk", spawned).await;
                    return ChunkOutcome { registered, covered_ms, missing_audio, reap_confirmed };
                }
            }
            Err(_) => {
                let (missing_audio, reap_confirmed) = reap_chunk("chunk", spawned).await;
                return ChunkOutcome { registered, covered_ms, missing_audio, reap_confirmed };
            }
        }
        tokio::select! {
            biased;
            () = session.wait_stop() => {}
            () = tokio::time::sleep(settings.poll_interval) => {}
        }
    }
}

/// Called from the worker at the first chunk of every item with
/// the candidate id and the seek offset inside the item. The hook
/// must not block the worker; hosts spawn their boundary handling.
type TransitionHook = Arc<dyn Fn(String, u64, Option<u64>) + Send + Sync>;

/// Called when the worker exits without a stop request, with the
/// id of the session that ended, so the supervisor can drop the
/// dead handle and release its permit without letting a late
/// report from an older session stop the current one.
type FailureHook = Arc<dyn Fn(u64) + Send + Sync>;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct WorkerEncodeState {
    effective_hwaccel: TvHwaccel,
    fallback_logged: bool,
    slate_text_enabled: bool,
    slate_fallback_logged: bool,
    no_audio_paths: HashSet<PathBuf>,
    next_segment: u64,
}

impl WorkerEncodeState {
    fn new(hwaccel: TvHwaccel) -> Self {
        Self {
            effective_hwaccel: hwaccel,
            fallback_logged: false,
            slate_text_enabled: true,
            slate_fallback_logged: false,
            no_audio_paths: HashSet::new(),
            next_segment: 0,
        }
    }

    /// Runs one chunk with its fallbacks and returns how many
    /// segments it registered and how much media span they cover
    /// in total. Fallback commits (software encoding, plain
    /// slates, a no-audio path) land only when a fallback attempt
    /// actually registers, so one failed attempt never disables a
    /// working path for the whole channel.
    async fn run_chunk_with_retries(
        &mut self,
        settings: &TvHlsSettings,
        chunk: &ChunkPlan,
        generation: u64,
        origin: &HlsOrigin,
        session: &Session,
        spawned_pids: &SharedVec<u32>,
    ) -> ChunkRunResult {
        let mut covered_total = 0u64;
        let mut attempt_hwaccel = self.effective_hwaccel;
        let mut attempt_slate_text = self.slate_text_enabled;
        let mut attempt_has_audio = chunk.source_path.as_ref().is_none_or(|path| !self.no_audio_paths.contains(path));
        let mut pending_no_audio: Option<PathBuf> = None;
        let mut hwaccel_fell_back = false;
        let mut slate_text_fell_back = false;
        loop {
            if origin.generation().await != generation {
                return ChunkRunResult { covered_ms: covered_total, reap_confirmed: true };
            }
            let outcome = run_chunk(
                settings,
                chunk,
                self.next_segment,
                generation,
                ChunkAttempt { hwaccel: attempt_hwaccel, slate_text: attempt_slate_text, has_audio: attempt_has_audio },
                origin,
                session,
                spawned_pids,
            )
            .await;
            covered_total = covered_total.saturating_add(outcome.covered_ms);
            self.next_segment = self.next_segment.saturating_add(outcome.registered as u64);
            if !outcome.reap_confirmed {
                // The child exit stayed unconfirmed: no fallback
                // attempt may reuse the directory while it may
                // still write there. The retention task owns the
                // child until its exit lands.
                log::warn!("tv chunk child exit unconfirmed for {} in {}", chunk.candidate_id, origin.dir().display());
                return ChunkRunResult { covered_ms: covered_total, reap_confirmed: false };
            }
            if outcome.registered > 0 || session.stop_requested() {
                if outcome.registered > 0 {
                    if hwaccel_fell_back {
                        if !self.fallback_logged {
                            log::warn!(
                                "tv hwaccel {} failed to start for channel in {}; falling back to software",
                                self.effective_hwaccel.name(),
                                origin.dir().display()
                            );
                            self.fallback_logged = true;
                        }
                        self.effective_hwaccel = TvHwaccel::None;
                    }
                    if slate_text_fell_back {
                        self.slate_text_enabled = false;
                    }
                    if let Some(path) = pending_no_audio.take() {
                        if self.no_audio_paths.len() >= 1024 {
                            self.no_audio_paths.clear();
                        }
                        self.no_audio_paths.insert(path);
                    }
                }
                return ChunkRunResult { covered_ms: covered_total, reap_confirmed: true };
            }
            if attempt_has_audio && outcome.missing_audio {
                if let Some(path) = &chunk.source_path {
                    pending_no_audio = Some(path.clone());
                    attempt_has_audio = false;
                    remove_unregistered_if_current(origin, generation, self.next_segment).await;
                    continue;
                }
            }
            if chunk.source_path.is_none() && attempt_slate_text {
                // The slate card produced nothing (drawtext has no
                // font on this host): retry once as a plain color
                // card with silent audio, log once, and keep later
                // slates plain. This runs before the hardware
                // fallback, so a fontless slate never disables a
                // working hardware encoder.
                if !self.slate_fallback_logged {
                    log::warn!(
                        "tv slate text failed for channel in {}; retrying as a plain slate",
                        origin.dir().display()
                    );
                    self.slate_fallback_logged = true;
                }
                slate_text_fell_back = true;
                attempt_slate_text = false;
                remove_unregistered_if_current(origin, generation, self.next_segment).await;
                continue;
            }
            if attempt_hwaccel != TvHwaccel::None {
                // The hardware encoder produced nothing: retry the
                // chunk as software. The channel-wide fallback
                // commits only if the software attempt registers.
                hwaccel_fell_back = true;
                attempt_hwaccel = TvHwaccel::None;
                remove_unregistered_if_current(origin, generation, self.next_segment).await;
                continue;
            }
            log::debug!("tv chunk produced no segments for {} in {}", chunk.candidate_id, origin.dir().display());
            return ChunkRunResult { covered_ms: covered_total, reap_confirmed: true };
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
async fn run_worker(
    start_id: String,
    start_offset_ms: u64,
    start_utc_ms: Option<u64>,
    playout: Arc<dyn TvPlayoutSource>,
    source: Arc<dyn TvVideoSource>,
    settings: TvHlsSettings,
    origin: Arc<HlsOrigin>,
    session: Arc<Session>,
    spawned_pids: SharedVec<u32>,
    transition_hook: Option<TransitionHook>,
    session_id: u64,
    generation: u64,
    failure_hook: Option<FailureHook>,
    done_guard: WorkerDoneGuard,
) {
    // The caller constructs the guard before spawning, so an
    // abort before the first poll still drops it (as a future
    // capture) and signals the exit.
    let _done_guard = done_guard;
    let wall_start = Instant::now();
    let lead_ms = u64::try_from(settings.lead.as_millis()).unwrap_or(u64::MAX);
    let mut encode = WorkerEncodeState::new(settings.hwaccel);
    let mut timeline_ms: u64 = 0;
    let mut cursor = WorkerCursor::Start { candidate_id: start_id, offset_ms: start_offset_ms, start_utc_ms };
    let mut failed = false;
    while !failed {
        let Some(item) = next_worker_item(playout.as_ref(), source.as_ref(), &mut cursor) else { break };
        if session.stop_requested() {
            return;
        }
        let chunks = plan_item_chunks(&item, settings.chunk_ms, &mut timeline_ms);
        for chunk in &chunks {
            if session.stop_requested() {
                return;
            }
            if origin.generation().await != generation {
                return;
            }
            if chunk_below_frame(chunk.take_ms, settings.profile.fps) {
                continue;
            }
            let elapsed_ms = u64::try_from(wall_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let wait_ms = pace_wait_ms(chunk.ts_offset_ms, lead_ms, elapsed_ms);
            if wait_ms > 0 {
                tokio::select! {
                    biased;
                    () = session.wait_stop() => return,
                    () = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                }
            }
            // Every chunk advances the live position; only the
            // first chunk of an item announces the title transition.
            session.set_current_item(&chunk.candidate_id, chunk.seek_ms, chunk.take_ms, item.start_utc_ms);
            if chunk.first_in_item {
                if let Some(hook) = &transition_hook {
                    hook(chunk.candidate_id.clone(), chunk.seek_ms, item.start_utc_ms);
                }
            }
            let result =
                encode.run_chunk_with_retries(&settings, chunk, generation, &origin, &session, &spawned_pids).await;
            let covered_ms = result.covered_ms.min(chunk.take_ms);
            if !result.reap_confirmed {
                failed = true;
            }
            if covered_ms < chunk.take_ms
                && result.reap_confirmed
                && !session.stop_requested()
                && origin.generation().await == generation
            {
                // A file chunk that produced nothing (or stalled
                // after its first segments) plays the slate for
                // the uncovered span instead of silently advancing
                // the timeline. If the slate also falls short
                // (or this chunk already was the slate), the worker
                // exits so the failure hook releases the permit.
                if chunk.source_path.is_some() {
                    let remainder_ms = partial_remainder_ms(chunk.take_ms, covered_ms, settings.profile.fps);
                    let slate_take_ms = if covered_ms == 0 { Some(chunk.take_ms) } else { remainder_ms };
                    if let Some(slate_take_ms) = slate_take_ms {
                        let slate_chunk = ChunkPlan {
                            candidate_id: SLATE_CANDIDATE_ID.to_string(),
                            source_path: None,
                            seek_ms: 0,
                            take_ms: slate_take_ms,
                            ts_offset_ms: chunk.ts_offset_ms.saturating_add(covered_ms),
                            discontinuity: covered_ms == 0 && chunk.discontinuity,
                            first_in_item: covered_ms == 0 && chunk.first_in_item,
                        };
                        let slate_result = encode
                            .run_chunk_with_retries(
                                &settings,
                                &slate_chunk,
                                generation,
                                &origin,
                                &session,
                                &spawned_pids,
                            )
                            .await;
                        // A slate cover that itself stalls short
                        // of its span leaves the rest uncovered:
                        // fail the worker instead of letting the
                        // next chunk jump over the hole.
                        if !slate_result.reap_confirmed {
                            failed = true;
                        }
                        let slate_covered_ms = slate_result.covered_ms.min(slate_take_ms);
                        if partial_remainder_ms(slate_take_ms, slate_covered_ms, settings.profile.fps).is_some()
                            && !session.stop_requested()
                        {
                            failed = true;
                        }
                    }
                } else if partial_remainder_ms(chunk.take_ms, covered_ms, settings.profile.fps).is_some() {
                    // A planned slate chunk that produced less
                    // than its span (beyond rounding) leaves a
                    // hole: fail instead of advancing the timeline.
                    failed = true;
                }
            }
            if origin.generation().await == generation {
                let _ = tokio::fs::remove_file(origin.dir().join("ffmpeg.m3u8")).await;
            }
            if session.stop_requested() {
                return;
            }
            if failed {
                break;
            }
        }
    }
    if !session.stop_requested() {
        // Mark done before the hook runs: the hook reports the failure
        // to the supervisor, and a handle installed concurrently must
        // already read as dead at that point (see is_dead).
        session.mark_worker_done();
        if let Some(hook) = &failure_hook {
            hook(session_id);
        }
    }
}

/// Running TV session handle. Owns the worker task and the
/// transcode permit. Stop signals the worker and joins it, so
/// every child is reaped before `shutdown` returns, then removes
/// the channel directory. Dropping the handle signals stop and
/// aborts the worker; its children carry `kill_on_drop`.
pub struct TvHlsHandle {
    session: Arc<Session>,
    session_id: u64,
    worker: Option<JoinHandle<()>>,
    origin: Arc<HlsOrigin>,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    /// Origin generation this session started on. A late shutdown of
    /// an older handle must not reset the origin or remove the
    /// channel directory of a newer session that already took over.
    generation: u64,
    stop_timeout: Duration,
    _permit: Option<TranscodePermit>,
}

impl TvHlsHandle {
    /// The shared local origin of this channel.
    pub fn origin(&self) -> &Arc<HlsOrigin> { &self.origin }

    /// Current media playlist text for the viewer route.
    pub async fn playlist(&self) -> Option<String> { self.origin.playlist().await }

    /// Id of this session, carried by failure reports so the
    /// supervisor can fence late reports from older sessions.
    pub fn session_id(&self) -> u64 { self.session_id }

    /// True when the worker already ended, so installing this
    /// handle would only wedge viewers on a dead origin.
    pub fn is_dead(&self) -> bool { self.session.worker_finished() }

    /// Live position inside the item being encoded.
    pub fn position(&self) -> Option<(String, u64, Option<u64>)> { self.session.position() }

    /// Signals stop, joins the worker, and cleans the channel
    /// directory. Consumes the handle so a session cannot be shut
    /// down twice. Serialized with pipeline starts through the
    /// shared lifecycle lock: a start that races this shutdown
    /// waits until the directory is gone and the origin reset.
    pub async fn shutdown(mut self) {
        // Signal before the lifecycle lock: a start that wins the
        // lock first resets the origin, and this worker must
        // already be stopping instead of racing the new run.
        self.session.signal_stop();
        let _lifecycle_guard = self.lifecycle.lock().await;
        // Await in place and take only after the worker finished or
        // was aborted: if the caller cancels this future, the handle
        // must still be here for Drop to abort the worker.
        if let Some(worker) = self.worker.as_mut() {
            if tokio::time::timeout(self.stop_timeout, &mut *worker).await.is_err() {
                worker.abort();
                let _ = worker.await;
            }
        }
        self.worker.take();
        if self.origin.generation().await == self.generation {
            self.origin.reset().await;
            if let Err(error) = remove_channel_dir(self.origin.dir()).await {
                log::debug!("tv hls channel dir cleanup failed {}: {error}", self.origin.dir().display());
            }
        }
    }
}

impl Drop for TvHlsHandle {
    fn drop(&mut self) {
        self.session.signal_stop();
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

/// One TV channel pipeline: fixed settings, video source, playout
/// snapshot, and the shared local origin. The supervisor drives it
/// through [`Pipeline`]; the viewer route reads playlist and
/// segments from [`TvHlsPipeline::origin`].
pub struct TvHlsPipeline {
    settings: TvHlsSettings,
    channel_id: String,
    source: Arc<dyn TvVideoSource>,
    playout: Arc<dyn TvPlayoutSource>,
    limiter: Option<TranscodeLimiter>,
    origin: Arc<HlsOrigin>,
    spawned_pids: SharedVec<u32>,
    transition_hook: Mutex<Option<TransitionHook>>,
    failure_hook: Mutex<Option<FailureHook>>,
    /// Serializes start and shutdown directory and origin resets.
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    /// Session of the worker most recently spawned here. A new
    /// start stops it and awaits its exit before reusing the
    /// channel directory, even when its handle is still alive.
    active_session: Mutex<Option<Arc<Session>>>,
    /// Abort handle of the same worker, so a start can abort it
    /// when it ignores the stop signal past the stop timeout,
    /// mirroring handle shutdown. The worker task itself stays
    /// owned by its handle.
    active_abort: Mutex<Option<tokio::task::AbortHandle>>,
}

impl TvHlsPipeline {
    pub fn new(
        settings: TvHlsSettings,
        channel_id: impl Into<String>,
        source: Arc<dyn TvVideoSource>,
        playout: Arc<TvPlayout>,
        limiter: Option<TranscodeLimiter>,
    ) -> Self {
        Self::with_playout_source(settings, channel_id, source, playout, limiter)
    }

    pub fn with_playout_source(
        settings: TvHlsSettings,
        channel_id: impl Into<String>,
        source: Arc<dyn TvVideoSource>,
        playout: Arc<dyn TvPlayoutSource>,
        limiter: Option<TranscodeLimiter>,
    ) -> Self {
        let channel_id = channel_id.into();
        let dir = settings.channel_dir(&channel_id);
        let grace = settings.retained_segments().saturating_sub(settings.window_segments.max(1));
        let origin = Arc::new(HlsOrigin::new(dir, settings.window_segments, grace, settings.target_duration_secs()));
        Self {
            settings,
            channel_id,
            source,
            playout,
            limiter,
            origin,
            spawned_pids: shared_vec(),
            transition_hook: Mutex::new(None),
            failure_hook: Mutex::new(None),
            lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            active_session: Mutex::new(None),
            active_abort: Mutex::new(None),
        }
    }

    pub fn settings(&self) -> &TvHlsSettings { &self.settings }

    pub fn channel_id(&self) -> &str { &self.channel_id }

    /// The shared local origin. Viewers read the playlist and the
    /// segment files through it.
    pub fn origin(&self) -> &Arc<HlsOrigin> { &self.origin }

    /// Every ffmpeg process id spawned by this pipeline, oldest
    /// first. Tests use it to prove that stop leaves no child.
    #[cfg(test)]
    pub fn spawned_pids(&self) -> Vec<u32> {
        self.spawned_pids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Registers the item-boundary hook the worker calls at the
    /// first chunk of every item. Set it before the first start.
    pub fn set_transition_hook(&self, hook: TransitionHook) {
        let mut slot = self.transition_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(hook);
    }

    /// Registers the failure hook the worker calls when it exits
    /// unexpectedly without a stop signal.
    pub fn set_failure_hook(&self, hook: FailureHook) {
        let mut slot = self.failure_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(hook);
    }
}

impl Pipeline for TvHlsPipeline {
    type Handle = TvHlsHandle;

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
                    .map_err(|_| PipelineError::new(SATURATED_MESSAGE))?,
            ),
            None => None,
        };
        let _lifecycle_guard = self.lifecycle.lock().await;
        // Fence the previous run first (the reset bumps the origin
        // generation), then stop its worker and await its exit
        // before reusing the directory: two workers must never
        // share the channel directory.
        self.origin.reset().await;
        // Clone the slots instead of taking them: cancelling this
        // start during the wait must not drop the previous worker
        // from its slot, or the next start would skip the wait and
        // clean the directory under the old worker. The slots
        // clear only once the exit is confirmed (the lifecycle
        // lock serializes slot writers, so no new worker can land
        // in between).
        let previous = { self.active_session.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() };
        let previous_abort = { self.active_abort.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() };
        if let Some(previous) = previous {
            previous.signal_stop();
            if tokio::time::timeout(self.settings.stop_timeout, previous.wait_worker_done()).await.is_err() {
                // The worker ignores stop past the grace span:
                // abort it like handle shutdown does, and fail
                // this start instead of letting two workers write
                // the same channel directory. The previous run
                // stays in its slot so a retry fences it again.
                if let Some(abort) = &previous_abort {
                    abort.abort();
                }
                if tokio::time::timeout(self.settings.stop_timeout, previous.wait_worker_done()).await.is_err() {
                    return Err(PipelineError::new("previous tv worker did not stop"));
                }
            }
            *self.active_session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            *self.active_abort.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        clean_channel_dir(self.origin.dir()).await.map_err(|error| {
            PipelineError::new(format!("tv channel dir clean failed {}: {error}", self.origin.dir().display()))
        })?;
        let generation = self.origin.generation().await;
        let session = Arc::new(Session::new());
        *self.active_session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&session));
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
        let transition_hook = self.transition_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let failure_hook = self.failure_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let done_guard = WorkerDoneGuard { session: Arc::clone(&session) };
        let worker = tokio::spawn(run_worker(
            candidate_id.to_string(),
            offset_ms,
            start_utc_ms,
            Arc::clone(&self.playout),
            Arc::clone(&self.source),
            self.settings.clone(),
            Arc::clone(&self.origin),
            Arc::clone(&session),
            Arc::clone(&self.spawned_pids),
            transition_hook,
            session_id,
            generation,
            failure_hook,
            done_guard,
        ));
        *self.active_abort.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(worker.abort_handle());
        Ok(TvHlsHandle {
            session,
            session_id,
            worker: Some(worker),
            origin: Arc::clone(&self.origin),
            lifecycle: Arc::clone(&self.lifecycle),
            generation,
            stop_timeout: self.settings.stop_timeout,
            _permit: permit,
        })
    }

    async fn stop(&self, handle: Self::Handle) { handle.shutdown().await }

    fn session_id(&self, handle: &Self::Handle) -> u64 { handle.session_id() }

    fn is_dead(&self, handle: &Self::Handle) -> bool { handle.is_dead() }

    fn position(&self, handle: &Self::Handle) -> Option<(String, u64, Option<u64>)> { handle.position() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        enumerator::AnyEnumerator,
        supervisor::ChannelSupervisor,
        tv::{TvCandidate, TvEpgInfo, TvMode, TvPlayout, TvScheduleSpec},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn seq_item(id: &str, path: Option<&str>, duration_ms: u64, offset_ms: u64) -> SeqItem {
        SeqItem {
            candidate_id: id.to_string(),
            path: path.map(PathBuf::from),
            duration_ms,
            offset_ms,
            start_utc_ms: None,
        }
    }

    #[test]
    fn plan_chunks_continues_ts_offsets_exactly_across_items() {
        let sequence = vec![seq_item("a", Some("/a.mkv"), 5000, 2000), seq_item("b", None, 3000, 0)];
        assert_eq!(
            plan_chunks(&sequence, 4000),
            vec![
                ChunkPlan {
                    candidate_id: "a".into(),
                    source_path: Some(PathBuf::from("/a.mkv")),
                    seek_ms: 2000,
                    take_ms: 3000,
                    ts_offset_ms: 0,
                    discontinuity: false,
                    first_in_item: true,
                },
                ChunkPlan {
                    candidate_id: "b".into(),
                    source_path: None,
                    seek_ms: 0,
                    take_ms: 3000,
                    ts_offset_ms: 3000,
                    discontinuity: true,
                    first_in_item: true,
                },
            ]
        );
    }

    #[test]
    fn plan_chunks_splits_long_items_at_exact_boundaries() {
        let sequence = vec![seq_item("a", Some("/a.mkv"), 10_000, 1000), seq_item("b", Some("/b.mkv"), 2000, 0)];
        let chunks = plan_chunks(&sequence, 4000);
        let spans: Vec<(u64, u64, u64, bool, bool)> =
            chunks.iter().map(|c| (c.seek_ms, c.take_ms, c.ts_offset_ms, c.discontinuity, c.first_in_item)).collect();
        assert_eq!(
            spans,
            vec![
                (1000, 4000, 0, false, true),
                (5000, 4000, 4000, false, false),
                (9000, 1000, 8000, false, false),
                (0, 2000, 9000, true, true),
            ]
        );
    }

    #[test]
    fn plan_chunks_zero_chunk_ms_means_one_chunk_per_item_and_zero_spans_skip() {
        let sequence = vec![seq_item("a", Some("/a.mkv"), 10_000, 0), seq_item("z", None, 1000, 1000)];
        let chunks = plan_chunks(&sequence, 0);
        assert_eq!(chunks.len(), 1);
        assert_eq!((chunks[0].take_ms, chunks[0].ts_offset_ms), (10_000, 0));
    }

    fn two_item_playout(anchor_ms: u64) -> TvPlayout {
        let cand = |id: &str| TvCandidate::new(id, 6000, TvEpgInfo { title: id.to_string(), desc: None, icon: None });
        let collections = vec![vec![cand("a"), cand("b")]];
        let specs = [TvScheduleSpec::dynamic(TvMode::Flood)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler_enumerator = AnyEnumerator::chronological();
        TvPlayout::build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler_enumerator,
            chrono_tz::UTC,
            anchor_ms,
            12_000,
        )
    }

    #[test]
    fn build_sequence_starts_at_start_item_and_resolves_slate_for_missing_files() {
        let temp = tempfile::tempdir().unwrap();
        let present = temp.path().join("a.mkv");
        std::fs::write(&present, b"x").unwrap();
        let missing = temp.path().join("b.mkv");
        let anchor_ms = epoch_ms_now();
        let playout = two_item_playout(anchor_ms);
        let source = StaticTvVideoSource::new(vec![
            ("a".to_string(), TvVideoInfo::new(present.clone(), "A", 6000)),
            ("b".to_string(), TvVideoInfo::new(missing, "B", 6000)),
        ]);
        let sequence = build_sequence(&playout, &source, "a", 1500);
        assert_eq!(
            sequence,
            vec![
                SeqItem {
                    candidate_id: "a".into(),
                    path: Some(present),
                    duration_ms: 6000,
                    offset_ms: 1500,
                    start_utc_ms: Some(anchor_ms)
                },
                SeqItem {
                    candidate_id: "b".into(),
                    path: None,
                    duration_ms: 6000,
                    offset_ms: 0,
                    start_utc_ms: Some(anchor_ms + 6_000)
                },
            ]
        );
    }

    #[test]
    fn build_sequence_without_playout_match_plays_the_single_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let present = temp.path().join("a.mkv");
        std::fs::write(&present, b"x").unwrap();
        let playout = two_item_playout(epoch_ms_now());
        let source = StaticTvVideoSource::new(vec![("x".to_string(), TvVideoInfo::new(present.clone(), "X", 4000))]);
        assert_eq!(
            build_sequence(&playout, &source, "x", 500),
            vec![SeqItem {
                candidate_id: "x".into(),
                path: Some(present),
                duration_ms: 4000,
                offset_ms: 500,
                start_utc_ms: None
            }]
        );
        assert_eq!(build_sequence(&playout, &source, "unknown", 0), [] as [SeqItem; 0]);
    }

    fn fast_settings(storage: &Path) -> TvHlsSettings {
        TvHlsSettings {
            storage_dir: storage.to_path_buf(),
            chunk_ms: 60_000,
            lead: Duration::from_secs(3600),
            startup_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_millis(100),
            acquire_timeout: Duration::from_millis(50),
            ..TvHlsSettings::default()
        }
    }

    #[tokio::test]
    async fn saturated_limiter_fails_start_with_the_saturated_message() {
        let temp = tempfile::tempdir().unwrap();
        let limiter = TranscodeLimiter::new(1);
        let held = limiter.try_acquire().unwrap();
        let playout = Arc::new(two_item_playout(epoch_ms_now()));
        let pipeline = TvHlsPipeline::new(
            fast_settings(temp.path()),
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            playout,
            Some(limiter),
        );
        let error = pipeline.start("a", 0, None).await.err().unwrap();
        assert!(is_saturated(&error), "{error}");
        assert!(is_saturation_error(&SupervisorError::Pipeline(error)));
        drop(held);
    }

    /// A slate whose drawtext attempt produces nothing retries
    /// once as a plain card; later slates skip the text attempt.
    /// The fake ffmpeg fails exactly when its arguments carry
    /// drawtext and writes one segment otherwise.
    #[cfg(unix)]
    #[tokio::test]
    async fn slate_without_font_retries_once_as_plain_card() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("fake-ffmpeg.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             last=\"\"\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             echo call >> \"$(dirname \"$last\")/calls.log\"\n\
             for a in \"$@\"; do case \"$a\" in *drawtext*) exit 1;; esac; done\n\
             dir=$(dirname \"$last\")\n\
             printf x > \"$dir/seg-000000.ts\"\n\
             printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:6\\n#EXT-X-MEDIA-SEQUENCE:0\\n#EXTINF:6.000000,\\nseg-000000.ts\\n' > \"$last\"\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let playout = Arc::new(two_item_playout(epoch_ms_now()));
        let pipeline =
            TvHlsPipeline::new(settings, "input::Prime", Arc::new(StaticTvVideoSource::default()), playout, None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let (_playlist, records) = wait_for(&origin, "plain slate segment", |_text, recs| !recs.is_empty()).await;
        assert_eq!(records[0].name, "seg-000000.ts");

        // First slate: text attempt plus plain retry. Second slate:
        // plain only. Wait until the worker issued all three calls.
        let channel_dir = origin.dir().to_path_buf();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut calls = 0usize;
        while Instant::now() < deadline {
            calls = std::fs::read_to_string(channel_dir.join("calls.log")).map_or(0, |text| text.lines().count());
            if calls >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(calls, 3, "text attempt, plain retry, then plain slate");
        handle.shutdown().await;
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn ffprobe_available() -> bool {
        std::process::Command::new("ffprobe")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn make_video(path: &Path) {
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x336699:size=640x360:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn ffprobe_video_size(path: &Path) -> Option<(u32, u32)> {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let first_line = text.lines().next()?;
        let mut parts = first_line.split(',');
        Some((parts.next()?.parse().ok()?, parts.next()?.trim().parse().ok()?))
    }

    fn ffprobe_has_audio(path: &Path) -> bool {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
            .arg(path)
            .output();
        output.is_ok_and(|out| out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty())
    }

    fn ffprobe_start_time(path: &Path) -> Option<f64> {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=start_time", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .ok()?;
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    }

    async fn wait_for(
        origin: &HlsOrigin,
        what: &str,
        mut check: impl FnMut(&str, &[SegmentRecord]) -> bool,
    ) -> (String, Vec<SegmentRecord>) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let playlist = origin.playlist().await.unwrap_or_default();
            let records = origin.records().await;
            if check(&playlist, &records) {
                return (playlist, records);
            }
            assert!(Instant::now() < deadline, "timeout waiting for {what}; records={records:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    #[tokio::test]
    async fn integration_two_items_profile_discontinuity_monotonic_pts_and_stop_cleanup() {
        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path_a = temp.path().join("a.mp4");
        let path_b = temp.path().join("b.mp4");
        make_video(&path_a);
        make_video(&path_b);
        let playout = Arc::new(two_item_playout(epoch_ms_now()));
        let source = Arc::new(StaticTvVideoSource::new(vec![
            ("a".to_string(), TvVideoInfo::new(path_a, "A", 6000)),
            ("b".to_string(), TvVideoInfo::new(path_b, "B", 6000)),
        ]));
        let pipeline = Arc::new(TvHlsPipeline::new(fast_settings(temp.path()), "input::Prime", source, playout, None));
        let boundary_seen = Arc::new(AtomicUsize::new(0));
        let hook_seen = Arc::clone(&boundary_seen);
        pipeline.set_transition_hook(Arc::new(move |id, offset, _start_utc_ms| {
            hook_seen.fetch_add(1, Ordering::SeqCst);
            let _ = (id, offset);
        }));
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let (playlist, records) = wait_for(&origin, "discontinuity segment", |text, recs| {
            text.contains("#EXT-X-DISCONTINUITY") && recs.len() >= 3
        })
        .await;
        assert!(playlist.contains("#EXT-X-DISCONTINUITY\n"), "{playlist}");
        assert!(boundary_seen.load(Ordering::SeqCst) >= 2, "hook fired per item start");
        let disc_pos = records.iter().position(|rec| rec.discontinuity_before).unwrap();
        let first_path = origin.segment(&records[0].name).await.unwrap();
        let last_of_first = origin.segment(&records[disc_pos - 1].name).await.unwrap();
        let first_of_second = origin.segment(&records[disc_pos].name).await.unwrap();
        assert_eq!(ffprobe_video_size(&first_path), Some((1280, 720)));
        let start_last = ffprobe_start_time(&last_of_first).unwrap();
        let start_first = ffprobe_start_time(&first_of_second).unwrap();
        assert!(start_first > start_last, "PTS must increase across the item boundary: {start_last} -> {start_first}");
        let pids = pipeline.spawned_pids();
        assert_ne!(pids, [] as [u32; 0]);
        let dir = pipeline.origin().dir().to_path_buf();
        pipeline.stop(handle).await;
        assert!(!dir.exists(), "stop removes the channel directory");
        #[cfg(unix)]
        for pid in &pids {
            assert!(!Path::new(&format!("/proc/{pid}")).exists(), "child {pid} reaped");
        }
    }

    #[tokio::test]
    async fn integration_missing_file_produces_slate_segments() {
        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let playout = Arc::new(two_item_playout(epoch_ms_now()));
        let source = Arc::new(StaticTvVideoSource::new(vec![(
            "a".to_string(),
            TvVideoInfo::new(temp.path().join("gone.mp4"), "A", 6000),
        )]));
        let pipeline = TvHlsPipeline::new(fast_settings(temp.path()), "input::Prime", source, playout, None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let (_playlist, records) = wait_for(&origin, "slate segment", |_text, recs| !recs.is_empty()).await;
        let slate_path = origin.segment(&records[0].name).await.unwrap();
        assert_eq!(ffprobe_video_size(&slate_path), Some((1280, 720)));
        let dir = origin.dir().to_path_buf();
        pipeline.stop(handle).await;
        assert!(!dir.exists());
    }

    #[tokio::test]
    async fn integration_broken_hwaccel_falls_back_to_software() {
        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path_a = temp.path().join("a.mp4");
        make_video(&path_a);
        let playout = Arc::new(two_item_playout(epoch_ms_now()));
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(path_a, "A", 6000))]));
        let mut settings = fast_settings(temp.path());
        settings.hwaccel = TvHwaccel::Vaapi;
        settings.hwaccel_device = Some("/dev/dri/renderD999".into());
        settings.startup_timeout = Duration::from_secs(5);
        let pipeline = Arc::new(TvHlsPipeline::new(settings, "input::Prime", source, playout, None));
        let origin = Arc::clone(pipeline.origin());
        let supervisor = ChannelSupervisor::new(pipeline, crate::supervisor::SupervisorConfig::default());
        supervisor.subscribe("a", 0).await.unwrap();
        let (_playlist, records) = wait_for(&origin, "software fallback segment", |_text, recs| !recs.is_empty()).await;
        let seg_path = origin.segment(&records[0].name).await.unwrap();
        assert_eq!(ffprobe_video_size(&seg_path), Some((1280, 720)));
        supervisor.stop().await;
        let dir = temp.path().join("channels").join("tv").join("input%3A%3APrime");
        assert!(!dir.exists(), "supervisor stop cleaned the channel dir");
    }

    fn make_silent_video(path: &Path) {
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x336699:size=640x360:rate=25",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn integration_silent_video_synthesizes_audio_and_produces_segments() {
        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path_a = temp.path().join("silent.mp4");
        make_silent_video(&path_a);
        let cand_a = TvCandidate::new("a", 6000, TvEpgInfo { title: "A".to_string(), desc: None, icon: None });
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let playout = Arc::new(TvPlayout::build(
            &[TvScheduleSpec::dynamic(TvMode::Flood)],
            &[vec![cand_a]],
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            epoch_ms_now(),
            6_000,
        ));
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(path_a, "A", 6000))]));
        let pipeline = TvHlsPipeline::new(fast_settings(temp.path()), "input::Prime", source, playout, None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut produced = Vec::new();
        while Instant::now() < deadline {
            let records = origin.records().await;
            if !records.is_empty() {
                produced = records;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let seg_path = match produced.first() {
            Some(rec) => origin.segment(&rec.name).await,
            None => None,
        };
        let seg_size = seg_path.as_deref().and_then(ffprobe_video_size);
        let has_audio = seg_path.as_deref().is_some_and(ffprobe_has_audio);
        pipeline.stop(handle).await;
        assert!(!produced.is_empty(), "silent video must synthesize audio and produce segments");
        assert_eq!(seg_size, Some((1280, 720)));
        assert!(has_audio, "synthesized silent audio stream must be present in output segment");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unexpected_worker_exit_notifies_supervisor_and_releases_permit() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("fake-ffmpeg.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             last=\"\"\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             dir=$(dirname \"$last\")\n\
             printf x > \"$dir/seg-000000.ts\"\n\
             printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:0\\n#EXTINF:4.000000,\\nseg-000000.ts\\n' > \"$last\"\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let cand_a = TvCandidate::new("a", 4000, TvEpgInfo { title: "A".into(), desc: None, icon: None });
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let playout = Arc::new(TvPlayout::build(
            &[TvScheduleSpec::dynamic(TvMode::One)],
            &[vec![cand_a]],
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            epoch_ms_now(),
            4000,
        ));
        let limiter = TranscodeLimiter::new(1);
        let pipeline = Arc::new(TvHlsPipeline::new(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            playout,
            Some(limiter.clone()),
        ));
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            crate::supervisor::SupervisorConfig {
                idle_policy: crate::supervisor::IdlePolicy::KeepRunning,
                backoff_base: Duration::from_millis(20),
                backoff_cap: Duration::from_millis(40),
                ..crate::supervisor::SupervisorConfig::default()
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

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !supervisor.is_running().await && limiter.available() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!supervisor.is_running().await, "exhausted worker must notify supervisor");
        assert_eq!(limiter.available(), 1, "exhausted worker must release transcode permit");
        supervisor.stop().await;
    }

    struct ExtendingPlayoutSource {
        playout: std::sync::Mutex<TvPlayout>,
        specs: Vec<TvScheduleSpec>,
        collections: Vec<Vec<TvCandidate>>,
    }

    impl TvPlayoutSource for ExtendingPlayoutSource {
        fn initial_item(
            &self,
            start_id: &str,
            start_offset_ms: u64,
            start_utc_ms: Option<u64>,
        ) -> Option<TvPlayoutItemPlan> {
            let guard = self.playout.lock().unwrap();
            guard.initial_item(start_id, start_offset_ms, start_utc_ms)
        }

        fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
            let mut guard = self.playout.lock().unwrap();
            guard.extend_to(&self.specs, &self.collections, &[], chrono_tz::UTC, cursor_ms, cursor_ms, 4000, 2000);
            guard.item_after(cursor_ms)
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dynamic_playout_extension_continues_past_initial_horizon() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("fake-ffmpeg.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             last=\"\"\n\
             start=0\n\
             prev=\"\"\n\
             for a in \"$@\"; do\n\
               if [ \"$prev\" = \"-start_number\" ]; then start=\"$a\"; fi\n\
               prev=\"$a\"\n\
               last=\"$a\"\n\
             done\n\
             dir=$(dirname \"$last\")\n\
             name=$(printf 'seg-%06d.ts' \"$start\")\n\
             printf x > \"$dir/$name\"\n\
             printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n#EXTINF:2.000000,\\n%s\\n' \"$start\" \"$name\" > \"$last\"\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let cand_a = TvCandidate::new("a", 2000, TvEpgInfo { title: "A".into(), desc: None, icon: None });
        let cand_b = TvCandidate::new("b", 2000, TvEpgInfo { title: "B".into(), desc: None, icon: None });
        let collections = vec![vec![cand_a, cand_b]];
        let specs = vec![TvScheduleSpec::dynamic(TvMode::One)];
        let mut enumerators = [AnyEnumerator::chronological()];
        let mut filler = AnyEnumerator::chronological();
        let initial = TvPlayout::build(
            &specs,
            &collections,
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            epoch_ms_now(),
            2000,
        );
        assert_eq!(initial.items().len(), 1);
        let playout_source =
            Arc::new(ExtendingPlayoutSource { playout: std::sync::Mutex::new(initial), specs, collections });
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_hook = Arc::clone(&seen);
        let pipeline = TvHlsPipeline::with_playout_source(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            playout_source,
            None,
        );
        pipeline.set_transition_hook(Arc::new(move |id, _offset, _start_utc_ms| {
            seen_hook.lock().unwrap().push(id);
        }));
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if seen.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        pipeline.stop(handle).await;
        let observed = seen.lock().unwrap().clone();
        assert!(observed.len() >= 3, "worker must pull items past initial 1-item horizon: {observed:?}");
        assert_eq!(&observed[..3], ["a", "b", "a"]);
    }

    #[test]
    fn initial_item_prefers_the_upcoming_occurrence_over_a_past_one() {
        let now_ms = epoch_ms_now();
        let item = |candidate_id: &str, start_utc_ms: u64, duration_ms: u64| crate::tv::TvPlayoutItem {
            candidate_id: candidate_id.to_string(),
            kind: TvItemKind::Scheduled,
            schedule_index: Some(0),
            start_utc_ms,
            duration_ms,
        };
        let playout = TvPlayout::from_data(crate::tv::TvPlayoutData {
            anchor_utc_ms: now_ms.saturating_sub(7_200_000),
            horizon_ms: 14_400_000,
            items: vec![
                item("x", now_ms.saturating_sub(7_200_000), 3_600_000),
                item("y", now_ms.saturating_sub(3_600_000), 3_600_000),
                item("x", now_ms.saturating_add(60_000), 7_200_000),
            ],
            enumerator_states: vec![],
            filler_state: AnyEnumerator::chronological().snapshot(),
            continuation: None,
            fingerprint: String::new(),
        });
        let plan = playout.initial_item("x", 0, None).unwrap();
        assert_eq!(plan.duration_ms, 7_200_000, "the boundary restart must join the upcoming x, not the past one");
        assert_eq!(plan.end_utc_ms, Some(now_ms + 60_000 + 7_200_000));
    }

    #[tokio::test(start_paused = true)]
    async fn session_wait_stop_resolves_when_signaled_after_the_wait() {
        let session = Arc::new(Session::new());
        let waiting = Arc::clone(&session);
        let task = tokio::spawn(async move { waiting.wait_stop().await });
        tokio::task::yield_now().await;
        assert!(!session.stop_requested());
        session.signal_stop();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(session.worker_finished());
    }

    #[tokio::test]
    async fn exhausted_worker_marks_handle_dead_and_reports_its_session_id() {
        let temp = tempfile::tempdir().unwrap();
        let mut enumerators: [AnyEnumerator; 0] = [];
        let mut filler = AnyEnumerator::chronological();
        let playout = Arc::new(TvPlayout::build::<Vec<TvCandidate>>(
            &[],
            &[],
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            epoch_ms_now(),
            4000,
        ));
        let pipeline = TvHlsPipeline::new(
            fast_settings(temp.path()),
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            playout,
            None,
        );
        let reported: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let reported_hook = Arc::clone(&reported);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            reported_hook.lock().unwrap().push(session_id);
        }));
        let handle = pipeline.start("missing", 0, None).await.unwrap();
        let first_id = handle.session_id();
        assert_ne!(first_id, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.is_dead() {
            assert!(Instant::now() < deadline, "exhausted worker must finish");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(reported.lock().unwrap().clone(), vec![first_id]);
        let generation_before_stop = pipeline.origin().generation().await;
        pipeline.stop(handle).await;
        let generation_after_stop = pipeline.origin().generation().await;
        assert!(generation_after_stop > generation_before_stop, "shutdown resets the origin generation");
        assert!(!pipeline.origin().register_as(SegmentRecord::new(9, 4000, false), generation_before_stop).await);

        let second = pipeline.start("missing", 0, None).await.unwrap();
        let second_id = second.session_id();
        assert!(second_id > first_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !second.is_dead() {
            assert!(Instant::now() < deadline, "second exhausted worker must finish");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(reported.lock().unwrap().clone(), vec![first_id, second_id]);
        pipeline.stop(second).await;
    }

    #[tokio::test]
    async fn retry_loop_returns_at_once_when_stop_was_requested() {
        if !ffmpeg_available() {
            eprintln!("ffmpeg unavailable; retry-stop test skipped");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        std::fs::create_dir_all(&dir).unwrap();
        let origin = HlsOrigin::new(dir, 6, 3, 6);
        let session = Arc::new(Session::new());
        session.signal_stop();
        let spawned_pids = shared_vec();
        let chunk = ChunkPlan {
            candidate_id: "a".into(),
            source_path: Some(PathBuf::from("/nonexistent/movie.mkv")),
            seek_ms: 0,
            take_ms: 1000,
            ts_offset_ms: 0,
            discontinuity: false,
            first_in_item: true,
        };
        let settings = TvHlsSettings::default();
        let mut encode = WorkerEncodeState::new(TvHwaccel::Nvenc);
        encode.run_chunk_with_retries(&settings, &chunk, 0, &origin, &session, &spawned_pids).await;
        let spawned = spawned_pids.lock().unwrap().len();
        assert_eq!(spawned, 1, "a stopped session must not spawn fallback retries");
    }

    #[tokio::test]
    async fn failure_hook_runs_after_the_worker_marked_itself_done() {
        use std::sync::atomic::AtomicBool;
        let temp = tempfile::tempdir().unwrap();
        let session = Arc::new(Session::new());
        let done_at_hook = Arc::new(AtomicBool::new(false));
        let reported: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_session = Arc::clone(&session);
        let hook_done = Arc::clone(&done_at_hook);
        let hook_reported = Arc::clone(&reported);
        let failure_hook: FailureHook = Arc::new(move |session_id| {
            hook_done.store(hook_session.worker_finished(), Ordering::SeqCst);
            hook_reported.lock().unwrap().push(session_id);
        });
        let mut enumerators: [AnyEnumerator; 0] = [];
        let mut filler = AnyEnumerator::chronological();
        let playout: Arc<dyn TvPlayoutSource> = Arc::new(TvPlayout::build::<Vec<TvCandidate>>(
            &[],
            &[],
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            epoch_ms_now(),
            4000,
        ));
        let origin = Arc::new(HlsOrigin::new(temp.path().join("chan"), 6, 3, 6));
        let worker = tokio::spawn(run_worker(
            "missing".to_string(),
            0,
            None,
            playout,
            Arc::new(StaticTvVideoSource::default()),
            fast_settings(temp.path()),
            origin,
            Arc::clone(&session),
            shared_vec(),
            None,
            7,
            0,
            Some(failure_hook),
            WorkerDoneGuard { session: Arc::clone(&session) },
        ));
        tokio::time::timeout(Duration::from_secs(5), worker).await.unwrap().unwrap();
        assert_eq!(reported.lock().unwrap().clone(), vec![7]);
        assert!(done_at_hook.load(Ordering::SeqCst), "is_dead must already report the end inside the failure hook");
        assert!(session.worker_finished());
    }

    #[test]
    fn initial_item_with_adjacent_same_candidate_slots() {
        let now_ms = epoch_ms_now();
        let item = |candidate_id: &str, start_utc_ms: u64, duration_ms: u64| crate::tv::TvPlayoutItem {
            candidate_id: candidate_id.to_string(),
            kind: TvItemKind::Scheduled,
            schedule_index: Some(0),
            start_utc_ms,
            duration_ms,
        };
        let playout = TvPlayout::from_data(crate::tv::TvPlayoutData {
            anchor_utc_ms: now_ms - 500,
            horizon_ms: 60_000,
            items: vec![item("x", now_ms - 500, 2_000), item("x", now_ms + 1_500, 3_000)],
            enumerator_states: vec![],
            filler_state: AnyEnumerator::chronological().snapshot(),
            continuation: None,
            fingerprint: String::new(),
        });
        // A boundary restart joining the second x must not replay
        // the covering first x just because its start is nearer.
        let plan = playout.initial_item("x", 0, Some(now_ms + 1_500)).unwrap();
        assert_eq!(plan.duration_ms, 3_000, "the restart must join the upcoming x slot");
        assert_eq!(plan.end_utc_ms, Some(now_ms + 1_500 + 3_000));
    }

    #[tokio::test]
    async fn late_shutdown_of_an_older_handle_keeps_the_newer_origin_and_dir() {
        let temp = tempfile::tempdir().unwrap();
        let mut enumerators: [AnyEnumerator; 0] = [];
        let mut filler = AnyEnumerator::chronological();
        let playout = Arc::new(TvPlayout::build::<Vec<TvCandidate>>(
            &[],
            &[],
            &[],
            &mut enumerators,
            &mut filler,
            chrono_tz::UTC,
            epoch_ms_now(),
            4000,
        ));
        let pipeline = TvHlsPipeline::new(
            fast_settings(temp.path()),
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            playout,
            None,
        );
        let first = pipeline.start("missing", 0, None).await.unwrap();
        let first_generation = pipeline.origin().generation().await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !first.is_dead() {
            assert!(Instant::now() < deadline, "exhausted first worker must finish");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let second = pipeline.start("missing", 0, None).await.unwrap();
        let second_generation = pipeline.origin().generation().await;
        assert_eq!(second_generation, first_generation + 1);
        let seg_path = pipeline.origin().dir().join(crate::tv::hls::segment_file_name(0));
        tokio::fs::write(&seg_path, b"x").await.unwrap();
        assert!(pipeline.origin().register_as(SegmentRecord::new(0, 4000, false), second_generation).await);
        pipeline.stop(first).await;
        assert_eq!(
            pipeline.origin().generation().await,
            second_generation,
            "late shutdown must not reset the newer origin"
        );
        assert_eq!(pipeline.origin().records().await.iter().map(|record| record.index).collect::<Vec<_>>(), vec![0]);
        assert!(pipeline.origin().dir().is_dir(), "late shutdown must not remove the newer channel dir");
        assert!(pipeline.origin().register_as(SegmentRecord::new(1, 4000, false), second_generation).await);
        pipeline.stop(second).await;
    }

    #[test]
    fn initial_item_at_zero_offset_prefers_the_upcoming_back_to_back_slot() {
        let now_ms = epoch_ms_now();
        let item = |start_utc_ms: u64, duration_ms: u64| crate::tv::TvPlayoutItem {
            candidate_id: "x".to_string(),
            kind: TvItemKind::Scheduled,
            schedule_index: Some(0),
            start_utc_ms,
            duration_ms,
        };
        let playout = TvPlayout::from_data(crate::tv::TvPlayoutData {
            anchor_utc_ms: now_ms.saturating_sub(3_600_000),
            horizon_ms: 14_400_000,
            items: vec![
                item(now_ms.saturating_sub(3_600_000), 7_200_000),
                item(now_ms.saturating_add(3_600_000), 3_600_000),
            ],
            enumerator_states: vec![],
            filler_state: AnyEnumerator::chronological().snapshot(),
            continuation: None,
            fingerprint: String::new(),
        });
        let plan = playout.initial_item("x", 0, None).unwrap();
        assert_eq!(
            plan.end_utc_ms,
            Some(now_ms + 3_600_000 + 3_600_000),
            "offset 0 joins the upcoming slot, not the covering one"
        );
        let resumed = playout.initial_item("x", 1_000, None).unwrap();
        assert_eq!(resumed.end_utc_ms, Some(now_ms + 3_600_000), "a positive offset resumes the covering slot");
    }

    #[tokio::test]
    async fn cancelling_hls_shutdown_keeps_the_worker_handle_for_the_drop_abort() {
        use std::sync::atomic::AtomicBool;
        struct SignalOnDrop(Arc<AtomicBool>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let temp = tempfile::tempdir().unwrap();
        let worker_ended = Arc::new(AtomicBool::new(false));
        let worker = tokio::spawn({
            let ended = Arc::clone(&worker_ended);
            async move {
                let _guard = SignalOnDrop(ended);
                tokio::time::sleep(Duration::from_secs(3_600)).await;
            }
        });
        let handle = TvHlsHandle {
            session: Arc::new(Session::new()),
            session_id: 7,
            worker: Some(worker),
            origin: Arc::new(HlsOrigin::new(temp.path().join("chan"), 6, 3, 6)),
            lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            generation: 0,
            stop_timeout: Duration::from_secs(3_600),
            _permit: None,
        };
        let shutdown = tokio::spawn(handle.shutdown());
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        shutdown.abort();
        let _ = shutdown.await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert!(worker_ended.load(Ordering::SeqCst), "dropping the handle must abort the still-running worker");
    }

    struct EndlessPlayout;

    fn endless_plan(end_utc_ms: u64) -> TvPlayoutItemPlan {
        TvPlayoutItemPlan {
            candidate_id: "a".to_string(),
            is_slate: false,
            duration_ms: 4000,
            offset_ms: 0,
            end_utc_ms: Some(end_utc_ms),
            start_utc_ms: None,
        }
    }

    impl TvPlayoutSource for EndlessPlayout {
        fn initial_item(
            &self,
            _start_id: &str,
            _start_offset_ms: u64,
            _start_utc_ms: Option<u64>,
        ) -> Option<TvPlayoutItemPlan> {
            Some(endless_plan(epoch_ms_now().saturating_add(4000)))
        }

        fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
            Some(endless_plan(cursor_ms.saturating_add(4000)))
        }
    }

    #[test]
    fn initial_item_at_zero_offset_stays_on_the_covering_slot_when_it_just_started() {
        let now_ms = epoch_ms_now();
        let item = |candidate_id: &str, start_utc_ms: u64, duration_ms: u64| crate::tv::TvPlayoutItem {
            candidate_id: candidate_id.to_string(),
            kind: TvItemKind::Scheduled,
            schedule_index: Some(0),
            start_utc_ms,
            duration_ms,
        };
        let playout = TvPlayout::from_data(crate::tv::TvPlayoutData {
            anchor_utc_ms: now_ms.saturating_sub(1_740_000),
            horizon_ms: 14_400_000,
            items: vec![
                item("a", now_ms.saturating_sub(1_740_000), 1_800_000),
                item("b", now_ms.saturating_add(60_000), 1_800_000),
                item("a", now_ms.saturating_add(1_860_000), 2_700_000),
            ],
            enumerator_states: vec![],
            filler_state: AnyEnumerator::chronological().snapshot(),
            continuation: None,
            fingerprint: String::new(),
        });
        let plan = playout.initial_item("a", 0, None).unwrap();
        assert_eq!(plan.duration_ms, 1_800_000, "offset 0 must join the covering a, not the distant next a");
        assert_eq!(plan.end_utc_ms, Some(now_ms + 60_000));
    }

    #[test]
    fn existing_path_canonicalizes_a_relative_media_path() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("a.mkv");
        std::fs::write(&target, b"x").unwrap();
        let target = target.canonicalize().unwrap();
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let cwd_parts: Vec<std::ffi::OsString> = cwd.components().map(|c| c.as_os_str().to_os_string()).collect();
        let target_parts: Vec<std::ffi::OsString> = target.components().map(|c| c.as_os_str().to_os_string()).collect();
        let common = cwd_parts.iter().zip(&target_parts).take_while(|(a, b)| a == b).count();
        let mut relative = PathBuf::new();
        for _ in common..cwd_parts.len() {
            relative.push("..");
        }
        for part in &target_parts[common..] {
            relative.push(part);
        }
        let info = TvVideoInfo::new(relative, "A", 4000);
        assert_eq!(existing_path(&info), Some(target));
    }

    #[test]
    fn partial_remainder_ms_reports_only_uncovered_spans_above_one_frame() {
        assert_eq!(partial_remainder_ms(30_000, 6_000, 25), Some(24_000));
        assert_eq!(partial_remainder_ms(4_000, 0, 25), Some(4_000));
        assert_eq!(partial_remainder_ms(4_000, 4_000, 25), None);
        assert_eq!(partial_remainder_ms(4_000, 4_001, 25), None);
        assert_eq!(partial_remainder_ms(4_000, 3_961, 25), None);
        assert_eq!(partial_remainder_ms(4_000, 3_960, 25), Some(40));
    }

    #[test]
    fn chunk_below_frame_uses_exact_frame_boundaries() {
        assert!(chunk_below_frame(0, 25));
        assert!(chunk_below_frame(39, 25));
        assert!(!chunk_below_frame(40, 25));
        assert!(chunk_below_frame(16, 60));
        assert!(!chunk_below_frame(17, 60));
        assert!(!chunk_below_frame(1, 0));
    }

    #[test]
    fn absolutize_path_only_rewrites_paths_with_a_separator() {
        assert_eq!(absolutize_path(Path::new("ffmpeg")), PathBuf::from("ffmpeg"));
        assert_eq!(absolutize_path(Path::new("/usr/bin/ffmpeg")), PathBuf::from("/usr/bin/ffmpeg"));
        assert_eq!(absolutize_path(Path::new("media/a.mkv")), std::env::current_dir().unwrap().join("media/a.mkv"));
    }

    #[cfg(unix)]
    fn write_script(temp: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = temp.join("fake-ffmpeg.sh");
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[cfg(unix)]
    const WRITE_SEGMENT_SH: &str = "last=\"\"\nstart=0\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-start_number\" ]; then start=\"$a\"; fi; prev=\"$a\"; last=\"$a\"; done\ndir=$(dirname \"$last\")\nname=$(printf 'seg-%06d.ts' \"$start\")\nprintf x > \"$dir/$name\"\nprintf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n#EXTINF:4.000000,\\n%s\\n' \"$start\" \"$name\" > \"$last\"\n";

    #[cfg(unix)]
    #[tokio::test]
    async fn zero_segment_file_chunk_falls_back_to_a_slate_chunk() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let body = format!(
            "#!/bin/sh\necho \"$@\" >> calls.log\nfor a in \"$@\"; do case \"$a\" in *.mkv) exit 1;; esac; done\n{WRITE_SEGMENT_SH}exit 0\n"
        );
        let script = write_script(temp.path(), &body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(media, "A", 4000))]));
        let pipeline =
            TvHlsPipeline::with_playout_source(settings, "input::Prime", source, Arc::new(EndlessPlayout), None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut records = Vec::new();
        while Instant::now() < deadline {
            records = origin.records().await;
            if !records.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        pipeline.stop(handle).await;
        assert!(!records.is_empty(), "a file chunk with zero segments must fall back to slate");
        assert_eq!(records[0].name, "seg-000000.ts");
    }

    struct LongItemPlayout;

    impl TvPlayoutSource for LongItemPlayout {
        fn initial_item(
            &self,
            _start_id: &str,
            _start_offset_ms: u64,
            _start_utc_ms: Option<u64>,
        ) -> Option<TvPlayoutItemPlan> {
            Some(TvPlayoutItemPlan {
                candidate_id: "a".to_string(),
                is_slate: false,
                duration_ms: 180_000,
                offset_ms: 0,
                end_utc_ms: Some(epoch_ms_now().saturating_add(180_000)),
                start_utc_ms: None,
            })
        }

        fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
            Some(TvPlayoutItemPlan {
                candidate_id: "a".to_string(),
                is_slate: false,
                duration_ms: 180_000,
                offset_ms: 0,
                end_utc_ms: Some(cursor_ms.saturating_add(180_000)),
                start_utc_ms: None,
            })
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn position_advances_past_the_first_chunk_of_a_long_item() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let count_file = temp.path().join("count");
        let calls_file = temp.path().join("calls.log");
        // Each chunk call covers its 60 s span with fifteen 4 s
        // segments; the second chunk stalls inside its encoding so
        // the test can read the live position mid-chunk.
        let count_quoted = format!("'{}'", count_file.display());
        let calls_quoted = format!("'{}'", calls_file.display());
        let body = format!(
            "#!/bin/sh\nn=0\n[ -f {count_quoted} ] && n=$(cat {count_quoted})\nn=$((n+1))\nprintf %s \"$n\" > {count_quoted}\necho call >> {calls_quoted}\nif [ \"$n\" = \"2\" ]; then sleep 30; fi\nlast=\"\"\nstart=0\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-start_number\" ]; then start=\"$a\"; fi; prev=\"$a\"; last=\"$a\"; done\ndir=$(dirname \"$last\")\nprintf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n' \"$start\" > \"$last\"\ni=0\nwhile [ \"$i\" -lt 15 ]; do\nidx=$((start+i))\nname=$(printf 'seg-%06d.ts' \"$idx\")\nprintf x > \"$dir/$name\"\nprintf '#EXTINF:4.000000,\\n%s\\n' \"$name\" >> \"$last\"\ni=$((i+1))\ndone\nexit 0\n",
        );
        let script = write_script(temp.path(), &body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(media, "A", 180_000))]));
        let pipeline =
            TvHlsPipeline::with_playout_source(settings, "input::Prime", source, Arc::new(LongItemPlayout), None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let calls = std::fs::read_to_string(&calls_file).unwrap_or_default();
            if calls.lines().count() >= 2 {
                break;
            }
            assert!(Instant::now() < deadline, "second chunk must start encoding");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (candidate_id, position_ms, _) = handle.position().unwrap();
        pipeline.stop(handle).await;
        assert_eq!(candidate_id, "a");
        assert!(
            (60_000..120_000).contains(&position_ms),
            "position {position_ms} must be inside the second chunk span"
        );
    }

    #[tokio::test]
    async fn reap_chunk_confirms_only_a_successful_wait() {
        // No child to wait on: the exit stays unconfirmed, which
        // fences the worker from reusing the directory.
        let mut drain_child = tokio::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("true spawns");
        let (tail, task) = spawn_stderr_drain(drain_child.stderr.take().expect("piped stderr"));
        drop(drain_child);
        let spawned = SpawnedChunk { child: None, exit_confirmed: false, stderr_tail: tail, stderr_task: task };
        let (missing_audio, confirmed) = reap_chunk("chunk", spawned).await;
        assert!(!missing_audio);
        assert!(!confirmed, "a missing child cannot confirm exit");

        // An exited child confirms on the fast path.
        let mut child = tokio::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("true spawns");
        let stderr = child.stderr.take().expect("piped stderr");
        let (tail, task) = spawn_stderr_drain(stderr);
        let spawned = SpawnedChunk { child: Some(child), exit_confirmed: false, stderr_tail: tail, stderr_task: task };
        let (_, confirmed) = reap_chunk("chunk", spawned).await;
        assert!(confirmed, "a successful wait confirms the exit");
    }

    /// Dropping an unconfirmed chunk child (the forced-abort
    /// path) hands it to the retention task, which kills and
    /// waits it: the pid leaves /proc instead of lingering as a
    /// zombie the worker never reaped.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_unconfirmed_chunk_child_is_reaped_by_retention() {
        let mut command = tokio::process::Command::new("sleep");
        command
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().expect("sleep spawns");
        let pid = child.id().expect("sleep pid");
        let stderr = child.stderr.take().expect("piped stderr");
        let (stderr_tail, stderr_task) = spawn_stderr_drain(stderr);
        drop(SpawnedChunk { child: Some(child), exit_confirmed: false, stderr_tail, stderr_task });
        let proc_dir = format!("/proc/{pid}");
        let proc_entry = std::path::Path::new(&proc_dir);
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_entry.exists() {
            assert!(Instant::now() < deadline, "retention must reap the dropped chunk child");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn always_failing_ffmpeg_exits_the_worker_and_reports_the_failure() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let script = write_script(temp.path(), "#!/bin/sh\necho call >> calls.log\nexit 1\n");
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(media, "A", 4000))]));
        let pipeline =
            TvHlsPipeline::with_playout_source(settings, "input::Prime", source, Arc::new(EndlessPlayout), None);
        let reported: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let reported_hook = Arc::clone(&reported);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            reported_hook.lock().unwrap().push(session_id);
        }));
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let session_id = handle.session_id();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !handle.is_dead() {
            assert!(Instant::now() < deadline, "worker must exit when file and slate chunks both fail");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(reported.lock().unwrap().clone(), vec![session_id]);
        pipeline.stop(handle).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slate_text_retry_runs_before_the_hwaccel_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let body = format!(
            "#!/bin/sh\necho \"$@\" >> calls.log\nfor a in \"$@\"; do case \"$a\" in *drawtext*) exit 1;; esac; done\n{WRITE_SEGMENT_SH}exit 0\n"
        );
        let script = write_script(temp.path(), &body);
        let now_ms = epoch_ms_now();
        let item = |candidate_id: &str, start_utc_ms: u64| crate::tv::TvPlayoutItem {
            candidate_id: candidate_id.to_string(),
            kind: TvItemKind::Scheduled,
            schedule_index: Some(0),
            start_utc_ms,
            duration_ms: 4000,
        };
        let playout = Arc::new(TvPlayout::from_data(crate::tv::TvPlayoutData {
            anchor_utc_ms: now_ms,
            horizon_ms: 12_000,
            items: vec![item("gone", now_ms), item("a", now_ms + 4000), item("a", now_ms + 8000)],
            enumerator_states: vec![],
            filler_state: AnyEnumerator::chronological().snapshot(),
            continuation: None,
            fingerprint: String::new(),
        }));
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.hwaccel = TvHwaccel::Vaapi;
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(media, "A", 4000))]));
        let pipeline = TvHlsPipeline::new(settings, "input::Prime", source, playout, None);
        let handle = pipeline.start("gone", 0, None).await.unwrap();
        let calls_path = pipeline.origin().dir().join("calls.log");
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut file_call = String::new();
        while Instant::now() < deadline {
            let calls = std::fs::read_to_string(&calls_path).unwrap_or_default();
            if let Some(line) = calls.lines().find(|line| line.contains("a.mkv")) {
                file_call = line.to_string();
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        pipeline.stop(handle).await;
        assert!(!file_call.is_empty(), "worker must reach the file chunk after the slate");
        assert!(file_call.contains("h264_vaapi"), "hwaccel must survive a fontless slate: {file_call}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn chunk_stalled_after_its_first_segment_is_reaped() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let body = format!("#!/bin/sh\n{WRITE_SEGMENT_SH}sleep 30\n");
        let script = write_script(temp.path(), &body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.segment_ms = 1000;
        settings.startup_timeout = Duration::from_millis(200);
        settings.poll_interval = Duration::from_millis(10);
        let dir = temp.path().join("chan");
        std::fs::create_dir_all(&dir).unwrap();
        let origin = HlsOrigin::new(dir, 6, 3, 6);
        let generation = origin.generation().await;
        let session = Arc::new(Session::new());
        let chunk = ChunkPlan {
            candidate_id: "a".into(),
            source_path: Some(media),
            seek_ms: 0,
            take_ms: 4000,
            ts_offset_ms: 0,
            discontinuity: false,
            first_in_item: true,
        };
        let mut encode = WorkerEncodeState::new(TvHwaccel::None);
        let finished = tokio::time::timeout(
            Duration::from_secs(10),
            encode.run_chunk_with_retries(&settings, &chunk, generation, &origin, &session, &shared_vec()),
        )
        .await
        .is_ok();
        assert!(finished, "a chunk with no progress after its first segment must be reaped");
        assert_eq!(origin.records().await.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn second_start_stops_the_first_worker_before_spawning_its_own() {
        let temp = tempfile::tempdir().unwrap();
        let body = format!("#!/bin/sh\necho $$ >> pids.log\n{WRITE_SEGMENT_SH}sleep 20\n");
        let script = write_script(temp.path(), &body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        let playout = Arc::new(two_item_playout(epoch_ms_now()));
        let pipeline = Arc::new(TvHlsPipeline::new(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            playout,
            None,
        ));
        let first = pipeline.start("a", 0, None).await.unwrap();
        let pids_path = pipeline.origin().dir().join("pids.log");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut first_pid = String::new();
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&pids_path) {
                if let Some(line) = text.lines().next() {
                    first_pid = line.trim().to_string();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!first_pid.is_empty(), "first worker must spawn its chunk");
        let second = pipeline.start("a", 0, None).await.unwrap();
        let proc_path = PathBuf::from(format!("/proc/{first_pid}"));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut first_reaped = proc_path.exists();
        while Instant::now() < deadline {
            first_reaped = !proc_path.exists();
            if first_reaped && pipeline.spawned_pids().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let second_spawned = pipeline.spawned_pids().len() >= 2;
        pipeline.stop(second).await;
        pipeline.stop(first).await;
        assert!(first_reaped, "second start must reap the first worker child {first_pid}");
        assert!(second_spawned, "second start must spawn its own worker chunk");
    }

    /// A file chunk that stalls after its first segment covers
    /// only part of its span. The uncovered remainder must play
    /// the slate so the media timeline has no hole.
    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_file_chunk_slates_its_uncovered_remainder() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let body = "#!/bin/sh\n\
            echo \"$@\" >> calls.log\n\
            last=\"\"\nstart=0\ntake=0\nprev=\"\"\n\
            for a in \"$@\"; do\n\
              if [ \"$prev\" = \"-start_number\" ]; then start=\"$a\"; fi\n\
              if [ \"$prev\" = \"-t\" ]; then take=\"$a\"; fi\n\
              prev=\"$a\"\nlast=\"$a\"\n\
            done\n\
            dir=$(dirname \"$last\")\n\
            name=$(printf 'seg-%06d.ts' \"$start\")\n\
            printf x > \"$dir/$name\"\n\
            case \"$@\" in\n\
              *\".mkv\"*)\n\
                printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n#EXTINF:1.000000,\\n%s\\n' \"$start\" \"$name\" > \"$last\"\n\
                sleep 30\n\
                ;;\n\
              *)\n\
                printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n#EXTINF:%s.000000,\\n%s\\n' \"$start\" \"${take%%.*}\" \"$name\" > \"$last\"\n\
                ;;\n\
            esac\n\
            exit 0\n";
        let script = write_script(temp.path(), body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.segment_ms = 1000;
        settings.startup_timeout = Duration::from_millis(200);
        settings.poll_interval = Duration::from_millis(10);
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(media, "A", 4000))]));
        let pipeline =
            TvHlsPipeline::with_playout_source(settings, "input::Prime", source, Arc::new(EndlessPlayout), None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut records = Vec::new();
        while Instant::now() < deadline {
            records = origin.records().await;
            if records.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let durations: Vec<u64> = records.iter().map(|record| record.duration_ms).collect();
        let calls = std::fs::read_to_string(origin.dir().join("calls.log")).unwrap_or_default();
        pipeline.stop(handle).await;
        assert_eq!(durations.get(..2), Some(&[1000, 3000][..]), "the 3 s remainder must be slated");
        assert!(
            calls.lines().any(|line| line.contains("color=") && line.contains("-t 3")),
            "slate cover call: {calls}"
        );
    }

    /// Every call writes one 1 s segment and then stalls. A file
    /// chunk stalls after 1 s of its 4 s span and its 3 s slate
    /// cover stalls after 1 s: the uncovered span must fail the
    /// worker instead of leaving a timeline hole.
    #[cfg(unix)]
    #[tokio::test]
    async fn slate_cover_stalling_mid_remainder_fails_the_worker() {
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("a.mkv");
        std::fs::write(&media, b"x").unwrap();
        let body = "#!/bin/sh\n\
            last=\"\"\nstart=0\nprev=\"\"\n\
            for a in \"$@\"; do\n\
              if [ \"$prev\" = \"-start_number\" ]; then start=\"$a\"; fi\n\
              prev=\"$a\"\nlast=\"$a\"\n\
            done\n\
            dir=$(dirname \"$last\")\n\
            name=$(printf 'seg-%06d.ts' \"$start\")\n\
            printf x > \"$dir/$name\"\n\
            printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n#EXTINF:1.000000,\\n%s\\n' \"$start\" \"$name\" > \"$last\"\n\
            sleep 30\n\
            exit 0\n";
        let script = write_script(temp.path(), body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.segment_ms = 1000;
        settings.startup_timeout = Duration::from_millis(200);
        settings.poll_interval = Duration::from_millis(10);
        let source = Arc::new(StaticTvVideoSource::new(vec![("a".to_string(), TvVideoInfo::new(media, "A", 4000))]));
        let pipeline =
            TvHlsPipeline::with_playout_source(settings, "input::Prime", source, Arc::new(EndlessPlayout), None);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let deadline = Instant::now() + Duration::from_secs(15);
        while !handle.is_dead() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let dead = handle.is_dead();
        let durations: Vec<u64> = origin.records().await.iter().map(|record| record.duration_ms).collect();
        pipeline.stop(handle).await;
        assert!(dead, "a slate cover that stalls mid-remainder must fail the worker");
        assert_eq!(durations, [1000, 1000], "file segment and partial slate segment only");
    }

    struct EndlessSlatePlayout;

    impl TvPlayoutSource for EndlessSlatePlayout {
        fn initial_item(
            &self,
            _start_id: &str,
            _start_offset_ms: u64,
            _start_utc_ms: Option<u64>,
        ) -> Option<TvPlayoutItemPlan> {
            Some(TvPlayoutItemPlan {
                candidate_id: "slate".to_string(),
                is_slate: true,
                duration_ms: 4000,
                offset_ms: 0,
                end_utc_ms: Some(epoch_ms_now().saturating_add(4000)),
                start_utc_ms: None,
            })
        }

        fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
            Some(TvPlayoutItemPlan {
                candidate_id: "slate".to_string(),
                is_slate: true,
                duration_ms: 4000,
                offset_ms: 0,
                end_utc_ms: Some(cursor_ms.saturating_add(4000)),
                start_utc_ms: None,
            })
        }
    }

    /// A planned slate chunk that stalls after 1 s of its 4 s span
    /// must fail the worker instead of leaving a timeline hole.
    #[cfg(unix)]
    #[tokio::test]
    async fn planned_slate_stalling_mid_chunk_fails_the_worker() {
        let temp = tempfile::tempdir().unwrap();
        let body = "#!/bin/sh\n\
            last=\"\"\nstart=0\nprev=\"\"\n\
            for a in \"$@\"; do\n\
              if [ \"$prev\" = \"-start_number\" ]; then start=\"$a\"; fi\n\
              prev=\"$a\"\nlast=\"$a\"\n\
            done\n\
            dir=$(dirname \"$last\")\n\
            name=$(printf 'seg-%06d.ts' \"$start\")\n\
            printf x > \"$dir/$name\"\n\
            printf '#EXTM3U\\n#EXT-X-VERSION:3\\n#EXT-X-TARGETDURATION:4\\n#EXT-X-MEDIA-SEQUENCE:%s\\n#EXTINF:1.000000,\\n%s\\n' \"$start\" \"$name\" > \"$last\"\n\
            sleep 30\n\
            exit 0\n";
        let script = write_script(temp.path(), body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.segment_ms = 1000;
        settings.startup_timeout = Duration::from_millis(200);
        settings.poll_interval = Duration::from_millis(10);
        let pipeline = TvHlsPipeline::with_playout_source(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            Arc::new(EndlessSlatePlayout),
            None,
        );
        let handle = pipeline.start("slate", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let deadline = Instant::now() + Duration::from_secs(12);
        while !handle.is_dead() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let dead = handle.is_dead();
        let durations: Vec<u64> = origin.records().await.iter().map(|record| record.duration_ms).collect();
        pipeline.stop(handle).await;
        assert!(dead, "a planned slate that stalls mid-chunk must fail the worker");
        assert_eq!(durations, [1000], "only the partial slate segment stands");
    }

    /// A start must not reuse the channel directory while the
    /// previous worker is still alive past the stop timeout.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn start_fails_while_the_previous_worker_is_still_alive() {
        let temp = tempfile::tempdir().unwrap();
        let body = format!("#!/bin/sh\n{WRITE_SEGMENT_SH}exit 0\n");
        let script = write_script(temp.path(), &body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.stop_timeout = Duration::from_millis(200);
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_seen = Arc::clone(&hook_calls);
        let hook_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_entered_seen = Arc::clone(&hook_entered);
        let pipeline = Arc::new(TvHlsPipeline::new(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            Arc::new(two_item_playout(epoch_ms_now())),
            None,
        ));
        pipeline.set_transition_hook(Arc::new(move |_id, _offset, _start_utc_ms| {
            if hook_seen.fetch_add(1, Ordering::SeqCst) == 0 {
                hook_entered_seen.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(1500));
            }
        }));
        let first = pipeline.start("a", 0, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !hook_entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "first worker must reach its transition hook");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let second = pipeline.start("a", 0, None).await;
        let second_failed = second.is_err();
        assert!(second_failed, "start must fail while the previous worker is still alive");
        // Joining the first handle waits for its actual task end
        // past the hook sleep; only then may a retry start succeed.
        pipeline.stop(first).await;
        let retry = pipeline.start("a", 0, None).await.unwrap();
        pipeline.stop(retry).await;
    }

    /// The first worker past its stop timeout sits in a
    /// cancellable await that ignores stop (reaping a chunk whose
    /// stderr pipe a sleeping grandchild still holds). The abort
    /// in start must free it so the second start proceeds well
    /// before the reap would finish on its own.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn start_aborts_a_worker_stuck_past_the_stop_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let body = format!("#!/bin/sh\n{WRITE_SEGMENT_SH}sleep 30\n");
        let script = write_script(temp.path(), &body);
        let mut settings = fast_settings(temp.path());
        settings.ffmpeg_path = script;
        settings.stop_timeout = Duration::from_millis(200);
        settings.poll_interval = Duration::from_millis(10);
        let pipeline = Arc::new(TvHlsPipeline::new(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            Arc::new(two_item_playout(epoch_ms_now())),
            None,
        ));
        let first = pipeline.start("a", 0, None).await.unwrap();
        let origin = Arc::clone(pipeline.origin());
        let deadline = Instant::now() + Duration::from_secs(10);
        while origin.records().await.is_empty() {
            assert!(Instant::now() < deadline, "first worker must register a segment");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let second = pipeline.start("a", 0, None).await;
        let second_ok = second.is_ok();
        assert!(second_ok, "start must proceed after aborting the stuck previous worker");
        let second = second.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while origin.records().await.is_empty() {
            assert!(Instant::now() < deadline, "second worker must register a segment");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pipeline.stop(second).await;
        pipeline.stop(first).await;
    }

    /// Dropping the handle before the spawned worker ever polls
    /// aborts it before its done guard exists. The next start
    /// must still see the worker as done instead of waiting out
    /// both stop timeouts and wedging the slot.
    #[tokio::test]
    async fn dropping_the_handle_before_the_worker_polls_still_signals_done() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = fast_settings(temp.path());
        settings.stop_timeout = Duration::from_millis(200);
        let pipeline = Arc::new(TvHlsPipeline::new(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            Arc::new(two_item_playout(epoch_ms_now())),
            None,
        ));
        let first = pipeline.start("a", 0, None).await.unwrap();
        drop(first);
        let second = pipeline.start("a", 0, None).await;
        assert!(second.is_ok(), "start after abort-before-poll must not wedge on the old worker");
        pipeline.stop(second.unwrap()).await;
    }

    /// Cancelling a start while it waits for the previous worker
    /// must not drop the previous worker from its slot: the next
    /// start would skip the wait and share the channel directory
    /// with the old worker.
    #[tokio::test]
    async fn cancelling_a_start_during_the_previous_wait_keeps_the_previous_worker_slotted() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = fast_settings(temp.path());
        settings.stop_timeout = Duration::from_secs(3_600);
        let pipeline = Arc::new(TvHlsPipeline::new(
            settings,
            "input::Prime",
            Arc::new(StaticTvVideoSource::default()),
            Arc::new(two_item_playout(epoch_ms_now())),
            None,
        ));
        let previous = Arc::new(Session::new());
        *pipeline.active_session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(Arc::clone(&previous));
        let sleeper = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(3_600)).await });
        *pipeline.active_abort.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sleeper.abort_handle());
        let start_task = tokio::spawn({
            let pipeline = Arc::clone(&pipeline);
            async move { pipeline.start("a", 0, None).await }
        });
        // The start signals the previous worker right before it
        // waits for its exit; spin until that point so the slot
        // assertions below run inside the wait, not before it.
        let mut reached_wait = false;
        for _ in 0..100_000 {
            if previous.stop_requested() {
                reached_wait = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(reached_wait, "start must reach the previous-worker wait");
        let slotted_during = {
            let slot = pipeline.active_session.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.as_ref().is_some_and(|held| Arc::ptr_eq(held, &previous))
        };
        assert!(slotted_during, "previous worker must stay slotted while start waits for it");
        start_task.abort();
        let _ = start_task.await;
        let slotted_after = {
            let slot = pipeline.active_session.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.as_ref().is_some_and(|held| Arc::ptr_eq(held, &previous))
        };
        assert!(slotted_after, "cancelling start must not drop the previous worker from its slot");
        previous.mark_worker_done();
        sleeper.abort();
        let handle = pipeline.start("a", 0, None).await.unwrap();
        pipeline.stop(handle).await;
    }
}
