//! TV channel HLS origin and encoder.
//!
//! One pipeline per channel transcodes the playout into HLS segments
//! in the channel directory. This module owns the local origin: a
//! sliding window media playlist shared by all viewers, written
//! atomically after each new segment, with old segments deleted
//! beyond the window plus a grace. The encoder side lives in
//! [`encoder`], the supervised worker in [`pipeline`].
//!
//! Output fps is a constant 25 for every profile, independent of the
//! source rate. A fixed rate keeps the GOP (2 s), the segment length
//! (4 s) and the timeline offsets exact, and every source lands on
//! the same cadence. Pacing holds the next chunk process: ffmpeg
//! runs without `-re` in bounded media chunks and the worker sleeps
//! before a chunk until wall time catches up with the media timeline
//! minus the lead, so the burst fill at start stays fast and the
//! lead stays exact at chunk granularity on every platform.
//!
//! The session shape follows `ErsatzTV` `HlsSessionWorker` and its
//! ffmpeg segmenter arguments: altered from `ErsatzTV`, `zlib`
//! licence.
//!
//! ```text
//! zlib License
//!
//! Copyright (c) 2026 Jason Dove
//!
//! This software is provided 'as-is', without any express or implied
//! warranty. In no event will the authors be held liable for any
//! damages arising from the use of this software.
//!
//! Permission is granted to anyone to use this software for any
//! purpose, including commercial applications, and to alter it and
//! redistribute it freely, subject to the following restrictions:
//!
//! 1. The origin of this software must not be misrepresented; you must not
//!    claim that you wrote the original software. If you use this software
//!    in a product, an acknowledgment in the product documentation would be
//!    appreciated but is not required.
//! 2. Altered source versions must be plainly marked as such, and must not be
//!    misrepresented as being the original software.
//! 3. This notice may not be removed or altered from any source distribution.
//! ```

pub mod encoder;
pub mod pipeline;

pub use encoder::{build_ffmpeg_args, build_ffmpeg_args_with_options, build_ffmpeg_args_with_slate_text};
pub use pipeline::{
    is_saturated, is_saturation_error, StaticTvVideoSource, TvHlsHandle, TvHlsPipeline, TvPlayoutItemPlan,
    TvPlayoutSource, TvVideoInfo, TvVideoSource, SATURATED_MESSAGE,
};
use std::{
    collections::HashSet,
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// Segment file name of one global segment index.
pub fn segment_file_name(index: u64) -> String { format!("seg-{index:06}.ts") }

/// Strict inverse of [`segment_file_name`]: `seg-` plus six or more
/// digits plus `.ts`. Anything else (paths, separators, traversal)
/// is rejected, so a validated name is safe to join onto the
/// channel directory.
pub fn parse_segment_index(name: &str) -> Option<u64> {
    let stem = name.strip_prefix("seg-")?.strip_suffix(".ts")?;
    if stem.len() < 6 || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// True when `name` is a plain segment file name, never a path.
pub fn is_valid_segment_name(name: &str) -> bool { parse_segment_index(name).is_some() }

/// Run-unique origin ids. Segment indexes restart at zero for
/// every encoder run, so a served segment name carries the run id
/// of the origin that produced it: a URL of a retired run then
/// resolves nowhere instead of returning the new run's file of
/// the same plain name.
static ORIGIN_RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Binds a plain segment file name to the encoder run that
/// produced it (`r<run>-seg-000000.ts`). Returns `None` for a
/// name that is not a plain segment file name.
pub fn bound_segment_name(run_id: u64, plain_name: &str) -> Option<String> {
    is_valid_segment_name(plain_name).then(|| format!("r{run_id}-{plain_name}"))
}

/// Strict inverse of [`bound_segment_name`]: the run id and the
/// plain segment file name. Anything else is rejected.
pub fn parse_bound_segment_name(name: &str) -> Option<(u64, String)> {
    let (digits, plain) = name.strip_prefix('r')?.split_once('-')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let run_id = digits.parse().ok()?;
    is_valid_segment_name(plain).then(|| (run_id, plain.to_string()))
}

/// Percent-encodes every byte outside the unreserved set. The
/// channel id carries a colon separator, which most filesystems
/// reject or mangle, so the directory name uses this encoding.
fn encode_dir_part(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Longest encoded directory name kept verbatim. Past the bound
/// the storage key switches to a truncated prefix plus a digest:
/// percent encoding grows unicode ids past the 255-byte
/// component limit, and a legacy name that long never existed on
/// disk (creation failed), so no free directory is renamed.
const MAX_DIR_NAME_BYTES: usize = 180;
const TRUNCATED_PREFIX_BYTES: usize = 120;

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Directory name of one channel inside the TV channel root.
/// Bounded and stable: the plain percent encoding for short ids,
/// a prefix plus digest past [`MAX_DIR_NAME_BYTES`]. The digest
/// form carries a `.h` marker the plain encoder never emits (it
/// percent-encodes `.`), so a truncated key can never equal the
/// plain key of a shorter id.
pub fn channel_dir_name(channel_id: &str) -> String {
    let encoded = encode_dir_part(channel_id);
    if encoded.len() <= MAX_DIR_NAME_BYTES {
        return encoded;
    }
    // The encoded form is ASCII, so the prefix cut is safe.
    let prefix = encoded.get(..TRUNCATED_PREFIX_BYTES).unwrap_or(&encoded);
    format!("{prefix}.h{:016x}", fnv1a64(channel_id.as_bytes()))
}

/// Channel directory: `<storage>/channels/tv/<channel_id>/`.
pub fn tv_channel_dir(storage_dir: &Path, channel_id: &str) -> PathBuf {
    storage_dir.join("channels").join("tv").join(channel_dir_name(channel_id))
}

/// Directory holding persisted TV channel playout files: `<storage>/channels/tv`.
pub fn tv_playout_dir(storage_dir: &Path) -> PathBuf { storage_dir.join("channels").join("tv") }

/// Windows-safe persisted playout filename for one TV channel id.
pub fn tv_playout_file_name(channel_id: &str) -> String { format!("{}.json", channel_dir_name(channel_id)) }

/// Removes every channel segment subdirectory under `<storage>/channels/tv`
/// on server boot while keeping persisted `*.json` playout files intact.
/// A missing root is not an error.
pub async fn clean_tv_channel_dirs(storage_dir: &Path) -> std::io::Result<()> {
    let root = storage_dir.join("channels").join("tv");
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let is_dir = entry.file_type().await.is_ok_and(|ft| ft.is_dir());
        if is_dir {
            match tokio::fs::remove_dir_all(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        } else if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
    Ok(())
}

/// Removes one channel directory without recreating it. Used on
/// pipeline stop. A missing directory is not an error.
pub async fn remove_channel_dir(dir: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Removes one channel directory and recreates it empty. Used on
/// pipeline start. A missing directory is not an error.
pub async fn clean_channel_dir(dir: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    tokio::fs::create_dir_all(dir).await
}

/// Hardware acceleration of the channel encoder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TvHwaccel {
    #[default]
    None,
    Vaapi,
    Nvenc,
    Qsv,
    Videotoolbox,
}

impl TvHwaccel {
    /// Short lowercase name for logs.
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Vaapi => "vaapi",
            Self::Nvenc => "nvenc",
            Self::Qsv => "qsv",
            Self::Videotoolbox => "videotoolbox",
        }
    }
}

/// Normalized output profile of one channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TvProfileSettings {
    pub width: u32,
    pub height: u32,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    /// Constant output frame rate. 25 for every profile, see the
    /// module doc.
    pub fps: u32,
}

impl TvProfileSettings {
    pub const fn new(width: u32, height: u32, video_bitrate_kbps: u32, audio_bitrate_kbps: u32) -> Self {
        Self { width, height, video_bitrate_kbps, audio_bitrate_kbps, fps: 25 }
    }
}

impl Default for TvProfileSettings {
    fn default() -> Self { Self::new(1280, 720, 4000, 192) }
}

/// One media chunk of the encoder plan: a bounded span of one
/// playout item, transcoded by one ffmpeg process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkPlan {
    /// Candidate id of the item this chunk belongs to.
    pub candidate_id: String,
    /// File to transcode, or `None` for the generated slate.
    pub source_path: Option<PathBuf>,
    /// Position inside the item (or slate) where this chunk starts.
    pub seek_ms: u64,
    /// Media span this chunk covers.
    pub take_ms: u64,
    /// `-output_ts_offset` of this chunk in milliseconds: the sum
    /// of every earlier chunk span, first chunk at 0. Offsets grow
    /// by the exact chunk spans, so timestamps stay monotonic
    /// across chunk and item boundaries.
    pub ts_offset_ms: u64,
    /// True at the first chunk of an item after the first one: the
    /// first segment of the chunk carries the discontinuity flag.
    pub discontinuity: bool,
    /// True at the first chunk of every item, first item included.
    pub first_in_item: bool,
}

/// Settings of one TV HLS pipeline. `ffmpeg_path` defaults to a
/// plain `ffmpeg` PATH lookup, matching the audio pipeline.
#[derive(Debug, Clone)]
pub struct TvHlsSettings {
    pub ffmpeg_path: PathBuf,
    pub storage_dir: PathBuf,
    pub profile: TvProfileSettings,
    pub hwaccel: TvHwaccel,
    /// Device for vaapi and qsv (`/dev/dri/renderD128` by default).
    pub hwaccel_device: Option<String>,
    /// How far ahead of real time transcoding may run.
    pub lead: Duration,
    /// Media span one ffmpeg process covers before pacing holds
    /// the next process.
    pub chunk_ms: u64,
    /// HLS segment length. Must be a multiple of the 2 s GOP.
    pub segment_ms: u64,
    /// Segments listed in the media playlist.
    pub window_segments: usize,
    /// Extra segments kept on disk beyond the window for viewers
    /// that are slightly behind.
    pub grace_segments: usize,
    /// Wait for a transcode permit before the start fails.
    pub acquire_timeout: Duration,
    /// Worker poll cadence for new segments.
    pub poll_interval: Duration,
    /// No new segment within this span counts as a failed start
    /// (the hardware fallback triggers here).
    pub startup_timeout: Duration,
    /// Grace for the worker task to end after a stop signal.
    pub stop_timeout: Duration,
}

impl Default for TvHlsSettings {
    fn default() -> Self {
        Self {
            ffmpeg_path: PathBuf::from("ffmpeg"),
            storage_dir: PathBuf::from("storage"),
            profile: TvProfileSettings::default(),
            hwaccel: TvHwaccel::None,
            hwaccel_device: None,
            lead: Duration::from_secs(45),
            chunk_ms: 60_000,
            segment_ms: 4_000,
            window_segments: 6,
            grace_segments: 3,
            acquire_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(200),
            startup_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(5),
        }
    }
}

impl TvHlsSettings {
    /// Channel directory this pipeline writes segments into.
    pub fn channel_dir(&self, channel_id: &str) -> PathBuf { tv_channel_dir(&self.storage_dir, channel_id) }

    /// Fixed `#EXT-X-TARGETDURATION` of every playlist this run
    /// writes: one second above the longest segment the segmenter
    /// can close. A segment ends at the first keyframe at or
    /// after `segment_ms`, keyframes land every 2 s GOP, so no
    /// segment reaches `segment_ms + 2000` ms. The header must
    /// not shrink when the sliding window holds only short item
    /// tails (RFC 8216 section 6.2.1 keeps it fixed per run).
    pub fn target_duration_secs(&self) -> u32 {
        let bound_ms = self.segment_ms.max(1).saturating_add(2_000);
        u32::try_from(bound_ms.div_ceil(1_000)).unwrap_or(u32::MAX)
    }

    /// Media-time lag the continuous TS remuxer can trail the
    /// live edge by: one chunk span plus the larger of the
    /// encoder lead and the playlist window span.
    pub fn remuxer_lag_ms(&self) -> u64 {
        let segment_ms = self.segment_ms.max(1);
        let chunk_ms = if self.chunk_ms == 0 { 60_000 } else { self.chunk_ms };
        let lead_ms = u64::try_from(self.lead.as_millis()).unwrap_or(u64::MAX);
        let window_ms = segment_ms.saturating_mul(self.window_segments.max(1) as u64);
        chunk_ms.saturating_add(lead_ms.max(window_ms))
    }

    /// Segments kept on disk: the window plus grace, grown to cover
    /// the continuous TS remuxer lag plus one more chunk span. The
    /// remuxer reads segments at realtime pace while the encoder
    /// registers one chunk span in a burst, so it trails the newest
    /// segment by up to the lag. The feeder also starts a full lag
    /// behind the live edge, and the next burst lands before it
    /// consumes that trail, so retention covers the start budget
    /// plus the burst: short of that, the burst evicts the segment
    /// the feeder opens next and the remuxer exits. A zero chunk
    /// span encodes whole items; the floor then covers the default
    /// span. The covered span is media time, so it converts to
    /// records at the shortest segment the timeline can carry (one
    /// second): short items produce shorter segments than the
    /// nominal segment length, and sizing by the nominal length
    /// would keep less media time than the encoder lead. Keeping
    /// more records costs disk: at the nominal segment length the
    /// retained count holds several minutes of segment files per
    /// channel.
    pub fn retained_segments(&self) -> usize {
        let window = self.window_segments.max(1);
        let segment_ms = self.segment_ms.max(1);
        let shortest_segment_ms = segment_ms.min(1_000);
        let chunk_ms = if self.chunk_ms == 0 { 60_000 } else { self.chunk_ms };
        let covered_ms = self.remuxer_lag_ms().saturating_add(chunk_ms);
        let covered_segments = usize::try_from(covered_ms.div_ceil(shortest_segment_ms)).unwrap_or(usize::MAX);
        let needed = window.saturating_add(covered_segments).saturating_add(2);
        needed.max(window.saturating_add(self.grace_segments))
    }
}

/// One completed segment known to the origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRecord {
    pub index: u64,
    pub name: String,
    pub duration_ms: u64,
    pub discontinuity_before: bool,
}

impl SegmentRecord {
    pub fn new(index: u64, duration_ms: u64, discontinuity_before: bool) -> Self {
        Self { index, name: segment_file_name(index), duration_ms, discontinuity_before }
    }
}

/// Renders the sliding window media playlist for `records` (in
/// order). The window holds the last `window` records; the media
/// sequence is the global index of its first segment. A
/// discontinuity flag renders before its segment unless that
/// segment opens the playlist. `target_duration_secs` is the
/// run-fixed header value and `discontinuity_base` counts the
/// discontinuities that already slid out of `records`.
pub fn render_playlist(
    records: &[SegmentRecord],
    window: usize,
    target_duration_secs: u32,
    discontinuity_base: u64,
) -> String {
    let window = window.max(1);
    let shown_start = records.len().saturating_sub(window);
    let shown: &[SegmentRecord] = &records[shown_start..];
    let sequence = shown.first().map_or(0, |rec| rec.index);
    // Discontinuities before the first shown segment: the
    // evicted base, the retained records ahead of the window,
    // and the head segment's own flag (its marker is suppressed
    // at position 0, so the sequence value carries it instead).
    let head_flags = records[..shown_start].iter().filter(|rec| rec.discontinuity_before).count();
    let head_flag = u64::from(shown.first().is_some_and(|rec| rec.discontinuity_before));
    let disc_sequence =
        discontinuity_base.saturating_add(u64::try_from(head_flags).unwrap_or(u64::MAX)).saturating_add(head_flag);
    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
    let _ = writeln!(out, "#EXT-X-TARGETDURATION:{target_duration_secs}");
    let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{sequence}");
    if disc_sequence > 0 {
        let _ = writeln!(out, "#EXT-X-DISCONTINUITY-SEQUENCE:{disc_sequence}");
    }
    for (position, rec) in shown.iter().enumerate() {
        if rec.discontinuity_before && position > 0 {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let _ = writeln!(out, "#EXTINF:{}.{:03},", rec.duration_ms / 1000, rec.duration_ms % 1000);
        out.push_str(&rec.name);
        out.push('\n');
    }
    out
}

/// Parses a rewritten progress line: how long to wait before the
/// next chunk may start, in milliseconds. The worker may run until
/// its media position stays `lead_ms` ahead of wall time. Returns
/// 0 while it still runs ahead inside the lead.
pub const fn pace_wait_ms(media_offset_ms: u64, lead_ms: u64, elapsed_wall_ms: u64) -> u64 {
    let due = media_offset_ms.saturating_sub(lead_ms);
    due.saturating_sub(elapsed_wall_ms)
}

struct OriginState {
    records: Vec<SegmentRecord>,
    playlist_text: Option<String>,
    generation: u64,
    /// Identity of the current encoder run. A reset assigns a
    /// fresh one, so segment URLs minted by an older run of the
    /// same origin stop resolving.
    run_id: u64,
    /// Discontinuities carried by records that already slid out
    /// of retention. They sit before every retained record, so
    /// the renderer adds them to its sequence base.
    discontinuity_base: u64,
    /// Evicted segment files whose deletion waits for a
    /// successful playlist publish.
    pending_deletions: Vec<PathBuf>,
    /// Set when the pending list dropped an entry at its bound.
    /// The next successful publish reconciles the directory so
    /// the dropped files do not leak.
    deletions_dropped: bool,
    /// Highest segment index whose pending deletion was dropped.
    /// The sweep deletes only files at or below the cutoff
    /// captured with the published playlist, so a segment the
    /// encoder wrote but has not registered yet survives.
    dropped_up_to: Option<u64>,
}

/// Bound for evicted segment files awaiting a playlist publish.
/// Publishes that keep failing must not grow the list without
/// limit; entries dropped at the bound are reclaimed by a
/// directory reconcile after the next successful publish.
const MAX_PENDING_DELETIONS: usize = 4096;

/// Appends one evicted segment file to the deletions waiting for
/// a successful publish, dropping the oldest entries at the bound
/// and flagging the loss for the next reconcile.
fn push_pending_deletion(state: &mut OriginState, path: PathBuf) {
    state.pending_deletions.push(path);
    while state.pending_deletions.len() > MAX_PENDING_DELETIONS {
        let dropped = state.pending_deletions.remove(0);
        state.deletions_dropped = true;
        if let Some(index) = dropped.file_name().and_then(|name| name.to_str()).and_then(parse_segment_index) {
            state.dropped_up_to = Some(state.dropped_up_to.map_or(index, |cutoff| cutoff.max(index)));
        }
        log::warn!("tv hls pending segment deletions over bound; oldest entry dropped");
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Local HLS origin of one channel: segment registry, sliding
/// window playlist file, and segment file lookup for the viewer
/// route. One origin is shared by all viewers of the channel.
pub struct HlsOrigin {
    dir: PathBuf,
    window: usize,
    grace: usize,
    target_duration_secs: u32,
    state: tokio::sync::Mutex<OriginState>,
    /// Serializes playlist writes and reset file removal, so a
    /// stale write cannot land after a reset cleared the files.
    write_lock: tokio::sync::Mutex<()>,
    /// Wakes waiters when a segment registers or the origin resets,
    /// so they do not poll the record list.
    changed: tokio::sync::Notify,
}

impl HlsOrigin {
    pub fn new(dir: PathBuf, window_segments: usize, grace_segments: usize, target_duration_secs: u32) -> Self {
        Self {
            dir,
            window: window_segments.max(1),
            grace: grace_segments,
            target_duration_secs,
            state: tokio::sync::Mutex::new(OriginState {
                records: Vec::new(),
                playlist_text: None,
                generation: 0,
                run_id: ORIGIN_RUN_COUNTER.fetch_add(1, Ordering::Relaxed),
                discontinuity_base: 0,
                pending_deletions: Vec::new(),
                deletions_dropped: false,
                dropped_up_to: None,
            }),
            write_lock: tokio::sync::Mutex::new(()),
            changed: tokio::sync::Notify::new(),
        }
    }

    pub fn dir(&self) -> &Path { &self.dir }

    /// Run-unique id of the current encoder run. Every reset
    /// assigns a fresh one, so segment URLs bound to a retired
    /// run never resolve against this origin again.
    pub async fn run_id(&self) -> u64 { self.state.lock().await.run_id }

    /// Playlist file path (`index.m3u8` inside the channel dir).
    pub fn playlist_path(&self) -> PathBuf { self.dir.join("index.m3u8") }

    /// Current media playlist text, once at least one segment is
    /// registered.
    pub async fn playlist(&self) -> Option<String> { self.state.lock().await.playlist_text.clone() }

    /// Playlist text together with the run id and generation of
    /// the run that produced it, read in one critical section so
    /// a reset between the reads cannot label an old run's
    /// playlist with the new run's identity.
    pub async fn playlist_with_run_id(&self) -> (u64, u64, Option<String>) {
        let state = self.state.lock().await;
        (state.run_id, state.generation, state.playlist_text.clone())
    }

    /// Snapshot of the retained segment records, oldest first.
    pub async fn records(&self) -> Vec<SegmentRecord> { self.state.lock().await.records.clone() }

    /// Snapshot of the retained records together with the origin
    /// generation they belong to, read in one critical section so a
    /// reset between the two reads cannot pair old records with a
    /// new generation (or the other way round).
    pub async fn records_with_generation(&self) -> (u64, Vec<SegmentRecord>) {
        let state = self.state.lock().await;
        (state.generation, state.records.clone())
    }

    /// Number of retained segment records.
    pub async fn record_count(&self) -> usize { self.state.lock().await.records.len() }

    /// Waits until the origin holds at least `min` records or the
    /// deadline passes. Returns whether the count was reached.
    pub async fn wait_records(&self, min: usize, deadline: tokio::time::Instant) -> bool {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.record_count().await >= min {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.record_count().await >= min;
            }
        }
    }

    /// Waits for the next registration or reset, at most `limit`.
    pub async fn wait_changed(&self, limit: Duration) {
        let notified = self.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let _ = tokio::time::timeout(limit, notified).await;
    }

    /// Current origin generation. A reset bumps it, so work from
    /// an older encoder run cannot register into the new timeline.
    pub async fn generation(&self) -> u64 { self.state.lock().await.generation }

    /// Validates `name` as a plain segment file name and returns
    /// its path when the file exists. Traversal, nested paths and
    /// foreign names never resolve.
    /// Alias of [`Self::segment_path`]: the file path of one
    /// segment for the viewer route.
    pub async fn segment(&self, name: &str) -> Option<PathBuf> { self.segment_path(name).await }

    pub async fn segment_path(&self, name: &str) -> Option<PathBuf> {
        if !is_valid_segment_name(name) {
            return None;
        }
        let path = self.dir.join(name);
        let is_file = tokio::fs::metadata(&path).await.is_ok_and(|meta| meta.is_file());
        is_file.then_some(path)
    }

    /// Resolves a run-bound segment name against this origin: the
    /// run id must be the current run's, so a segment URL minted
    /// by a retired run resolves nowhere even when the new run
    /// wrote a file of the same plain name.
    pub async fn bound_segment_path(&self, name: &str) -> Option<PathBuf> {
        let (run_id, plain_name) = parse_bound_segment_name(name)?;
        if run_id != self.run_id().await {
            return None;
        }
        self.segment_path(&plain_name).await
    }

    /// Opens the file of a run-bound segment name and returns the
    /// handle only when the run and generation that validated it
    /// are still current after the open. Streaming the handle
    /// serves bytes of the validated run even when a restart
    /// replaces the directory entry afterwards.
    pub async fn bound_segment_handle(&self, name: &str) -> Option<tokio::fs::File> {
        let (run_id, plain_name) = parse_bound_segment_name(name)?;
        let (expected_run, generation) = {
            let state = self.state.lock().await;
            (state.run_id, state.generation)
        };
        if run_id != expected_run {
            return None;
        }
        let file = tokio::fs::File::open(self.dir.join(&plain_name)).await.ok()?;
        let state = self.state.lock().await;
        if state.run_id != expected_run || state.generation != generation {
            return None;
        }
        Some(file)
    }

    /// Registers one completed segment, rewrites the playlist
    /// atomically, and deletes segment files that fell out of the
    /// window plus grace. Records must arrive in index order;
    /// duplicates and out-of-order records are ignored and report
    /// `false`.
    pub async fn register(&self, record: SegmentRecord) -> bool {
        let generation = self.generation().await;
        self.register_as(record, generation).await
    }

    /// Like [`Self::register`], but only applies while `generation`
    /// is still current. A worker from an older run reports `false`
    /// here instead of mixing its segments into the new timeline.
    pub async fn register_as(&self, record: SegmentRecord, generation: u64) -> bool {
        // Snapshot the pending deletions and the dropped-deletion
        // cutoff together with the playlist text, in the same
        // critical section that commits this registration.
        let accepted: Option<(String, Vec<PathBuf>, Option<u64>)> = {
            let mut state = self.state.lock().await;
            if state.generation != generation {
                return false;
            }
            let in_order = state.records.last().is_none_or(|last| record.index > last.index);
            if in_order {
                state.records.push(record);
                let keep = self.window.saturating_add(self.grace).max(1);
                while state.records.len() > keep {
                    let dropped = state.records.remove(0);
                    if dropped.discontinuity_before {
                        state.discontinuity_base = state.discontinuity_base.saturating_add(1);
                    }
                    push_pending_deletion(&mut state, self.dir.join(dropped.name));
                }
                let base = state.discontinuity_base;
                state.playlist_text =
                    Some(render_playlist(&state.records, self.window, self.target_duration_secs, base));
                let text = state.playlist_text.clone().unwrap_or_default();
                Some((text, state.pending_deletions.clone(), state.dropped_up_to))
            } else {
                None
            }
        };
        let Some((_accepted_text, captured_deletions, dropped_cutoff)) = accepted else { return false };
        self.changed.notify_waiters();
        let _write_guard = self.write_lock.lock().await;
        // Re-read under the write lock: a writer delayed since its
        // snapshot must publish the current playlist, not its own.
        let (current_generation, current_text) = {
            let state = self.state.lock().await;
            (state.generation, state.playlist_text.clone())
        };
        if current_generation == generation {
            if let Some(text) = &current_text {
                match self.write_playlist_atomic(text).await {
                    Ok(()) => {
                        // The disk playlist no longer references the
                        // snapshotted evicted files; delete only
                        // those. Deletions appended after the
                        // snapshot stay pending for a later publish,
                        // so this write can never delete a file its
                        // own playlist still references. A failed
                        // publish likewise keeps every entry pending.
                        // Dequeue only entries whose unlink
                        // succeeded (or found nothing): a failed
                        // unlink stays pending for the next publish.
                        let mut deleted: HashSet<PathBuf> = HashSet::new();
                        for path in &captured_deletions {
                            match tokio::fs::remove_file(path).await {
                                Ok(()) => {
                                    deleted.insert(path.clone());
                                }
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                    deleted.insert(path.clone());
                                }
                                Err(error) => {
                                    log::warn!("tv hls stale segment remove failed {}: {error}", path.display());
                                }
                            }
                        }
                        if !deleted.is_empty() {
                            let mut state = self.state.lock().await;
                            state.pending_deletions.retain(|path| !deleted.contains(path));
                        }
                        self.reconcile_dropped_deletions(dropped_cutoff).await;
                    }
                    Err(error) => {
                        log::warn!("tv hls playlist write failed in {}: {error}", self.dir.display());
                    }
                }
            }
        }
        true
    }

    /// Reclaims segment files whose pending deletion was dropped
    /// at the bound. Runs only after a successful publish, under
    /// the write lock. Only files at or below `cutoff` (captured
    /// with the published playlist in one critical section) and
    /// outside the retained records go, so a segment the encoder
    /// wrote but has not registered yet survives. The flag stays
    /// set until a sweep completes without error and no drop
    /// landed during the sweep.
    async fn reconcile_dropped_deletions(&self, cutoff: Option<u64>) {
        let retained: HashSet<String> = {
            let state = self.state.lock().await;
            if !state.deletions_dropped {
                return;
            }
            state.records.iter().map(|record| record.name.clone()).collect()
        };
        let Some(cutoff) = cutoff else { return };
        let mut failed = false;
        match tokio::fs::read_dir(&self.dir).await {
            Ok(mut entries) => loop {
                match entries.next_entry().await {
                    Ok(Some(entry)) => {
                        let name = entry.file_name();
                        let Some(name) = name.to_str() else { continue };
                        let Some(index) = parse_segment_index(name) else { continue };
                        if index <= cutoff && !retained.contains(name) {
                            match tokio::fs::remove_file(entry.path()).await {
                                Ok(()) => {}
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                                Err(error) => {
                                    failed = true;
                                    log::warn!(
                                        "tv hls dropped segment sweep failed {}: {error}",
                                        entry.path().display()
                                    );
                                }
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        failed = true;
                        log::warn!("tv hls dropped segment sweep read failed in {}: {error}", self.dir.display());
                        break;
                    }
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                failed = true;
                log::warn!("tv hls dropped segment sweep read failed in {}: {error}", self.dir.display());
            }
        }
        if !failed {
            let mut state = self.state.lock().await;
            // A drop above the swept cutoff (landed during the
            // publish or the sweep) keeps the flag for the next one.
            if state.dropped_up_to == Some(cutoff) {
                state.deletions_dropped = false;
            }
        }
    }

    /// Clears the registry and removes every segment and playlist
    /// file of this origin. The channel directory itself stays.
    /// Bumps the generation and assigns a fresh run id first, so
    /// a late registration or playlist write from the old run
    /// cannot land afterwards and old segment URLs stop
    /// resolving.
    pub async fn reset(&self) {
        {
            let mut state = self.state.lock().await;
            state.records.clear();
            state.playlist_text = None;
            state.generation = state.generation.saturating_add(1);
            state.run_id = ORIGIN_RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
            state.discontinuity_base = 0;
            state.pending_deletions.clear();
            state.deletions_dropped = false;
            state.dropped_up_to = None;
        }
        self.changed.notify_waiters();
        let _write_guard = self.write_lock.lock().await;
        let ffmpeg_playlist = self.dir.join("ffmpeg.m3u8");
        let _ = tokio::fs::remove_file(&ffmpeg_playlist).await;
        let _ = tokio::fs::remove_file(self.playlist_path()).await;
        if let Ok(mut entries) = tokio::fs::read_dir(&self.dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name();
                if name.to_str().is_some_and(is_valid_segment_name) {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
    }

    async fn write_playlist_atomic(&self, text: &str) -> std::io::Result<()> {
        let stamp = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = self.dir.join(format!(".index.m3u8.tmp-{}-{stamp}", std::process::id()));
        let write_result = async {
            tokio::fs::write(&temp_path, text.as_bytes()).await?;
            tokio::fs::rename(&temp_path, self.playlist_path()).await
        }
        .await;
        if write_result.is_err() {
            let _ = tokio::fs::remove_file(&temp_path).await;
        }
        write_result
    }
}

/// One entry of the temporary ffmpeg playlist: segment name and
/// exact duration in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegSegment {
    pub name: String,
    pub duration_ms: u64,
}

/// Parses an ffmpeg `#EXTINF` duration (`4.000000`) to
/// milliseconds, rounding the fourth fractional digit half up.
/// Non-digit input is rejected.
fn parse_duration_ms(text: &str) -> Option<u64> {
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if !frac.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds: u64 = whole.parse().ok()?;
    let mut millis: u64 = 0;
    for (position, digit) in frac.bytes().enumerate() {
        if position < 3 {
            millis = millis * 10 + u64::from(digit - b'0');
        } else if position == 3 {
            if digit >= b'5' {
                millis += 1;
            }
            break;
        }
    }
    for _ in frac.len().min(3)..3 {
        millis *= 10;
    }
    Some(seconds.saturating_mul(1000).saturating_add(millis))
}

/// Parses the playlist the segmenter rewrites after each closed
/// segment. Only `#EXTINF` plus name pairs with a valid segment
/// name survive; durations round to milliseconds.
pub fn parse_ffmpeg_playlist(text: &str) -> Vec<FfmpegSegment> {
    let mut out = Vec::new();
    let mut pending_ms: Option<u64> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let seconds = rest.split(',').next().unwrap_or("");
            pending_ms = parse_duration_ms(seconds);
        } else if !line.is_empty() && !line.starts_with('#') {
            if let Some(duration_ms) = pending_ms.take() {
                if is_valid_segment_name(line) {
                    out.push(FfmpegSegment { name: line.to_string(), duration_ms });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn wait_records_wakes_on_register_and_times_out_without() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = std::sync::Arc::new(HlsOrigin::new(dir, 6, 2, 6));
        let far = tokio::time::Instant::now() + Duration::from_secs(30);
        let waiter = {
            let origin = std::sync::Arc::clone(&origin);
            tokio::spawn(async move {
                let started = tokio::time::Instant::now();
                (origin.wait_records(2, far).await, started.elapsed())
            })
        };
        tokio::task::yield_now().await;
        assert!(origin.register(rec(0, 4000, false)).await);
        assert!(origin.register(rec(1, 4000, false)).await);
        let (reached, elapsed) = waiter.await.unwrap();
        assert!(reached);
        assert!(elapsed < Duration::from_secs(5), "woken by the registration, not the deadline: {elapsed:?}");

        let short = tokio::time::Instant::now() + Duration::from_millis(50);
        assert!(!origin.wait_records(3, short).await, "missing records time out");
    }

    fn rec(index: u64, duration_ms: u64, discontinuity_before: bool) -> SegmentRecord {
        SegmentRecord::new(index, duration_ms, discontinuity_before)
    }

    #[test]
    fn render_playlist_exact_text_with_discontinuity_and_sequence() {
        let records = vec![rec(0, 4000, false), rec(1, 4000, false), rec(2, 2000, true), rec(3, 4000, false)];
        assert_eq!(
            render_playlist(&records, 6, 4, 0),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:4.000,\nseg-000000.ts\n#EXTINF:4.000,\nseg-000001.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2.000,\nseg-000002.ts\n#EXTINF:4.000,\nseg-000003.ts\n"
        );
    }

    #[test]
    fn render_playlist_slides_the_window_and_drops_a_head_discontinuity() {
        let records: Vec<SegmentRecord> = (0..10).map(|i| rec(i, 4300, i == 4 || i == 8)).collect();
        assert_eq!(
            render_playlist(&records, 6, 5, 0),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:4.300,\nseg-000004.ts\n#EXTINF:4.300,\nseg-000005.ts\n#EXTINF:4.300,\nseg-000006.ts\n#EXTINF:4.300,\nseg-000007.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:4.300,\nseg-000008.ts\n#EXTINF:4.300,\nseg-000009.ts\n"
        );
    }

    #[test]
    fn render_target_duration_stays_fixed_when_the_window_holds_only_tails() {
        let records = vec![rec(0, 4000, false), rec(1, 2000, false), rec(2, 2000, false)];
        assert_eq!(
            render_playlist(&records, 2, 4, 0),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.000,\nseg-000001.ts\n#EXTINF:2.000,\nseg-000002.ts\n"
        );
    }

    #[test]
    fn render_discontinuity_sequence_counts_the_head_discontinuity() {
        let records: Vec<SegmentRecord> = (0..10).map(|i| rec(i, 4300, i == 4 || i == 8)).collect();
        let text = render_playlist(&records, 6, 5, 0);
        assert!(text.contains("#EXT-X-MEDIA-SEQUENCE:4\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n"), "{text}");
        assert!(text.contains("#EXT-X-DISCONTINUITY\n#EXTINF:4.300,\nseg-000008.ts\n"), "{text}");
    }

    #[test]
    fn render_discontinuity_sequence_adds_the_evicted_base() {
        let records: Vec<SegmentRecord> = (4..10).map(|i| rec(i, 4300, i == 4 || i == 8)).collect();
        let text = render_playlist(&records, 6, 5, 1);
        assert!(text.contains("#EXT-X-DISCONTINUITY-SEQUENCE:2\n"), "{text}");
    }

    #[tokio::test]
    async fn origin_discontinuity_sequence_survives_retention_eviction() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 2, 6);
        for index in 0..14u64 {
            tokio::fs::write(dir.join(segment_file_name(index)), b"x").await.unwrap();
            assert!(origin.register(rec(index, 4000, index == 2 || index == 8)).await);
        }
        let playlist = origin.playlist().await.unwrap();
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:8\n"), "{playlist}");
        assert!(playlist.contains("#EXT-X-DISCONTINUITY-SEQUENCE:2\n"), "{playlist}");
    }

    #[test]
    fn settings_target_duration_covers_segment_plus_gop() {
        assert_eq!(TvHlsSettings::default().target_duration_secs(), 6);
        let settings = TvHlsSettings { segment_ms: 6_000, ..TvHlsSettings::default() };
        assert_eq!(settings.target_duration_secs(), 8);
    }

    #[test]
    fn render_playlist_empty_is_the_header_without_segments() {
        assert_eq!(
            render_playlist(&[], 6, 6, 0),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:0\n"
        );
    }

    #[test]
    fn segment_names_validate_strictly() {
        assert_eq!(segment_file_name(7), "seg-000007.ts");
        assert_eq!(parse_segment_index("seg-000007.ts"), Some(7));
        assert_eq!(parse_segment_index("seg-123456.ts"), Some(123_456));
        for bad in [
            "../seg-000001.ts",
            "..\\seg-000001.ts",
            "/tmp/seg-000001.ts",
            "sub/seg-000001.ts",
            "seg-1.ts",
            "seg-12345.ts",
            "seg-000001.txt",
            "seg-00000a.ts",
            "SEG-000001.ts",
            "index.m3u8",
            "",
            "seg-000001.ts ",
            " seg-000001.ts",
        ] {
            assert_eq!(parse_segment_index(bad), None, "{bad}");
            assert!(!is_valid_segment_name(bad), "{bad}");
        }
    }

    #[test]
    fn segment_names_past_one_million_validate_and_parse() {
        assert_eq!(segment_file_name(1_000_000), "seg-1000000.ts");
        assert_eq!(parse_segment_index("seg-1000000.ts"), Some(1_000_000));
        assert!(is_valid_segment_name("seg-1000000.ts"));
    }

    #[test]
    fn channel_dir_name_encodes_dots() {
        assert_eq!(channel_dir_name(".."), "%2E%2E");
        assert_eq!(channel_dir_name("."), "%2E");
        assert_eq!(channel_dir_name("Prime."), "Prime%2E");
        assert_eq!(tv_channel_dir(Path::new("/data"), ".."), Path::new("/data/channels/tv/%2E%2E"));
    }

    #[tokio::test]
    async fn delayed_writer_publishes_the_current_playlist_not_its_stale_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = std::sync::Arc::new(HlsOrigin::new(dir.clone(), 6, 40, 6));
        let generation = origin.generation().await;
        for index in 0..2u64 {
            tokio::fs::write(dir.join(segment_file_name(index)), b"x").await.unwrap();
        }
        // Hold the write lock so the registration below captures its
        // playlist snapshot and then blocks before writing it.
        let write_guard = origin.write_lock.lock().await;
        let writer_origin = std::sync::Arc::clone(&origin);
        let writer = tokio::spawn(async move { writer_origin.register_as(rec(0, 4000, false), generation).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while origin.records().await.len() != 1 {
            assert!(tokio::time::Instant::now() < deadline, "writer must commit its state");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // A second registration commits newer state while the first
        // writer still holds its older snapshot.
        {
            let mut state = origin.state.lock().await;
            state.records.push(rec(1, 4000, false));
            state.playlist_text = Some(render_playlist(&state.records, 6, 6, 0));
        }
        drop(write_guard);
        assert!(writer.await.unwrap());
        let state_text = origin.playlist().await.unwrap();
        let disk_text = tokio::fs::read_to_string(origin.playlist_path()).await.unwrap();
        assert_eq!(disk_text, state_text, "the delayed writer must publish the current playlist");
        assert!(disk_text.contains("seg-000001.ts"), "{disk_text}");
    }

    #[test]
    fn channel_dir_name_stays_within_component_limits_for_long_unicode_ids() {
        let long_id = format!("tv::{}", "番".repeat(40));
        let dir_name = channel_dir_name(&long_id);
        assert!(dir_name.len() <= 180, "dir name {} bytes: {dir_name}", dir_name.len());
        assert!(dir_name.is_ascii(), "{dir_name}");
        assert_eq!(dir_name, channel_dir_name(&long_id), "storage key must be stable");
        let file_name = tv_playout_file_name(&long_id);
        assert!(file_name.len() <= 200, "playout file name {} bytes: {file_name}", file_name.len());
        assert!(
            std::path::Path::new(&file_name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("json")),
            "{file_name}"
        );
        // Short ids keep the plain percent encoding.
        assert_eq!(channel_dir_name("input::Prime"), "input%3A%3APrime");
    }

    #[tokio::test]
    async fn failed_playlist_write_keeps_evicted_segment_files_until_a_publish_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 2, 6);
        for index in 0..9u64 {
            tokio::fs::write(dir.join(segment_file_name(index)), b"x").await.unwrap();
            assert!(origin.register(rec(index, 4000, false)).await);
        }
        // Keep is window + grace = 8, so seg-000000 fell out and
        // its file is gone after the successful publish.
        assert!(!dir.join("seg-000000.ts").exists());
        // Sabotage the next publish: index.m3u8 as a directory makes
        // the atomic rename fail.
        tokio::fs::remove_file(origin.playlist_path()).await.unwrap();
        tokio::fs::create_dir(origin.playlist_path()).await.unwrap();
        tokio::fs::write(dir.join("seg-000009.ts"), b"x").await.unwrap();
        assert!(origin.register(rec(9, 4000, false)).await);
        assert!(dir.join("seg-000001.ts").exists(), "evicted segment must survive until a publish succeeds");
        // Repair the publish path; the next successful write drains
        // the pending deletions.
        tokio::fs::remove_dir(origin.playlist_path()).await.unwrap();
        tokio::fs::write(dir.join("seg-000010.ts"), b"x").await.unwrap();
        assert!(origin.register(rec(10, 4000, false)).await);
        assert!(!dir.join("seg-000001.ts").exists(), "pending deletion drains after publish");
        assert!(!dir.join("seg-000002.ts").exists());
        let on_disk = tokio::fs::read_to_string(origin.playlist_path()).await.unwrap();
        assert_eq!(on_disk, origin.playlist().await.unwrap());
    }

    #[tokio::test]
    async fn delayed_writer_keeps_deletions_appended_after_its_snapshot_pending() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = std::sync::Arc::new(HlsOrigin::new(dir.clone(), 2, 0, 6));
        for index in 0..2u64 {
            tokio::fs::write(dir.join(segment_file_name(index)), b"x").await.unwrap();
            assert!(origin.register(rec(index, 4000, false)).await);
        }
        let generation = origin.generation().await;
        // Hold the write lock so the writer captures its snapshot
        // and blocks before publishing it.
        let write_guard = origin.write_lock.lock().await;
        let writer_origin = std::sync::Arc::clone(&origin);
        let writer = tokio::spawn(async move { writer_origin.register_as(rec(2, 4000, false), generation).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while origin.records().await.first().is_none_or(|first| first.index != 1) {
            assert!(tokio::time::Instant::now() < deadline, "writer must commit its state");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // Another registration commits while the first writer is
        // still unpublished: seg-000001 falls out of retention.
        {
            let mut state = origin.state.lock().await;
            let dropped = state.records.remove(0);
            assert_eq!(dropped.index, 1);
            state.pending_deletions.push(dir.join(&dropped.name));
            state.records.push(rec(3, 4000, false));
            state.playlist_text = Some(render_playlist(&state.records, 2, 6, state.discontinuity_base));
        }
        drop(write_guard);
        assert!(writer.await.unwrap());
        assert!(!dir.join("seg-000000.ts").exists(), "the snapshotted deletion drains");
        assert!(dir.join("seg-000001.ts").exists(), "a deletion appended after the snapshot must stay pending");
        assert_eq!(
            origin.state.lock().await.pending_deletions,
            vec![dir.join("seg-000001.ts")],
            "only the snapshotted deletions are drained"
        );
        let on_disk = tokio::fs::read_to_string(origin.playlist_path()).await.unwrap();
        assert_eq!(on_disk, origin.playlist().await.unwrap());
        // The next successful publish drains the kept deletion.
        tokio::fs::write(dir.join("seg-000004.ts"), b"x").await.unwrap();
        assert!(origin.register(rec(4, 4000, false)).await);
        assert!(!dir.join("seg-000001.ts").exists(), "pending deletion drains on the next publish");
    }

    #[tokio::test]
    async fn pending_deletions_stay_bounded_when_publishes_keep_failing() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 2, 0, 6);
        // A directory at the playlist path makes every publish fail.
        tokio::fs::create_dir(origin.playlist_path()).await.unwrap();
        for index in 0..(MAX_PENDING_DELETIONS as u64 + 64) {
            assert!(origin.register(rec(index, 4000, false)).await);
        }
        assert_eq!(origin.state.lock().await.pending_deletions.len(), MAX_PENDING_DELETIONS);
    }

    #[tokio::test]
    async fn dropped_pending_deletions_are_reclaimed_on_the_next_successful_publish() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 2, 0, 6);
        assert!(origin.register(rec(0, 4000, false)).await);
        // A lost deletion entry and a retained segment file.
        tokio::fs::write(dir.join("seg-000000.ts"), b"retained").await.unwrap();
        tokio::fs::write(dir.join("seg-000099.ts"), b"dropped").await.unwrap();
        {
            let mut state = origin.state.lock().await;
            for extra in 0..=MAX_PENDING_DELETIONS {
                push_pending_deletion(&mut state, dir.join(format!("seg-{:06}.ts", 1000 + extra)));
            }
            assert!(state.deletions_dropped, "overflow must flag the lost cleanup work");
            assert_eq!(state.pending_deletions.len(), MAX_PENDING_DELETIONS);
        }
        assert!(origin.register(rec(1, 4000, false)).await);
        assert!(!dir.join("seg-000099.ts").exists(), "the dropped deletion file is reclaimed after publish");
        assert!(dir.join("seg-000000.ts").exists(), "a retained record file survives the reconcile");
        assert!(!origin.state.lock().await.deletions_dropped, "the flag clears after the reconcile");
    }

    #[tokio::test]
    async fn failed_pending_deletion_stays_pending_for_retry() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 1, 0, 6);
        // A directory at the segment path makes the unlink fail
        // with a non-NotFound error.
        tokio::fs::create_dir(dir.join(segment_file_name(0))).await.unwrap();
        assert!(origin.register(rec(0, 4000, false)).await);
        tokio::fs::write(dir.join(segment_file_name(1)), b"x").await.unwrap();
        assert!(origin.register(rec(1, 4000, false)).await);
        let pending = origin.state.lock().await.pending_deletions.clone();
        assert_eq!(pending, vec![dir.join(segment_file_name(0))]);
        tokio::fs::remove_dir(dir.join(segment_file_name(0))).await.unwrap();
        tokio::fs::write(dir.join(segment_file_name(2)), b"x").await.unwrap();
        assert!(origin.register(rec(2, 4000, false)).await);
        let pending = origin.state.lock().await.pending_deletions.clone();
        assert!(pending.is_empty(), "a successful retry clears the pending deletion: {pending:?}");
    }

    #[tokio::test]
    async fn dropped_deletion_sweep_keeps_unregistered_segments_above_cutoff() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 2, 0, 6);
        for index in 0..2u64 {
            tokio::fs::write(dir.join(segment_file_name(index)), b"x").await.unwrap();
            assert!(origin.register(rec(index, 4000, false)).await);
        }
        // Overflow drops the pending deletion for segment 0, so
        // the sweep cutoff is 0. Segment 3 is written by the
        // encoder but not registered yet.
        {
            let mut state = origin.state.lock().await;
            push_pending_deletion(&mut state, dir.join(segment_file_name(0)));
            for extra in 0..MAX_PENDING_DELETIONS {
                push_pending_deletion(&mut state, dir.join(format!("filler-{extra}.ts")));
            }
            assert!(state.deletions_dropped, "overflow must flag the dropped deletion");
        }
        tokio::fs::write(dir.join(segment_file_name(3)), b"future").await.unwrap();
        tokio::fs::write(dir.join(segment_file_name(2)), b"x").await.unwrap();
        assert!(origin.register(rec(2, 4000, false)).await);
        assert!(!dir.join(segment_file_name(0)).exists(), "the evicted segment file is gone");
        assert!(
            dir.join(segment_file_name(3)).exists(),
            "the sweep must not delete a segment above the eviction cutoff"
        );
        assert!(!origin.state.lock().await.deletions_dropped, "the flag clears after the sweep");
    }

    #[test]
    fn truncated_channel_dir_names_never_collide_with_plain_keys() {
        // The reviewer case: a long id whose truncated form used
        // to equal the plain encoding of a shorter id.
        let long_id = format!("tv::{}", "a".repeat(180));
        let truncated = channel_dir_name(&long_id);
        assert!(truncated.contains(".h"), "truncated key carries the digest marker: {truncated}");
        // The plain encoding of the truncated string as an id is
        // a different channel and must keep its own key space.
        assert_ne!(channel_dir_name(&truncated), truncated);
        assert_eq!(channel_dir_name(&truncated), encode_dir_part(&truncated));
        assert!(!encode_dir_part(&truncated).contains(".h"), "plain encoding never emits the marker");
    }

    #[test]
    fn channel_dir_name_encodes_the_colon_separator() {
        assert_eq!(channel_dir_name("input::Prime"), "input%3A%3APrime");
        assert_eq!(tv_channel_dir(Path::new("/data"), "input::Prime"), Path::new("/data/channels/tv/input%3A%3APrime"));
    }

    #[test]
    fn pace_wait_subtracts_lead_and_elapsed_exactly() {
        assert_eq!(pace_wait_ms(60_000, 45_000, 0), 15_000);
        assert_eq!(pace_wait_ms(60_000, 45_000, 10_000), 5_000);
        assert_eq!(pace_wait_ms(60_000, 45_000, 15_000), 0);
        assert_eq!(pace_wait_ms(60_000, 45_000, 90_000), 0);
        assert_eq!(pace_wait_ms(30_000, 45_000, 0), 0);
        assert_eq!(pace_wait_ms(0, 45_000, 0), 0);
    }

    #[tokio::test]
    async fn bound_segment_handle_keeps_validated_run_bytes_across_a_reset() {
        use tokio::io::AsyncReadExt as _;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 2, 6);
        tokio::fs::write(dir.join("seg-000005.ts"), b"old-run").await.unwrap();
        let bound = bound_segment_name(origin.run_id().await, "seg-000005.ts").expect("bound name");
        let mut handle = origin.bound_segment_handle(&bound).await.expect("handle opens under the current run");

        // The restart replaces the directory entry: the open
        // handle still carries the validated run's bytes.
        origin.reset().await;
        tokio::fs::write(dir.join("seg-000005.ts"), b"new-run").await.unwrap();
        let mut bytes = Vec::new();
        handle.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"old-run", "the handle serves the run that validated it");
        assert!(
            origin.bound_segment_handle(&bound).await.is_none(),
            "the retired run handle no longer opens after the reset"
        );
    }

    #[test]
    fn parse_ffmpeg_playlist_reads_extinf_pairs_only() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:4.000000,\nseg-000007.ts\n#EXTINF:2.500000,\n/tmp/x/seg-000008.ts\n#EXTINF:4.000000,\n../seg-000009.ts\n#EXTINF:1.9999,\nseg-000010.ts\n#EXTINF:0.5,\nseg-000011.ts\n";
        assert_eq!(
            parse_ffmpeg_playlist(text),
            vec![
                FfmpegSegment { name: "seg-000007.ts".to_string(), duration_ms: 4000 },
                FfmpegSegment { name: "seg-000010.ts".to_string(), duration_ms: 2000 },
                FfmpegSegment { name: "seg-000011.ts".to_string(), duration_ms: 500 },
            ]
        );
        assert_eq!(parse_ffmpeg_playlist(""), [] as [FfmpegSegment; 0]);
    }

    #[test]
    fn settings_defaults_are_exact() {
        let settings = TvHlsSettings::default();
        assert_eq!(settings.ffmpeg_path, PathBuf::from("ffmpeg"));
        assert_eq!(
            settings.profile,
            TvProfileSettings { width: 1280, height: 720, video_bitrate_kbps: 4000, audio_bitrate_kbps: 192, fps: 25 }
        );
        assert_eq!(settings.hwaccel, TvHwaccel::None);
        assert_eq!(settings.hwaccel_device, None);
        assert_eq!(settings.lead, Duration::from_secs(45));
        assert_eq!(settings.chunk_ms, 60_000);
        assert_eq!(settings.segment_ms, 4_000);
        assert_eq!(settings.window_segments, 6);
        assert_eq!(settings.grace_segments, 3);
        assert_eq!(settings.acquire_timeout, Duration::from_secs(5));
        assert_eq!(settings.poll_interval, Duration::from_millis(200));
        assert_eq!(settings.startup_timeout, Duration::from_secs(10));
    }

    #[tokio::test]
    async fn origin_registers_prunes_beyond_window_plus_grace_and_serves_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 2, 6);
        assert_eq!(origin.playlist().await, None);
        for index in 0..10u64 {
            tokio::fs::write(dir.join(segment_file_name(index)), b"x").await.unwrap();
            assert!(origin.register(rec(index, 4000, index == 8)).await);
        }
        assert!(!origin.register(rec(9, 4000, false)).await, "duplicate rejected");
        assert!(!origin.register(rec(3, 4000, false)).await, "out of order rejected");
        let records = origin.records().await;
        assert_eq!(records.iter().map(|r| r.index).collect::<Vec<_>>(), vec![2, 3, 4, 5, 6, 7, 8, 9]);
        assert!(!dir.join("seg-000000.ts").exists());
        assert!(!dir.join("seg-000001.ts").exists());
        assert!(dir.join("seg-000002.ts").exists());
        let playlist = origin.playlist().await.unwrap();
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:4\n"), "{playlist}");
        assert!(playlist.contains("#EXT-X-DISCONTINUITY\n#EXTINF:4.000,\nseg-000008.ts\n"), "{playlist}");
        let on_disk = tokio::fs::read_to_string(origin.playlist_path()).await.unwrap();
        assert_eq!(on_disk, playlist);
        assert_eq!(origin.segment_path("seg-000005.ts").await, Some(dir.join("seg-000005.ts")));
        assert_eq!(origin.segment_path("seg-000000.ts").await, None, "pruned file is gone");
        assert_eq!(origin.segment_path("seg-000099.ts").await, None, "valid name, missing file");
        assert_eq!(origin.segment_path("../seg-000005.ts").await, None);
        assert_eq!(origin.segment_path("..%2fseg-000005.ts").await, None);
        assert_eq!(origin.segment_path("/etc/passwd").await, None);
    }

    #[tokio::test]
    async fn bound_segment_names_resolve_only_for_their_own_run() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("seg-000005.ts"), b"x").await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 2, 6);
        let restarted = HlsOrigin::new(dir.clone(), 6, 2, 6);
        assert_ne!(origin.run_id().await, restarted.run_id().await, "each run gets a unique id");

        let bound = bound_segment_name(origin.run_id().await, "seg-000005.ts").expect("bound name");
        assert_eq!(parse_bound_segment_name(&bound), Some((origin.run_id().await, "seg-000005.ts".to_string())));
        assert_eq!(origin.bound_segment_path(&bound).await, Some(dir.join("seg-000005.ts")));
        assert_eq!(
            restarted.bound_segment_path(&bound).await,
            None,
            "a retired run name must not resolve against the new run"
        );
        assert_eq!(origin.bound_segment_path("seg-000005.ts").await, None, "plain names never resolve bound");
        assert_eq!(origin.bound_segment_path("../seg-000005.ts").await, None);
        assert_eq!(bound_segment_name(origin.run_id().await, "../seg-000005.ts"), None);
        // A reset on the same origin starts a new run: URLs of
        // the retired run stop resolving even though the origin
        // object is reused.
        let retired = bound.clone();
        origin.reset().await;
        assert_eq!(origin.bound_segment_path(&retired).await, None, "reset retires the previous run binding");
        tokio::fs::write(dir.join("seg-000005.ts"), b"y").await.unwrap();
        assert_eq!(
            origin.bound_segment_path(&retired).await,
            None,
            "the new run file must not resolve under the retired run id"
        );
        assert_eq!(parse_bound_segment_name("r-seg-000005.ts"), None);
        assert_eq!(parse_bound_segment_name("rx-seg-000005.ts"), None);
    }

    #[test]
    fn retained_segments_cover_the_ts_remuxer_lag() {
        // Defaults: window 6, segment 4 s, chunk 60 s, grace 3, lead 45 s.
        // Lag = chunk span + max(lead, window span) = 105 s. The
        // feeder starts that far behind the live edge and the next
        // chunk burst adds another 60 s before the feeder consumes
        // the trail, so retention covers 105 s + 60 s. At the
        // shortest possible segment (1 s) that is 165 records, plus
        // the window and a two-record margin: 6 + 165 + 2 = 173.
        // One-second items produce one-second segments, so retention
        // must cover the span in media time, not in nominal segments.
        let settings = TvHlsSettings::default();
        assert_eq!(settings.retained_segments(), 173);
        assert_eq!(settings.retained_segments() - settings.window_segments, 167);
        // A smaller chunk span shrinks both the lag and the burst
        // headroom: 8 s + 45 s lag plus an 8 s burst = 61 s = 61
        // one-second records, plus the window and margin:
        // 6 + 61 + 2 = 69.
        let small_chunk = TvHlsSettings { chunk_ms: 8_000, ..TvHlsSettings::default() };
        assert_eq!(small_chunk.retained_segments(), 69);
        // A zero chunk span encodes whole items; the floor keeps
        // the default-span retention.
        let whole_items = TvHlsSettings { chunk_ms: 0, ..TvHlsSettings::default() };
        assert_eq!(whole_items.retained_segments(), 173);
        // An explicit grace above the lag wins over the formula.
        let deep_grace = TvHlsSettings { grace_segments: 200, ..TvHlsSettings::default() };
        assert_eq!(deep_grace.retained_segments(), 206);
    }

    #[tokio::test]
    async fn stale_generation_register_is_rejected_after_reset() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 3, 6);
        let old_generation = origin.generation().await;
        assert_eq!(old_generation, 0);
        assert!(origin.register_as(rec(50, 4000, false), old_generation).await);
        assert_eq!(origin.records().await.iter().map(|record| record.index).collect::<Vec<_>>(), vec![50]);
        origin.reset().await;
        let new_generation = origin.generation().await;
        assert_eq!(new_generation, 1);
        assert!(!origin.register_as(rec(51, 4000, false), old_generation).await);
        assert_eq!(origin.records().await, vec![]);
        assert_eq!(origin.playlist().await, None);
        assert!(!origin.playlist_path().exists(), "stale write must not recreate the playlist");
        assert!(origin.register_as(rec(0, 4000, false), new_generation).await);
        assert_eq!(origin.records().await.iter().map(|record| record.index).collect::<Vec<_>>(), vec![0]);
    }

    #[tokio::test]
    async fn origin_reset_and_dir_cleanup_remove_everything() {
        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path();
        let dir = tv_channel_dir(storage, "input::Prime");
        clean_channel_dir(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir.clone(), 6, 3, 6);
        tokio::fs::write(dir.join("seg-000000.ts"), b"x").await.unwrap();
        assert!(origin.register(rec(0, 4000, false)).await);
        origin.reset().await;
        assert_eq!(origin.playlist().await, None);
        assert_eq!(origin.records().await, [] as [SegmentRecord; 0]);
        assert!(!dir.join("seg-000000.ts").exists());
        assert!(!dir.join("index.m3u8").exists());
        tokio::fs::write(dir.join("seg-000001.ts"), b"x").await.unwrap();
        clean_channel_dir(&dir).await.unwrap();
        assert!(dir.exists());
        assert!(!dir.join("seg-000001.ts").exists());
        clean_tv_channel_dirs(storage).await.unwrap();
        assert!(!dir.exists());
        clean_tv_channel_dirs(storage).await.unwrap();
    }

    #[tokio::test]
    async fn clean_tv_channel_dirs_removes_channel_subdirs_but_keeps_playout_json() {
        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path();
        let dir = tv_channel_dir(storage, "input::Prime");
        clean_channel_dir(&dir).await.unwrap();
        tokio::fs::write(dir.join("seg-000000.ts"), b"x").await.unwrap();
        let playout_file = storage.join("channels").join("tv").join("input%3A%3APrime.json");
        tokio::fs::write(&playout_file, b"{}").await.unwrap();

        clean_tv_channel_dirs(storage).await.unwrap();
        assert!(!dir.exists(), "segment directory must be removed on boot");
        assert!(playout_file.is_file(), "persisted playout json must survive boot cleanup");
    }

    #[tokio::test]
    async fn records_with_generation_returns_one_atomic_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chan");
        clean_channel_dir(&dir).await.unwrap();
        let origin = HlsOrigin::new(dir, 6, 3, 6);
        assert!(origin.register(rec(0, 4000, false)).await);
        let (generation, records) = origin.records_with_generation().await;
        assert_eq!(generation, origin.generation().await);
        assert_eq!(records.iter().map(|record| record.index).collect::<Vec<_>>(), vec![0]);
        origin.reset().await;
        let (generation, records) = origin.records_with_generation().await;
        assert_eq!(generation, 1);
        assert_eq!(records, vec![]);
        assert!(origin.register_as(rec(0, 4000, false), generation).await);
        let (after, records) = origin.records_with_generation().await;
        assert_eq!((after, records.len()), (1, 1));
    }
}
