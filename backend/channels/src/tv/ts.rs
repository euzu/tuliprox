//! Continuous MPEG-TS remuxer of one TV channel.
//!
//! One ffmpeg process per channel copies the channel segments
//! (`-c copy`) into a continuous MPEG-TS stream. A feeder task
//! writes segment files to the remuxer stdin in origin record
//! order, starting one media-time budget behind the live edge
//! of a warm origin. Feeding the
//! playlist file instead would let the HLS demuxer jump its
//! sliding window at encoder chunk bursts: the demuxer skips
//! ahead or exits on the timestamp jump its snapshot expiry
//! creates. Raw segment order has no playlist snapshot to
//! expire, and the pipe itself paces the feeder by remuxer
//! consumption.
//!
//! `-re` paces the remuxer by input timestamps. Segment files
//! register in chunk bursts (one encoder chunk span at a time),
//! so unpaced consumption would burst a minute of media and
//! then starve; `-re` spreads the same media at realtime rate.
//! `-copyts` keeps the encoder timeline, whose offsets already
//! grow monotonically across chunks and items, so PCR stays
//! monotonic across item boundaries. `-muxdelay 0` cuts the
//! startup delay. `+discardcorrupt` drops the packet whose DTS
//! dips at a chunk join (cross-segment B-frame reorder) instead
//! of letting the demuxer treat the join as damage. Retention
//! of segment files covers the feeder lag this pacing creates
//! (see `TvHlsSettings::retained_segments`); the origin
//! registers only closed segments, so the feed never carries a
//! partial segment.
//!
//! Remuxer output passes one `TsSpliceAligner`, which holds the
//! first bytes until a PAT/PMT plus keyframe boundary and returns
//! whole 188-byte packets. A cutter then flushes one fan-out chunk
//! per random access point, so every chunk starts at a clean
//! boundary and a subscriber with a small lead starts decoding at
//! once. The writer never waits for readers; the ring evicts.

use crate::{
    fanout::RingFanout,
    process_util::{log_stderr_tail, shared_vec, spawn_stderr_drain, SessionCore, SharedVec},
    supervisor::{Pipeline, PipelineError},
    tv::hls::{HlsOrigin, SegmentRecord, TvHlsSettings},
};
use bytes::Bytes;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::JoinHandle,
};
use tuliprox_mpegts::{
    packet::TS_PACKET_SIZE,
    splice::{SpliceOutput, TsRandomAccessScanner, TsSpliceAligner},
};

/// Fan-out chunks a new TS subscriber replays. One chunk spans one
/// GOP (2 s of media), so the initial burst stays below the HLS
/// lead at a few seconds.
pub const TS_LEAD_CHUNKS: usize = 2;

/// Read size for remuxer stdout.
const READ_BUF: usize = 32 * 1024;
/// Aligner hold budget for the first random access point.
const ALIGNER_BUDGET_BYTES: usize = 4 * 1024 * 1024;
const FIRST_RAP_BUDGET: Duration = Duration::from_secs(10);
/// Origin readiness poll cadence at start.
/// Settings of one channel TS remuxer. `ffmpeg_path` defaults to a
/// plain `ffmpeg` PATH lookup, matching the HLS encoder settings.
#[derive(Debug, Clone)]
pub struct TvTsSettings {
    pub ffmpeg_path: PathBuf,
    /// GOP-sized chunks retained for joining subscribers.
    pub fanout_capacity_chunks: usize,
    /// Hard bound for one fan-out chunk when no random access
    /// point appears (a pathological stream without keyframes).
    pub max_chunk_bytes: usize,
    /// Wait for the first origin segment before the start fails.
    pub startup_timeout: Duration,
    /// Feeder poll cadence for new origin segments.
    pub poll_interval: Duration,
    /// Grace for feeder and reader tasks to end after a stop signal.
    pub stop_timeout: Duration,
}

impl Default for TvTsSettings {
    fn default() -> Self {
        Self {
            ffmpeg_path: PathBuf::from("ffmpeg"),
            fanout_capacity_chunks: 12,
            max_chunk_bytes: 8 * 1024 * 1024,
            startup_timeout: Duration::from_secs(15),
            poll_interval: Duration::from_millis(200),
            stop_timeout: Duration::from_secs(5),
        }
    }
}

/// Remuxer arguments for the segment pipe on stdin. Video and
/// audio map explicitly so subtitle or data streams never reach
/// TS viewers; the encoder segments carry only video and audio
/// anyway.
pub fn build_remux_args() -> Vec<String> {
    vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-fflags".into(),
        "+discardcorrupt".into(),
        "-re".into(),
        "-f".into(),
        "mpegts".into(),
        "-i".into(),
        "pipe:0".into(),
        "-map".into(),
        "0:v".into(),
        "-map".into(),
        "0:a".into(),
        "-c".into(),
        "copy".into(),
        "-copyts".into(),
        "-muxdelay".into(),
        "0".into(),
        "-f".into(),
        "mpegts".into(),
        "-flush_packets".into(),
        "1".into(),
        "pipe:1".into(),
    ]
}

/// Cuts an aligned TS byte stream into chunks that start at random
/// access points. Bytes before the first random access point are
/// dropped; later cuts flush at each new point. A chunk that grows
/// past the bound without a point flushes whole packets anyway, so
/// memory stays bounded on a stream without keyframes.
struct TsChunkCutter {
    scanner: TsRandomAccessScanner,
    buffer: Vec<u8>,
    /// Stream bytes already flushed or dropped.
    base: u64,
    seen_rap: bool,
    max_chunk_bytes: usize,
}

impl TsChunkCutter {
    fn new(max_chunk_bytes: usize) -> Self {
        Self {
            scanner: TsRandomAccessScanner::new(),
            buffer: Vec::new(),
            base: 0,
            seen_rap: false,
            max_chunk_bytes: max_chunk_bytes.max(TS_PACKET_SIZE),
        }
    }

    /// Feeds the next aligned bytes and returns completed chunks.
    /// The scanner returns only the newest random access point of
    /// one observe call, so the input is observed one packet at a
    /// time and every point cuts in order. A chunk that grows past
    /// the bound flushes exactly the bound in whole packets.
    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        if bytes.is_empty() {
            return chunks;
        }
        let cap = self.max_chunk_bytes / TS_PACKET_SIZE * TS_PACKET_SIZE;
        for piece in bytes.chunks(TS_PACKET_SIZE) {
            let rap = self.scanner.observe(piece);
            self.buffer.extend_from_slice(piece);
            if rap == Some(self.base) {
                // The buffer already starts at a random access point.
                self.seen_rap = true;
            }
            if let Some(position) = rap.filter(|position| *position > self.base) {
                let cut = usize::try_from(position - self.base).unwrap_or(usize::MAX).min(self.buffer.len());
                if cut > 0 {
                    let drained: Vec<u8> = self.buffer.drain(..cut).collect();
                    self.base = self.base.saturating_add(u64::try_from(cut).unwrap_or(0));
                    // The first cut drops the head before the first
                    // clean boundary; later cuts flush complete chunks.
                    if self.seen_rap {
                        chunks.push(drained);
                    }
                    self.seen_rap = true;
                }
            }
            while self.buffer.len() > cap {
                let drained: Vec<u8> = self.buffer.drain(..cap).collect();
                self.base = self.base.saturating_add(u64::try_from(cap).unwrap_or(0));
                chunks.push(drained);
            }
        }
        chunks
    }

    /// Flushes the held remainder at stream end.
    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.buffer.is_empty() {
            return None;
        }
        let chunk = std::mem::take(&mut self.buffer);
        self.base = self.base.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
        Some(chunk)
    }
}

struct Session {
    core: SessionCore,
}

impl std::ops::Deref for Session {
    type Target = SessionCore;

    fn deref(&self) -> &Self::Target { &self.core }
}

impl Session {
    fn new() -> Self { Self { core: SessionCore::new() } }

    fn mark_reader_done(&self) { self.core.mark_done(); }

    fn reader_done(&self) -> bool { self.core.done() }
}

/// Called from the reader task when the remuxer ends without a stop
/// signal (child exit, read error, vanished playlist), with the id
/// of the session that ended. The host reports the failure for that
/// session to the supervisor, which backs off instead of restarting
/// at once and ignores reports from replaced sessions. The hook must
/// not block the reader.
type FailureHook = Arc<dyn Fn(u64) + Send + Sync>;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// One spawned remuxer child. Dropping the child kills it
/// (`kill_on_drop`); the reader still waits on every exit path so
/// no zombie is left behind. A drop before the exit was
/// confirmed (shutdown abort path) hands the child to a
/// retention task that kills and waits it, so ownership
/// survives the drop and replacement never treats the remuxer
/// as reaped while its exit is unconfirmed.
struct Spawned {
    child: Option<Child>,
    exit_confirmed: bool,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr_tail: SharedVec<u8>,
    stderr_task: JoinHandle<()>,
}

impl Drop for Spawned {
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

fn spawn_remuxer(
    settings: &TvTsSettings,
    args: &[String],
    spawned_pids: &SharedVec<u32>,
) -> Result<Spawned, PipelineError> {
    let mut command = Command::new(&settings.ffmpeg_path);
    command
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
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
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    Ok(Spawned { child: Some(child), exit_confirmed: false, stdin, stdout, stderr_tail, stderr_task })
}

/// Kills a child when it still runs, waits for it, and joins the
/// stderr drain. The drain join is bounded so a wedged pipe cannot
/// hang the reader. Returns whether the child exit was confirmed
/// by a successful wait; an unconfirmed exit stays with the
/// retention task from the Drop impl instead of being treated
/// as reaped.
async fn reap(mut spawned: Spawned) -> bool {
    let mut confirmed = spawned.child.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))));
    if !confirmed {
        if let Some(child) = spawned.child.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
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
    log_stderr_tail("tv ts", "remuxer", &spawned.stderr_tail);
    confirmed
}

/// Sleeps one feeder poll interval or until the stop signal or
/// the reader end. Waits for a new origin segment, a stop request,
/// or the poll interval as a fallback for a registration missed
/// in between.
async fn sleep_poll(session: &Session, origin: &HlsOrigin, interval: Duration) {
    tokio::select! {
        biased;
        () = session.wait_stop() => {}
        () = session.wait_done() => {}
        () = origin.wait_changed(interval) => {}
    }
}

/// Media-time budget behind the live edge the feeder starts
/// at on a warm origin. It covers the wait to the next segment
/// registration (a chunk span at the encoder lead), so the
/// realtime-paced remuxer does not starve at the live edge.
/// Retention keeps at least this span on disk.
fn feeder_start_budget_ms() -> u64 { TvHlsSettings::default().remuxer_lag_ms() }

/// Position of the first record to feed: walk back from the
/// live edge until the records from there to the edge cover
/// `budget_ms` of media time. Bounded by the retained records.
fn feeder_start_position(records: &[SegmentRecord], budget_ms: u64) -> usize {
    let mut covered_ms = 0u64;
    for (offset, record) in records.iter().rev().enumerate() {
        covered_ms = covered_ms.saturating_add(record.duration_ms);
        if covered_ms >= budget_ms {
            return records.len().saturating_sub(1).saturating_sub(offset);
        }
    }
    0
}

/// Opens one origin segment for feeding. The generation check
/// after the open fences a reset that landed between the feeder
/// generation check and the open: the path alone cannot tell an
/// old segment from a new segment reusing its name.
async fn open_current_segment(origin: &HlsOrigin, name: &str, generation: u64) -> Option<tokio::fs::File> {
    let path = origin.segment_path(name).await?;
    let file = tokio::fs::File::open(&path).await.ok()?;
    if origin.generation().await != generation {
        return None;
    }
    Some(file)
}

/// Feeder task: writes segment files to the remuxer stdin in
/// origin record order, starting one media-time budget behind
/// the live edge of a warm origin so eviction stays well ahead
/// of the feeder. The write
/// blocks on the pipe, so stdin pace follows remuxer consumption;
/// between segments the feeder polls the origin at the settings
/// cadence. A segment that vanished before its open (retention
/// should prevent this) ends the feeder instead of skipping
/// ahead over the hole. When the origin
/// generation changes (the encoder restarted its timeline), the
/// feeder ends so the remuxer exits and the supervisor restarts
/// it on the new timeline, even if the new segment indexes already
/// ran past the feeder cursor.
#[allow(clippy::too_many_lines)]
async fn run_feeder<W>(mut stdin: W, origin: Arc<HlsOrigin>, session: Arc<Session>, poll_interval: Duration)
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut cursor: Option<u64> = None;
    let mut seen_generation: Option<u64> = None;
    let mut buffer = vec![0u8; READ_BUF];
    loop {
        if session.stop_requested() || session.reader_done() {
            return;
        }
        let (generation, records) = origin.records_with_generation().await;
        match seen_generation {
            None => seen_generation = Some(generation),
            Some(seen) if seen != generation => return,
            Some(_) => {}
        }
        if let Some(next) = cursor {
            if records.last().is_none_or(|record| record.index.saturating_add(1) < next) {
                return;
            }
        }
        let Some(first) = records.first() else {
            sleep_poll(&session, &origin, poll_interval).await;
            continue;
        };
        if let Some(next) = cursor {
            if next < first.index {
                // Retention evicted the segment this feeder was
                // about to read (short segments shrink the retained
                // span below the encoder lead). Ending here closes
                // the remuxer stdin, so the supervisor restarts the
                // pipeline on a fresh timeline instead of feeding a
                // silent timestamp jump.
                log::warn!(
                    "tv ts feeder segment {next} evicted before feed at {} (oldest retained {})",
                    origin.dir().display(),
                    first.index
                );
                return;
            }
        }
        let start_position = feeder_start_position(&records, feeder_start_budget_ms());
        let start = cursor.map_or(records[start_position].index, |next| next.max(first.index));
        let pending: Vec<&SegmentRecord> = records.iter().filter(|record| record.index >= start).collect();
        if pending.is_empty() {
            sleep_poll(&session, &origin, poll_interval).await;
            continue;
        }
        for record in pending {
            // Re-read the retained window per record: the snapshot
            // above may be stale by the time a long write unblocks.
            let (current_generation, current_records) = origin.records_with_generation().await;
            if current_generation != generation {
                return;
            }
            if let Some(first) = current_records.first() {
                if record.index < first.index {
                    log::warn!(
                        "tv ts feeder segment {} evicted before feed at {} (oldest retained {})",
                        record.index,
                        origin.dir().display(),
                        first.index
                    );
                    return;
                }
            }
            let Some(mut file) = open_current_segment(&origin, &record.name, generation).await else {
                // A segment that is gone while the generation is
                // unchanged leaves a hole in the timeline; end the
                // feeder so the supervisor restarts it cleanly.
                log::warn!("tv ts segment {} vanished before feed at {}", record.index, origin.dir().display());
                return;
            };
            cursor = Some(record.index.saturating_add(1));
            loop {
                if origin.generation().await != generation {
                    return;
                }
                match file.read(&mut buffer).await {
                    Ok(0) => break,
                    Err(error) => {
                        // A truncated segment must end the feed:
                        // continuing with the next segment would
                        // splice new bytes onto a partial segment
                        // in the same remuxer timeline.
                        log::warn!(
                            "tv ts feeder segment {} read failed at {}: {error}",
                            record.index,
                            origin.dir().display()
                        );
                        return;
                    }
                    Ok(count) => {
                        // Write in slices so an origin reset can
                        // interrupt a blocked write: a remuxer
                        // that stays alive without consuming
                        // stdin must not pin the feeder on the
                        // retired timeline until stop.
                        let mut written = 0usize;
                        while written < count {
                            let slice = &buffer[written..count];
                            let result = tokio::select! {
                                biased;
                                () = session.wait_stop() => None,
                                () = session.wait_done() => None,
                                () = tokio::time::sleep(poll_interval) => {
                                    if origin.generation().await != generation {
                                        return;
                                    }
                                    continue;
                                }
                                result = stdin.write(slice) => Some(result),
                            };
                            match result {
                                Some(Ok(n)) if n > 0 => written += n,
                                _ => return,
                            }
                        }
                    }
                }
            }
            if session.stop_requested() || session.reader_done() {
                return;
            }
        }
    }
}

fn emitted_pieces(output: SpliceOutput) -> Vec<Bytes> {
    match output {
        SpliceOutput::Hold => Vec::new(),
        SpliceOutput::Emit(bytes) => vec![bytes],
        SpliceOutput::EmitTwo(first, second) => vec![first, second],
    }
}

/// Closes the fan-out when dropped, so an aborted reader task
/// never leaves subscribers waiting on a dead stream.
struct FanoutCloseGuard {
    fanout: RingFanout<Bytes>,
}

impl Drop for FanoutCloseGuard {
    fn drop(&mut self) { self.fanout.close(); }
}

/// Reader task: owns the remuxer child, aligns its stdout, cuts
/// fan-out chunks at random access points, and closes the fan-out
/// when the stream ends. An end without a stop signal reports the
/// failure so the supervisor backs off before the next start.
async fn run_reader(
    mut spawned: Spawned,
    fanout: RingFanout<Bytes>,
    session: Arc<Session>,
    settings: TvTsSettings,
    session_id: u64,
    failure_hook: Option<FailureHook>,
) {
    let _close_guard = FanoutCloseGuard { fanout: fanout.clone() };
    let Some(mut stdout) = spawned.stdout.take() else {
        session.mark_reader_done();
        if !reap(spawned).await {
            log::warn!("tv ts remuxer exit unconfirmed after reader end; retention task owns the child");
        }
        if !session.stop_requested() {
            if let Some(hook) = &failure_hook {
                hook(session_id);
            }
        }
        return;
    };
    let mut aligner = TsSpliceAligner::new(ALIGNER_BUDGET_BYTES, FIRST_RAP_BUDGET, FIRST_RAP_BUDGET, Duration::ZERO);
    aligner.begin_member(std::time::Instant::now());
    let mut cutter = TsChunkCutter::new(settings.max_chunk_bytes);
    let mut buffer = vec![0u8; READ_BUF];
    loop {
        if session.stop_requested() {
            break;
        }
        let read = tokio::select! {
            biased;
            () = session.wait_stop() => None,
            result = stdout.read(&mut buffer) => Some(result),
        };
        let Some(read) = read else { break };
        match read {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let bytes = Bytes::copy_from_slice(&buffer[..count]);
                for piece in emitted_pieces(aligner.push(bytes, std::time::Instant::now())) {
                    for chunk in cutter.feed(&piece) {
                        fanout.write(Bytes::from(chunk), None);
                    }
                }
            }
        }
    }
    let failed = !session.stop_requested();
    session.mark_reader_done();
    if let Some(chunk) = cutter.finish() {
        fanout.write(Bytes::from(chunk), None);
    }
    fanout.close();
    if !reap(spawned).await {
        log::warn!("tv ts remuxer exit unconfirmed at reader end; retention task owns the child");
    }
    if failed && !session.stop_requested() {
        if let Some(hook) = &failure_hook {
            hook(session_id);
        }
    }
}

/// Running remuxer session. Owns the feeder and reader tasks.
/// Stop signals both and joins them, so the child is reaped
/// before `shutdown` returns. Dropping the handle signals stop
/// and aborts the tasks; the child carries `kill_on_drop`.
pub struct TvTsHandle {
    session: Arc<Session>,
    session_id: u64,
    fanout: RingFanout<Bytes>,
    reader: Option<JoinHandle<()>>,
    feeder: Option<JoinHandle<()>>,
    stop_timeout: Duration,
}

impl TvTsHandle {
    /// Id of this session, carried by failure reports so the
    /// supervisor can fence late reports from older sessions.
    pub fn session_id(&self) -> u64 { self.session_id }

    /// True when the reader already ended, so installing this
    /// handle would only wedge listeners on a closed fan-out.
    pub fn is_dead(&self) -> bool { self.fanout.is_closed() || self.session.reader_done() }

    /// Signals stop and joins feeder and reader. Consumes the
    /// handle so a session cannot be shut down twice.
    pub async fn shutdown(mut self) {
        self.session.signal_stop();
        // Await in place and take only after each task finished or was
        // aborted: if the caller cancels this future, the handles must
        // still be here for Drop to abort the tasks.
        if let Some(task) = self.reader.as_mut() {
            if tokio::time::timeout(self.stop_timeout, &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        self.reader.take();
        if let Some(task) = self.feeder.as_mut() {
            if tokio::time::timeout(self.stop_timeout, &mut *task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
        self.feeder.take();
    }
}

impl Drop for TvTsHandle {
    fn drop(&mut self) {
        // Close the ring here as well as in the reader guard: a
        // drop before the reader task ever polls aborts it before
        // the guard exists, and subscribers must still end.
        self.fanout.close();
        self.session.signal_stop();
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        if let Some(feeder) = self.feeder.take() {
            feeder.abort();
        }
    }
}

/// One channel TS pipeline: fixed settings, the shared HLS origin,
/// and the current fan-out. The supervisor drives it through
/// [`Pipeline`]; viewers subscribe to [`TvTsPipeline::fanout`]
/// after a successful supervisor subscribe. Every start installs a
/// fresh fan-out, so readers of a failed or stopped session end
/// with that session instead of mixing into the next one.
pub struct TvTsPipeline {
    settings: TvTsSettings,
    channel_id: String,
    origin: Arc<HlsOrigin>,
    fanout: Mutex<RingFanout<Bytes>>,
    spawned_pids: SharedVec<u32>,
    failure_hook: Mutex<Option<FailureHook>>,
}

impl TvTsPipeline {
    pub fn new(settings: TvTsSettings, channel_id: impl Into<String>, origin: Arc<HlsOrigin>) -> Self {
        let fanout = RingFanout::new(settings.fanout_capacity_chunks.max(1));
        Self {
            settings,
            channel_id: channel_id.into(),
            origin,
            fanout: Mutex::new(fanout),
            spawned_pids: shared_vec(),
            failure_hook: Mutex::new(None),
        }
    }

    pub fn settings(&self) -> &TvTsSettings { &self.settings }

    pub fn channel_id(&self) -> &str { &self.channel_id }

    /// The fan-out current subscribers read from.
    pub fn fanout(&self) -> RingFanout<Bytes> {
        self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Every remuxer process id spawned by this pipeline, oldest
    /// first. Tests use it to prove that stop leaves no child.
    #[cfg(test)]
    pub fn spawned_pids(&self) -> Vec<u32> {
        self.spawned_pids.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Registers the failure hook the reader calls when the
    /// remuxer ends on its own. Set it before the first start; the
    /// host wires it to the supervisor failure report.
    pub fn set_failure_hook(&self, hook: FailureHook) {
        let mut slot = self.failure_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(hook);
    }

    /// Waits until the origin holds a first segment. The encoder
    /// registers it during the first chunk; starting the feeder
    /// earlier would idle on an empty origin until the timeout.
    async fn wait_first_segment(&self) -> Result<(), PipelineError> {
        let deadline = tokio::time::Instant::now() + self.settings.startup_timeout;
        if self.origin.wait_records(1, deadline).await {
            Ok(())
        } else {
            Err(PipelineError::new("tv ts origin has no segments"))
        }
    }
}

impl Pipeline for TvTsPipeline {
    type Handle = TvTsHandle;

    async fn start(
        &self,
        _candidate_id: &str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, PipelineError> {
        self.wait_first_segment().await?;
        let args = build_remux_args();
        let session = Arc::new(Session::new());
        let mut spawned = spawn_remuxer(&self.settings, &args, &self.spawned_pids)?;
        let Some(stdin) = spawned.stdin.take() else {
            reap(spawned).await;
            return Err(PipelineError::new("ffmpeg stdin unavailable"));
        };
        // Publish the fresh fan-out only once the remuxer runs: a
        // failed spawn must not strand subscribers on an open,
        // writer-less ring.
        let fanout = {
            let fresh = RingFanout::new(self.settings.fanout_capacity_chunks.max(1));
            *self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = fresh.clone();
            fresh
        };
        let failure_hook = self.failure_hook.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::SeqCst);
        let reader = tokio::spawn(run_reader(
            spawned,
            fanout.clone(),
            Arc::clone(&session),
            self.settings.clone(),
            session_id,
            failure_hook,
        ));
        let feeder = tokio::spawn(run_feeder(
            stdin,
            Arc::clone(&self.origin),
            Arc::clone(&session),
            self.settings.poll_interval,
        ));
        Ok(TvTsHandle {
            session,
            session_id,
            fanout,
            reader: Some(reader),
            feeder: Some(feeder),
            stop_timeout: self.settings.stop_timeout,
        })
    }

    async fn stop(&self, handle: Self::Handle) { handle.shutdown().await }

    fn session_id(&self, handle: &Self::Handle) -> u64 { handle.session_id() }

    fn is_dead(&self, handle: &Self::Handle) -> bool { handle.is_dead() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::{ChannelSupervisor, IdlePolicy, SupervisorConfig};
    use tuliprox_mpegts::packet::mpeg2_crc32;

    const PMT_PID: u16 = 0x1000;
    const VIDEO_PID: u16 = 0x100;
    const AUDIO_PID: u16 = 0x101;

    /// One TS packet; adaptation stuffing fills the room a payload
    /// with flags leaves, otherwise 0xFF padding fills the packet.
    #[allow(clippy::cast_possible_truncation)]
    fn ts_packet(pid: u16, pusi: bool, af_flags: Option<u8>, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x47, (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F), pid as u8];
        if let Some(flags) = af_flags {
            let af_len = 184 - 1 - payload.len();
            packet.push(0x30);
            packet.push(af_len as u8);
            packet.push(flags);
            packet.extend(std::iter::repeat_n(0xFF, af_len - 1));
            packet.extend_from_slice(payload);
        } else {
            packet.push(0x10);
            packet.extend_from_slice(payload);
            packet.resize(TS_PACKET_SIZE, 0xFF);
        }
        assert_eq!(packet.len(), TS_PACKET_SIZE);
        packet
    }

    #[allow(clippy::cast_possible_truncation)]
    fn finish_section(mut section: Vec<u8>) -> Vec<u8> {
        let length = section.len() - 3 + 4;
        section[1] = 0xB0 | ((length >> 8) as u8 & 0x0F);
        section[2] = length as u8;
        section.extend_from_slice(&mpeg2_crc32(&section).to_be_bytes());
        section
    }

    #[allow(clippy::cast_possible_truncation)]
    fn pat() -> Vec<u8> {
        let section = finish_section(vec![
            0x00,
            0,
            0,
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0x00,
            0x01,
            0xE0 | (PMT_PID >> 8) as u8,
            PMT_PID as u8,
        ]);
        let mut payload = vec![0x00];
        payload.extend_from_slice(&section);
        ts_packet(0, true, None, &payload)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn video_pmt() -> Vec<u8> {
        let streams: [(u8, u16); 2] = [(0x1B, VIDEO_PID), (0x0F, AUDIO_PID)];
        let mut section =
            vec![0x02, 0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0x00];
        for (stream_type, pid) in streams {
            section.extend([stream_type, 0xE0 | (pid >> 8) as u8, pid as u8, 0xF0, 0x00]);
        }
        let section = finish_section(section);
        let mut payload = vec![0x00];
        payload.extend_from_slice(&section);
        ts_packet(PMT_PID, true, None, &payload)
    }

    /// Video PES start. With `rai` the packet carries the random
    /// access indicator; the payload holds one IDR or non-IDR NAL.
    fn pes(rai: bool) -> Vec<u8> {
        let mut payload = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05, 0x21, 0x00, 0x01, 0x00, 0x01];
        payload.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, if rai { 0x65 } else { 0x41 }, 0x88, 0x84]);
        ts_packet(VIDEO_PID, true, Some(if rai { 0x40 } else { 0x00 }), &payload)
    }

    fn audio_packet() -> Vec<u8> { ts_packet(AUDIO_PID, false, None, &[0x11; 100]) }

    /// PAT + PMT + keyframe PES: one random access group (3 packets).
    fn rap_group() -> Vec<u8> { [pat(), video_pmt(), pes(true)].concat() }

    fn pid_of(packet: &[u8]) -> u16 { (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]) }

    fn feed_cutter(cutter: &mut TsChunkCutter, stream: &[u8], slice: usize) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        for piece in stream.chunks(slice) {
            chunks.extend(cutter.feed(piece));
        }
        if let Some(last) = cutter.finish() {
            chunks.push(last);
        }
        chunks
    }

    #[test]
    fn remux_args_are_exact() {
        assert_eq!(
            build_remux_args(),
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-fflags",
                "+discardcorrupt",
                "-re",
                "-f",
                "mpegts",
                "-i",
                "pipe:0",
                "-map",
                "0:v",
                "-map",
                "0:a",
                "-c",
                "copy",
                "-copyts",
                "-muxdelay",
                "0",
                "-f",
                "mpegts",
                "-flush_packets",
                "1",
                "pipe:1",
            ]
        );
        assert_eq!(TvTsSettings::default().fanout_capacity_chunks, 12);
        assert_eq!(TvTsSettings::default().poll_interval, Duration::from_millis(200));
        assert_eq!(TS_LEAD_CHUNKS, 2);
    }

    #[test]
    fn cutter_drops_the_head_and_flushes_at_each_random_access_point() {
        let mut stream = Vec::new();
        stream.extend(audio_packet());
        stream.extend(audio_packet());
        stream.extend(rap_group());
        stream.extend(audio_packet());
        stream.extend(audio_packet());
        stream.extend(rap_group());
        stream.extend(audio_packet());
        stream.extend(audio_packet());
        stream.extend(rap_group());
        stream.extend(audio_packet());
        let mut cutter = TsChunkCutter::new(8 * 1024 * 1024);
        let chunks = feed_cutter(&mut cutter, &stream, 100);
        // Head garbage drops to the first boundary; each later
        // boundary flushes one group plus its filler (5 packets).
        assert_eq!(chunks.len(), 3, "chunk lens: {:?}", chunks.iter().map(Vec::len).collect::<Vec<_>>());
        for chunk in &chunks {
            assert_eq!(chunk.len() % TS_PACKET_SIZE, 0, "whole packets only");
            assert_eq!(chunk.first(), Some(&0x47), "sync byte first");
            assert_eq!(pid_of(&chunk[..TS_PACKET_SIZE]), 0, "every chunk opens with PAT");
        }
        assert_eq!(chunks[0].len(), 5 * TS_PACKET_SIZE);
        assert_eq!(chunks[1].len(), 5 * TS_PACKET_SIZE);
        assert_eq!(chunks[2].len(), 4 * TS_PACKET_SIZE);
        assert_eq!(&chunks[0][..TS_PACKET_SIZE], pat().as_slice());
    }

    #[test]
    fn aligner_then_cutter_starts_the_first_chunk_at_pat() {
        let mut stream = Vec::new();
        // Mid-GOP head: a non-keyframe PES and filler, no PAT yet.
        stream.extend(pes(false));
        stream.extend(audio_packet());
        stream.extend(rap_group());
        stream.extend(audio_packet());
        stream.extend(rap_group());
        stream.extend(audio_packet());
        let mut aligner =
            TsSpliceAligner::new(1024 * 1024, Duration::from_secs(5), Duration::from_secs(5), Duration::ZERO);
        aligner.begin_member(std::time::Instant::now());
        let mut cutter = TsChunkCutter::new(8 * 1024 * 1024);
        let mut chunks = Vec::new();
        for piece in stream.chunks(500) {
            for emitted in emitted_pieces(aligner.push(Bytes::copy_from_slice(piece), std::time::Instant::now())) {
                chunks.extend(cutter.feed(&emitted));
            }
        }
        if let Some(last) = cutter.finish() {
            chunks.push(last);
        }
        assert_eq!(chunks.len(), 2, "chunk lens: {:?}", chunks.iter().map(Vec::len).collect::<Vec<_>>());
        for chunk in &chunks {
            assert_eq!(chunk.len() % TS_PACKET_SIZE, 0);
            assert_eq!(pid_of(&chunk[..TS_PACKET_SIZE]), 0, "chunk opens with PAT");
        }
        assert_eq!(&chunks[0][..TS_PACKET_SIZE], pat().as_slice());
        assert_eq!(chunks[0].len(), 4 * TS_PACKET_SIZE);
        assert_eq!(chunks[1].len(), 4 * TS_PACKET_SIZE);
    }

    #[test]
    fn cutter_keeps_first_gop_when_two_raps_arrive_in_one_feed() {
        let mut stream = Vec::new();
        stream.extend(rap_group());
        stream.extend(audio_packet());
        stream.extend(rap_group());
        stream.extend(audio_packet());
        let mut cutter = TsChunkCutter::new(8 * 1024 * 1024);
        let chunks = feed_cutter(&mut cutter, &stream, usize::MAX);
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), vec![4 * TS_PACKET_SIZE, 4 * TS_PACKET_SIZE]);
    }

    #[test]
    fn cutter_caps_chunks_at_max_chunk_bytes_in_one_big_feed() {
        let mut stream = Vec::new();
        for _ in 0..10 {
            stream.extend(audio_packet());
        }
        let mut cutter = TsChunkCutter::new(2 * TS_PACKET_SIZE);
        let chunks = feed_cutter(&mut cutter, &stream, usize::MAX);
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), vec![2 * TS_PACKET_SIZE; 5]);
    }

    #[cfg(unix)]
    async fn write_segment_files(dir: &std::path::Path, indexes: std::ops::Range<u64>, marker: impl Fn(u64) -> u8) {
        for index in indexes {
            tokio::fs::write(dir.join(crate::tv::hls::segment_file_name(index)), vec![marker(index); 376])
                .await
                .unwrap();
        }
    }

    /// In-memory feeder sink. Accepts bytes up to `limit`, then
    /// parks writes until `release` opens the gate. Tests sync on
    /// the recorded bytes and the blocked flag, never on timing
    /// or pipe capacity.
    #[cfg(unix)]
    #[derive(Clone)]
    struct GatedWriter {
        state: Arc<Mutex<GatedState>>,
    }

    #[cfg(unix)]
    struct GatedState {
        buf: Vec<u8>,
        limit: usize,
        released: bool,
        blocked: bool,
        waker: Option<std::task::Waker>,
    }

    #[cfg(unix)]
    impl GatedWriter {
        fn new(limit: usize) -> Self {
            Self {
                state: Arc::new(Mutex::new(GatedState {
                    buf: Vec::new(),
                    limit,
                    released: false,
                    blocked: false,
                    waker: None,
                })),
            }
        }

        fn unbounded() -> Self { Self::new(usize::MAX) }

        fn release(&self) {
            let waker = {
                let mut state = self.state.lock().unwrap();
                state.released = true;
                state.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }

        fn snapshot(&self) -> (Vec<u8>, bool) {
            let state = self.state.lock().unwrap();
            (state.buf.clone(), state.blocked)
        }

        async fn wait_for(&self, want_len: usize, want_blocked: bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let (buf, blocked) = self.snapshot();
                if buf.len() >= want_len && (!want_blocked || blocked) {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "writer never reached {want_len} bytes (blocked={blocked})"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    #[cfg(unix)]
    impl tokio::io::AsyncWrite for GatedWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut state = self.state.lock().unwrap();
            if state.released || state.buf.len() < state.limit {
                let n =
                    if state.released { buf.len() } else { state.limit.saturating_sub(state.buf.len()).min(buf.len()) };
                state.buf.extend_from_slice(&buf[..n]);
                std::task::Poll::Ready(Ok(n))
            } else {
                state.blocked = true;
                state.waker = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feeder_returns_after_an_origin_reset() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 6, 3, 6));
        write_segment_files(&dir, 0..3, |_| b'x').await;
        for index in 0..3u64 {
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        let writer = GatedWriter::unbounded();
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            writer.clone(),
            Arc::clone(&origin),
            Arc::clone(&session),
            Duration::from_millis(10),
        ));
        // All three segments fed proves the feeder adopted the
        // pre-reset generation before the reset lands.
        writer.wait_for(3 * 376, false).await;
        origin.reset().await;
        write_segment_files(&dir, 0..1, |_| b'y').await;
        assert!(origin.register(SegmentRecord::new(0, 4000, false)).await);
        let done = tokio::time::timeout(Duration::from_secs(10), feeder).await;
        session.signal_stop();
        assert!(done.is_ok(), "feeder must end after the origin timeline resets");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feeder_starts_a_media_budget_behind_the_live_edge_on_a_warm_origin() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 6, 23, 6));
        write_segment_files(&dir, 0..29, |index| u8::try_from(index).unwrap_or(u8::MAX)).await;
        for index in 0..29u64 {
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        let writer = GatedWriter::unbounded();
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            writer.clone(),
            Arc::clone(&origin),
            Arc::clone(&session),
            Duration::from_millis(10),
        ));
        writer.wait_for(376, false).await;
        let (fed, _) = writer.snapshot();
        session.signal_stop();
        feeder.abort();
        assert_eq!(fed[0], 2, "feeder starts one media-time budget behind the live edge");
    }

    #[test]
    fn feeder_start_position_covers_the_media_budget_from_the_live_edge() {
        assert_eq!(feeder_start_budget_ms(), TvHlsSettings::default().remuxer_lag_ms());
        assert_eq!(feeder_start_budget_ms(), 105_000);
        let records: Vec<SegmentRecord> = (0..29u64).map(|index| SegmentRecord::new(index, 4000, false)).collect();
        assert_eq!(feeder_start_position(&records, 105_000), 2);
        assert_eq!(feeder_start_position(&records, 108_000), 2);
        assert_eq!(feeder_start_position(&records, 108_001), 1);
        assert_eq!(feeder_start_position(&records, 0), 28);
        assert_eq!(feeder_start_position(&records, 1_000_000), 0);
        assert_eq!(feeder_start_position(&[], 105_000), 0);
        // Short segments: the budget counts media time, not records.
        let shorts: Vec<SegmentRecord> = (0..100u64).map(|index| SegmentRecord::new(index, 2000, false)).collect();
        assert_eq!(feeder_start_position(&shorts, 105_000), 47);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feeder_cursor_survives_the_next_chunk_burst_at_shortest_segments() {
        // One chunk span registers in a burst right after a feeder
        // joins a warm origin. Retention must still hold the join
        // cursor after that burst evicts the oldest records.
        let settings = TvHlsSettings::default();
        let retained = settings.retained_segments();
        let grace = retained.saturating_sub(settings.window_segments.max(1));
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), settings.window_segments, grace, 6);
        write_segment_files(&dir, 0..retained as u64, |_| b'x').await;
        for index in 0..retained as u64 {
            assert!(origin.register(SegmentRecord::new(index, 1000, false)).await);
        }
        let records = origin.records().await;
        assert_eq!(records.len(), retained);
        let budget_records = feeder_start_budget_ms().div_ceil(1000);
        let cursor = records[feeder_start_position(&records, feeder_start_budget_ms())].index;
        assert_eq!(cursor, retained as u64 - budget_records);

        let burst = settings.chunk_ms / 1000;
        write_segment_files(&dir, retained as u64..retained as u64 + burst, |_| b'y').await;
        for index in retained as u64..retained as u64 + burst {
            assert!(origin.register(SegmentRecord::new(index, 1000, false)).await);
        }
        let records = origin.records().await;
        assert_eq!(records.len(), retained);
        assert_eq!(records.first().map(|record| record.index), Some(burst));
        assert!(cursor >= burst, "feeder cursor {cursor} is evicted by the burst, oldest retained is {burst}");
    }

    #[test]
    fn cutter_flushes_whole_packets_at_max_chunk_bytes_without_rap() {
        let mut stream = Vec::new();
        for _ in 0..5 {
            stream.extend(audio_packet());
        }
        let mut cutter = TsChunkCutter::new(2 * TS_PACKET_SIZE);
        let chunks = feed_cutter(&mut cutter, &stream, 100);
        assert_eq!(chunks.len(), 3);
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, 5 * TS_PACKET_SIZE);
        for chunk in &chunks {
            assert_eq!(chunk.len() % TS_PACKET_SIZE, 0, "whole packets only");
            assert_eq!(chunk.first(), Some(&0x47), "sync byte first");
        }
    }

    #[tokio::test]
    async fn subscriber_joins_at_clean_boundary_with_ts_ring_lead() {
        let mut stream = Vec::new();
        stream.extend(pes(false));
        for _ in 0..5 {
            stream.extend(rap_group());
            stream.extend(audio_packet());
        }
        let mut aligner =
            TsSpliceAligner::new(1024 * 1024, Duration::from_secs(5), Duration::from_secs(5), Duration::ZERO);
        aligner.begin_member(std::time::Instant::now());
        let mut cutter = TsChunkCutter::new(8 * 1024 * 1024);
        let fanout: RingFanout<Bytes> = RingFanout::new(12);
        for piece in stream.chunks(250) {
            for emitted in emitted_pieces(aligner.push(Bytes::copy_from_slice(piece), std::time::Instant::now())) {
                for chunk in cutter.feed(&emitted) {
                    fanout.write(Bytes::from(chunk), None);
                }
            }
        }
        if let Some(last) = cutter.finish() {
            fanout.write(Bytes::from(last), None);
        }
        assert_eq!(fanout.next_seq(), 5);

        let mut reader = fanout.subscribe(TS_LEAD_CHUNKS);
        let mut second_reader = fanout.subscribe(TS_LEAD_CHUNKS);
        assert_eq!(reader.cursor(), 5 - TS_LEAD_CHUNKS as u64);
        let first = reader.recv().await.unwrap().unwrap();
        let second_first = second_reader.recv().await.unwrap().unwrap();
        assert_eq!(first.seq, 3);
        assert_eq!(second_first.seq, 3);
        assert!(std::ptr::eq(first.data.as_ptr(), second_first.data.as_ptr()), "readers share one chunk allocation");
        assert_eq!(first.data.len() % TS_PACKET_SIZE, 0);
        assert_eq!(first.data.first(), Some(&0x47));
        assert_eq!(pid_of(&first.data[..TS_PACKET_SIZE]), 0, "joining subscriber opens at PAT");
        assert_eq!(pid_of(&first.data[TS_PACKET_SIZE..2 * TS_PACKET_SIZE]), PMT_PID, "followed by PMT");
    }

    #[tokio::test(start_paused = true)]
    async fn session_wait_stop_and_wait_done_resolve_after_the_signal() {
        let session = Session::new();
        assert!(!session.stop_requested());
        assert!(!session.reader_done());
        session.signal_stop();
        tokio::time::timeout(Duration::from_secs(1), session.wait_stop()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), session.wait_done()).await.unwrap();
        assert!(session.stop_requested());
        assert!(session.reader_done());

        let session = Session::new();
        session.mark_reader_done();
        tokio::time::timeout(Duration::from_secs(1), session.wait_done()).await.unwrap();
        assert!(!session.stop_requested(), "reader end alone is not a stop request");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reader_abort_closes_the_fanout() {
        let settings = TvTsSettings { ffmpeg_path: PathBuf::from("cat"), ..TvTsSettings::default() };
        let spawned = spawn_remuxer(&settings, &[], &shared_vec()).unwrap();
        let fanout: RingFanout<Bytes> = RingFanout::new(4);
        let mut reader = fanout.subscribe_live();
        let task = tokio::spawn(run_reader(spawned, fanout, Arc::new(Session::new()), settings, 7, None));
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        let _ = task.await;
        let ended = tokio::time::timeout(Duration::from_secs(2), reader.recv()).await;
        assert_eq!(ended.unwrap().unwrap(), None, "aborted reader closes the fan-out");
    }

    #[tokio::test(start_paused = true)]
    async fn ts_supervisor_lifecycle_singleflight_grace_and_backoff() {
        use crate::supervisor::SupervisorError;
        use std::sync::atomic::AtomicUsize;

        struct FakeRemux {
            starts: AtomicUsize,
            stops: AtomicUsize,
            start_delay: Duration,
            fail_next: AtomicUsize,
        }

        impl Pipeline for FakeRemux {
            type Handle = u64;

            async fn start(
                &self,
                _candidate_id: &str,
                _offset_ms: u64,
                _start_utc_ms: Option<u64>,
            ) -> Result<Self::Handle, PipelineError> {
                if !self.start_delay.is_zero() {
                    tokio::time::sleep(self.start_delay).await;
                }
                let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_next.load(Ordering::SeqCst) > 0 {
                    self.fail_next.fetch_sub(1, Ordering::SeqCst);
                    return Err(PipelineError::new("remux failed"));
                }
                Ok(n as u64)
            }

            async fn stop(&self, _handle: Self::Handle) { self.stops.fetch_add(1, Ordering::SeqCst); }
        }

        let pipeline = Arc::new(FakeRemux {
            starts: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            start_delay: Duration::from_millis(200),
            fail_next: AtomicUsize::new(0),
        });
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig {
                idle_policy: IdlePolicy::OnDemand,
                idle_grace: Duration::from_secs(5),
                backoff_base: Duration::from_secs(1),
                backoff_cap: Duration::from_secs(10),
            },
        );

        // Concurrent first subscribers share one remuxer start.
        let mut joins = Vec::new();
        for _ in 0..4 {
            let sup = Arc::clone(&supervisor);
            joins.push(tokio::spawn(async move { sup.subscribe("ch", 0).await }));
        }
        tokio::time::advance(Duration::from_millis(200)).await;
        for join in joins {
            join.await.unwrap().unwrap();
        }
        assert_eq!(pipeline.starts.load(Ordering::SeqCst), 1);
        assert_eq!(supervisor.subscriber_count().await, 4);

        // Last leave stops after exact idle grace.
        for _ in 0..4 {
            supervisor.unsubscribe().await;
        }
        assert_eq!(supervisor.subscriber_count().await, 0);
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(4_999)).await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert!(supervisor.is_running().await);
        assert_eq!(pipeline.stops.load(Ordering::SeqCst), 0);
        tokio::time::advance(Duration::from_millis(1)).await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops.load(Ordering::SeqCst), 1);

        // Failure triggers backoff and recovers on the next attempt after the delay.
        supervisor.subscribe("ch", 0).await.unwrap();
        assert_eq!(pipeline.starts.load(Ordering::SeqCst), 2);
        supervisor.report_failure().await;
        assert!(!supervisor.is_running().await);
        assert_eq!(pipeline.stops.load(Ordering::SeqCst), 2);
        assert_eq!(
            supervisor.subscribe("ch", 0).await,
            Err(SupervisorError::Backoff { retry_after: Duration::from_secs(1) })
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        supervisor.subscribe("ch", 0).await.unwrap();
        assert_eq!(pipeline.starts.load(Ordering::SeqCst), 3);
        assert!(supervisor.is_running().await);
    }

    #[tokio::test]
    async fn start_without_segments_fails_with_the_no_segments_message() {
        let temp = tempfile::tempdir().unwrap();
        let origin = Arc::new(HlsOrigin::new(temp.path().join("chan"), 6, 3, 6));
        let pipeline = Arc::new(TvTsPipeline::new(
            TvTsSettings { startup_timeout: Duration::from_millis(300), ..TvTsSettings::default() },
            "test::Prime",
            origin,
        ));
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig {
                idle_policy: IdlePolicy::OnDemand,
                idle_grace: Duration::from_secs(1),
                ..SupervisorConfig::default()
            },
        );
        let error = supervisor.subscribe("movie", 0).await.unwrap_err();
        assert_eq!(
            error,
            crate::supervisor::SupervisorError::Pipeline(PipelineError::new("tv ts origin has no segments"))
        );
        assert_eq!(pipeline.spawned_pids(), Vec::<u32>::new(), "no remuxer spawned");
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    fn pid_alive(pid: u32) -> bool { std::path::Path::new(&format!("/proc/{pid}")).exists() }

    #[cfg(not(unix))]
    fn pid_alive(_pid: u32) -> bool { false }

    async fn wait_all_dead(pids: &[u32]) {
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if pids.iter().all(|pid| !pid_alive(*pid)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn remuxer_streams_aligned_chunks_and_reaps_on_stop() {
        if !ffmpeg_available() {
            eprintln!("ffmpeg unavailable; pipeline integration test skipped");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        std::fs::create_dir_all(&dir).unwrap();
        let segment_pattern = dir.join("seg-%06d.ts");
        let segmenter_playlist = dir.join("ff.m3u8");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                "800k",
                "-g",
                "50",
                "-keyint_min",
                "50",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-t",
                "16",
                "-f",
                "hls",
                "-hls_time",
                "4",
                "-hls_list_size",
                "0",
                "-start_number",
                "0",
                "-hls_segment_filename",
            ])
            .arg(&segment_pattern)
            .arg(&segmenter_playlist)
            .status()
            .unwrap();
        assert!(status.success(), "segment generation succeeded");

        let origin = Arc::new(HlsOrigin::new(dir.clone(), 6, 3, 6));
        for index in 0..4u64 {
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        let pipeline = Arc::new(TvTsPipeline::new(TvTsSettings::default(), "test::Prime", Arc::clone(&origin)));
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig {
                idle_policy: IdlePolicy::OnDemand,
                idle_grace: Duration::from_millis(200),
                ..SupervisorConfig::default()
            },
        );
        supervisor.subscribe("movie", 0).await.unwrap();
        assert_eq!(pipeline.spawned_pids().len(), 1, "one remuxer process");
        assert_eq!(supervisor.subscriber_count().await, 1);

        let mut reader = pipeline.fanout().subscribe(0);
        for _ in 0..2 {
            let chunk = tokio::time::timeout(Duration::from_secs(25), reader.recv()).await.unwrap().unwrap().unwrap();
            assert_eq!(chunk.data.len() % TS_PACKET_SIZE, 0, "whole packets only");
            assert!(!chunk.data.is_empty(), "chunk carries media");
            for packet in chunk.data.chunks(TS_PACKET_SIZE) {
                assert_eq!(packet.first(), Some(&0x47), "sync byte at packet start");
            }
            assert_eq!(pid_of(&chunk.data[..TS_PACKET_SIZE]), 0, "chunk opens with PAT");
        }

        let pids = pipeline.spawned_pids();
        supervisor.unsubscribe().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while supervisor.is_running().await {
            assert!(tokio::time::Instant::now() < deadline, "remuxer stops after the idle grace");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(supervisor.subscriber_count().await, 0);
        wait_all_dead(&pids).await;
        assert!(pids.iter().all(|pid| !pid_alive(*pid)), "no remuxer child survives stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_failure_report_from_an_old_remuxer_does_not_stop_the_new_run() {
        use std::sync::Mutex as StdMutex;
        if !ffmpeg_available() {
            eprintln!("ffmpeg unavailable; fence test skipped");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seg-000000.ts"), vec![0x47u8; 376]).unwrap();
        let origin = Arc::new(HlsOrigin::new(dir, 6, 3, 6));
        assert!(origin.register(SegmentRecord::new(0, 4000, false)).await);
        let pipeline = Arc::new(TvTsPipeline::new(
            TvTsSettings { startup_timeout: Duration::from_secs(5), ..TvTsSettings::default() },
            "test::Prime",
            origin,
        ));
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig {
                idle_policy: IdlePolicy::OnDemand,
                idle_grace: Duration::from_secs(1),
                backoff_base: Duration::from_millis(200),
                backoff_cap: Duration::from_secs(1),
            },
        );
        let reported: Arc<StdMutex<Vec<u64>>> = Arc::new(StdMutex::new(Vec::new()));
        let reported_hook = Arc::clone(&reported);
        let weak = Arc::downgrade(&supervisor);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            reported_hook.lock().unwrap().push(session_id);
            if let Some(supervisor) = weak.upgrade() {
                tokio::spawn(async move { supervisor.report_failure_for(session_id).await });
            }
        }));
        supervisor.subscribe("movie", 0).await.unwrap();
        assert_eq!(supervisor.run_generation().await, 1);
        let pid = pipeline.spawned_pids()[0];
        let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while supervisor.is_running().await {
            assert!(std::time::Instant::now() < deadline, "failed run is cleared");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let old_session_id = reported.lock().unwrap().clone();
        assert_eq!(old_session_id.len(), 1, "one failure report from run 1: {old_session_id:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        supervisor.subscribe("movie", 0).await.unwrap();
        assert_eq!(supervisor.run_generation().await, 2);
        supervisor.report_failure_for(old_session_id[0]).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(supervisor.is_running().await, "late report must not stop run 2");
        assert_eq!(supervisor.run_generation().await, 2);
        supervisor.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn feeder_returns_after_an_origin_reset_burst() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 32, 3, 6));
        // The gated writer blocks the feeder mid-write inside
        // segment 17, so the reset and the new-timeline burst land
        // while it is mid-write, with no poll in between that
        // could observe the empty registry.
        for index in 0..20u64 {
            let size = if index >= 17 { 1024 * 1024 } else { 376 };
            tokio::fs::write(dir.join(crate::tv::hls::segment_file_name(index)), vec![b'x'; size]).await.unwrap();
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        let writer = GatedWriter::new(17 * 376 + 1);
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            writer.clone(),
            Arc::clone(&origin),
            Arc::clone(&session),
            Duration::from_millis(10),
        ));
        writer.wait_for(17 * 376 + 1, true).await;
        origin.reset().await;
        write_segment_files(&dir, 0..32, |_| b'y').await;
        for index in 0..32u64 {
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        // The reset must interrupt the blocked write itself: the
        // gate stays closed, so only the generation check inside
        // the write loop can end the feeder here.
        let done = tokio::time::timeout(Duration::from_secs(10), feeder).await;
        session.signal_stop();
        writer.release();
        assert!(done.is_ok(), "feeder must end after the origin timeline resets, burst or not");
        let (fed, _) = writer.snapshot();
        assert_eq!(fed, vec![b'x'; 17 * 376 + 1], "only pre-reset bytes may be fed");
    }

    /// A segment whose read fails mid-feed ends the feeder so
    /// the remuxer sees EOF after the truncated segment instead
    /// of the next segment spliced onto it. A symlink to
    /// /proc/self/mem opens like a file but fails every read.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn feeder_ends_on_a_segment_read_error() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 6, 3, 6));
        std::os::unix::fs::symlink("/proc/self/mem", dir.join(crate::tv::hls::segment_file_name(0))).unwrap();
        assert!(origin.register(SegmentRecord::new(0, 4000, false)).await);
        let writer = GatedWriter::unbounded();
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            writer.clone(),
            Arc::clone(&origin),
            Arc::clone(&session),
            Duration::from_millis(10),
        ));
        let done = tokio::time::timeout(Duration::from_secs(10), feeder).await;
        session.signal_stop();
        assert!(done.is_ok(), "feeder must end on a segment read error, not continue to the next segment");
        let (fed, _) = writer.snapshot();
        assert!(fed.is_empty(), "a segment that fails its first read feeds nothing");
    }

    #[tokio::test]
    async fn reap_confirms_only_a_successful_wait() {
        let mut drain_child = tokio::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("true spawns");
        let (tail, task) = spawn_stderr_drain(drain_child.stderr.take().expect("piped stderr"));
        drop(drain_child);
        let spawned = Spawned {
            child: None,
            exit_confirmed: false,
            stdin: None,
            stdout: None,
            stderr_tail: tail,
            stderr_task: task,
        };
        assert!(!reap(spawned).await, "a missing child cannot confirm exit");

        let mut child = tokio::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("true spawns");
        let stderr = child.stderr.take().expect("piped stderr");
        let (tail, task) = spawn_stderr_drain(stderr);
        let spawned = Spawned {
            child: Some(child),
            exit_confirmed: false,
            stdin: None,
            stdout: None,
            stderr_tail: tail,
            stderr_task: task,
        };
        assert!(reap(spawned).await, "a successful wait confirms the exit");
    }

    /// Dropping an unconfirmed remuxer child (the shutdown
    /// abort path) hands it to the retention task, which kills
    /// and waits it: the pid leaves /proc instead of lingering
    /// as a zombie replacement never confirmed.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_unconfirmed_remuxer_child_is_reaped_by_retention() {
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
        drop(Spawned {
            child: Some(child),
            exit_confirmed: false,
            stdin: None,
            stdout: None,
            stderr_tail,
            stderr_task,
        });
        let proc_dir = format!("/proc/{pid}");
        let proc_entry = std::path::Path::new(&proc_dir);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while proc_entry.exists() {
            assert!(std::time::Instant::now() < deadline, "retention must reap the dropped remuxer child");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The feeder must end (and log) when retention evicted the
    /// segment it was about to read, instead of silently jumping
    /// to the oldest retained record and feeding a timestamp gap
    /// into the remuxer. The gated writer accepts the segments
    /// before the megabyte segment plus one byte of it, which
    /// proves the feeder opened it and set its cursor past it,
    /// then parks the feeder mid-write while retention bursts
    /// ahead.
    #[cfg(unix)]
    #[tokio::test]
    async fn feeder_ends_when_its_next_segment_was_evicted() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 6, 23, 6));
        for index in 0..29u64 {
            let size = if index == 26 { 1024 * 1024 } else { 376 };
            let marker = u8::try_from(index).unwrap_or(u8::MAX);
            tokio::fs::write(dir.join(crate::tv::hls::segment_file_name(index)), vec![marker; size]).await.unwrap();
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        let writer = GatedWriter::new(24 * 376 + 1);
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            writer.clone(),
            Arc::clone(&origin),
            Arc::clone(&session),
            Duration::from_millis(10),
        ));
        // The feeder starts at segment 2 (one media-time budget
        // behind the live edge). Segments 2..26 are 376 bytes
        // each; the byte after them is the first byte of segment
        // 26, and the parked write proves the feeder opened 26
        // and holds cursor 27.
        writer.wait_for(24 * 376 + 1, true).await;
        let (head, _) = writer.snapshot();
        assert_eq!(head[0], 2);
        assert_eq!(head[24 * 376], 26);
        // The encoder bursts ahead on the same timeline: retention
        // (29 records) now starts at 41, past the feeder cursor.
        write_segment_files(&dir, 29..70, |_| b'z').await;
        for index in 29..70u64 {
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        writer.release();
        let done = tokio::time::timeout(Duration::from_secs(10), feeder).await;
        session.signal_stop();
        assert!(done.is_ok(), "feeder must end when its next segment was evicted, not skip silently");
        let (fed, _) = writer.snapshot();
        let mut expected: Vec<u8> =
            (2..26u64).flat_map(|index| vec![u8::try_from(index).unwrap_or(u8::MAX); 376]).collect();
        expected.extend(vec![26u8; 1024 * 1024]);
        assert_eq!(fed, expected, "only the opened segment may be fed");
    }

    /// Retention advances inside the feeder's pending batch while
    /// it blocks writing the batch head: the next record falls out
    /// of retention, so the feeder must end instead of skipping to
    /// the oldest retained record inside the same batch.
    #[cfg(unix)]
    #[tokio::test]
    async fn feeder_ends_when_retention_evicts_inside_its_pending_batch() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 3, 0, 6));
        for index in 26..29u64 {
            let size = if index == 26 { 1024 * 1024 } else { 376 };
            let marker = u8::try_from(index).unwrap_or(u8::MAX);
            tokio::fs::write(dir.join(crate::tv::hls::segment_file_name(index)), vec![marker; size]).await.unwrap();
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        let writer = GatedWriter::new(1);
        let session = Arc::new(Session::new());
        let feeder = tokio::spawn(run_feeder(
            writer.clone(),
            Arc::clone(&origin),
            Arc::clone(&session),
            Duration::from_millis(10),
        ));
        // The feeder starts at 26 and parks mid-write after its
        // first byte. The parked write proves it opened 26.
        writer.wait_for(1, true).await;
        // Retention advances to 28 inside the pending batch; the
        // publish deletes the files of 26 (already open) and 27.
        for index in 29..31u64 {
            tokio::fs::write(dir.join(crate::tv::hls::segment_file_name(index)), b"z").await.unwrap();
            assert!(origin.register(SegmentRecord::new(index, 4000, false)).await);
        }
        assert_eq!(origin.records().await.first().unwrap().index, 28);
        writer.release();
        let done = tokio::time::timeout(Duration::from_secs(10), feeder).await;
        session.signal_stop();
        assert!(done.is_ok(), "feeder must end when retention evicts inside its pending batch");
        let (fed, _) = writer.snapshot();
        assert_eq!(fed, vec![26u8; 1024 * 1024], "only the opened segment may be fed");
    }

    /// Dropping the handle before the reader task ever polls must
    /// still close the fresh fan-out: subscribers end instead of
    /// waiting on a writer-less ring.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_ts_handle_before_the_reader_polls_closes_the_fanout() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir.clone(), 6, 3, 6));
        assert!(origin.register(SegmentRecord::new(0, 4000, false)).await);
        let settings = TvTsSettings { ffmpeg_path: PathBuf::from("cat"), ..TvTsSettings::default() };
        let pipeline = TvTsPipeline::new(settings, "input::Prime", origin);
        let handle = pipeline.start("a", 0, None).await.unwrap();
        let mut reader = pipeline.fanout().subscribe_live();
        drop(handle);
        let ended = tokio::time::timeout(Duration::from_secs(2), reader.recv()).await;
        assert_eq!(ended.unwrap().unwrap(), None, "drop before the reader polls must close the fan-out");
    }

    #[tokio::test]
    async fn cancelling_ts_shutdown_keeps_task_handles_for_the_drop_abort() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct SignalOnDrop(Arc<AtomicBool>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
        }
        let reader_ended = Arc::new(AtomicBool::new(false));
        let feeder_ended = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn({
            let ended = Arc::clone(&reader_ended);
            async move {
                let _guard = SignalOnDrop(ended);
                tokio::time::sleep(Duration::from_secs(3_600)).await;
            }
        });
        let feeder = tokio::spawn({
            let ended = Arc::clone(&feeder_ended);
            async move {
                let _guard = SignalOnDrop(ended);
                tokio::time::sleep(Duration::from_secs(3_600)).await;
            }
        });
        let handle = TvTsHandle {
            session: Arc::new(Session::new()),
            session_id: 7,
            fanout: RingFanout::new(4),
            reader: Some(reader),
            feeder: Some(feeder),
            stop_timeout: Duration::from_secs(3_600),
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
        assert!(reader_ended.load(Ordering::SeqCst), "dropping the handle must abort the still-running reader");
        assert!(feeder_ended.load(Ordering::SeqCst), "dropping the handle must abort the still-running feeder");
    }

    #[tokio::test]
    async fn open_current_segment_rejects_a_stale_generation() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 3, 6);
        let stale_generation = origin.generation().await;
        origin.reset().await;
        let current_generation = origin.generation().await;
        assert_eq!(current_generation, stale_generation + 1);
        tokio::fs::write(dir.join("seg-000000.ts"), b"NEW").await.unwrap();
        assert!(
            open_current_segment(&origin, "seg-000000.ts", stale_generation).await.is_none(),
            "a segment opened across a reset must not feed the old remuxer"
        );
        let mut file = open_current_segment(&origin, "seg-000000.ts", current_generation).await.unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"NEW");
    }

    #[tokio::test]
    async fn failed_start_keeps_the_published_fanout() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("seg-000000.ts"), b"x").await.unwrap();
        let origin = Arc::new(HlsOrigin::new(dir, 6, 3, 6));
        assert!(origin.register(SegmentRecord::new(0, 4000, false)).await);
        let settings = TvTsSettings {
            ffmpeg_path: PathBuf::from("/nonexistent/ffmpeg-missing-xyz"),
            startup_timeout: Duration::from_secs(2),
            ..TvTsSettings::default()
        };
        let pipeline = TvTsPipeline::new(settings, "input::Prime", Arc::clone(&origin));
        let before = pipeline.fanout();
        assert_eq!(before.write(Bytes::from_static(b"a"), None), 0);
        let error = pipeline.start("x", 0, None).await.err().unwrap();
        assert!(error.0.contains("failed to start ffmpeg"), "{error}");
        let after = pipeline.fanout();
        assert_eq!(after.write(Bytes::from_static(b"b"), None), 1, "a failed start must not publish a fresh fanout");
    }
}
