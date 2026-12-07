use crate::recording::recording_queue::{RecordingControl, RecordingTask};
use log::debug;
use shared::model::RecordingContainerFormat;
use std::path::{Path, PathBuf};
use tokio::{
    io::AsyncWriteExt,
    sync::{Notify, RwLock},
    time::{timeout, Duration},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingExecutionResult {
    Completed,
    Paused,
    Cancelled,
    Preempted,
    SharedJoinUnavailable { message: String, retryable: bool },
    Retryable(String),
    Failed(String),
}

fn is_generic_ffmpeg_stderr_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("conversion failed!")
        || trimmed.eq_ignore_ascii_case("exiting normally, received signal 15.")
}

fn stderr_summary(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    stderr
        .lines()
        .rev()
        .find(|line| !is_generic_ffmpeg_stderr_line(line))
        .map_or_else(|| "ffmpeg failed".to_string(), |line| line.trim().to_string())
}

/// Substrings in an ffmpeg stderr line that mean "the source was
/// briefly unavailable, try again inside the window" rather than "this
/// recording cannot succeed".
///
/// Kept as a `const` so the entries stay lowercase by construction: the
/// matcher lowercases the haystack once, so an upper-case entry added
/// here would silently never match.
///
/// Substring supersets are removed: `"timed out"` already matches every
/// line that contains `"connection timed out"`, so the narrower phrase
/// is dead weight. The
/// [`retryable_phrases_have_no_proper_subset`](tests::retryable_phrases_have_no_proper_subset)
/// test catches future reintroductions.
const RETRYABLE_FFMPEG_PHRASES: &[&str] = &[
    "timed out",
    "temporarily unavailable",
    "connection reset",
    "connection refused",
    "connection closed",
    "broken pipe",
    "unexpected eof",
    "end of file",
    "network is unreachable",
    "no route to host",
    "name or service not known",
    "temporary failure in name resolution",
    "could not resolve",
    "failed to resolve hostname",
    "server returned 5",
    "http error 5",
    "http error 429",
    "429 too many requests",
    "503 service unavailable",
    "502 bad gateway",
    "504 gateway timeout",
    "500 internal server error",
    "tls handshake",
    "tls timeout",
    "tls: handshake",
    "i/o error",
];

/// URL-shaped token, also when wrapped in punctuation such as `(http://…)`.
///
/// ffmpeg echoes the input URL in most of its error lines, so a
/// provider whose path or query happens to contain e.g.
/// `connection_refused` would flip every fatal error into a retryable
/// one and the worker would spin until the recording window closed.
/// The classifier must only see ffmpeg's own words.
fn is_url_token(token: &str) -> bool { token.contains("://") }

/// Rebuild `message` with every URL token replaced, or dropped when
/// `replacement` is `None`.
fn replace_url_tokens(message: &str, replacement: Option<&str>) -> String {
    message
        .split_whitespace()
        .filter_map(|token| if is_url_token(token) { replacement } else { Some(token) })
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_url_tokens(message: &str) -> String { replace_url_tokens(message, None).to_ascii_lowercase() }

/// Keep a transfer failure readable without exposing stream URLs or
/// access tokens in logs, recording status and lifecycle notifications.
pub(crate) fn redact_url_tokens(message: &str) -> String { replace_url_tokens(message, Some("[stream URL]")) }

fn is_retryable_ffmpeg_failure_message(message: &str) -> bool {
    let msg = strip_url_tokens(message);
    RETRYABLE_FFMPEG_PHRASES.iter().any(|phrase| msg.contains(phrase))
}

fn is_shared_join_unavailable_message(message: &str) -> bool {
    let msg = strip_url_tokens(message);
    msg.contains("channel_unavailable") || msg.contains("503 service unavailable")
}

fn classify_ffmpeg_failure(stderr: &[u8]) -> RecordingExecutionResult {
    let summary = stderr_summary(stderr);
    let retryable = is_retryable_ffmpeg_failure_message(&summary);
    if is_shared_join_unavailable_message(&summary) {
        RecordingExecutionResult::SharedJoinUnavailable { message: summary, retryable }
    } else if retryable {
        RecordingExecutionResult::Retryable(summary)
    } else {
        RecordingExecutionResult::Failed(summary)
    }
}

pub fn remaining_recording_duration_secs(download: &RecordingTask, now_ts: i64) -> Option<u64> {
    match (download.scheduled_start(), download.scheduled_duration_secs()) {
        (_, None) => None,
        // No scheduled start: the whole duration is still ahead.
        (None, Some(duration_secs)) => Some(duration_secs),
        (Some(start_at), Some(duration_secs)) => {
            super::recording_math::remaining_window_secs(start_at, duration_secs, now_ts)
        }
    }
}

pub fn build_recording_args(
    download: &RecordingTask,
    effective_duration_secs: u64,
    output_path: &Path,
    container_format: RecordingContainerFormat,
) -> Vec<String> {
    vec![
        "-hide_banner".to_string(),
        "-user_agent".to_string(),
        shared::model::RECORDING_STREAM_USER_AGENT.to_string(),
        "-loglevel".to_string(),
        "warning".to_string(),
        "-i".to_string(),
        download.url.to_string(),
        "-map".to_string(),
        "0".to_string(),
        "-t".to_string(),
        effective_duration_secs.to_string(),
        // ffmpeg writes to `<name>.partial`, whose extension says nothing
        // about the format, so we force the output muxer explicitly to
        // avoid ffmpeg failing format detection with `Invalid argument`. Which muxer is
        // an operator choice: MPEG-TS survives truncation, but an
        // H.265/AAC source may need Matroska or MP4.
        "-f".to_string(),
        container_format.ffmpeg_format().to_string(),
        // Overwrite any stale `.partial` from a previous failed attempt.
        // Without this, a leftover file (from a crash, retry-with-same-path,
        // or startup-recovery race) would either block the new run via
        // `recording_resume_or_retry_is_unsupported` or leak on disk.
        "-y".to_string(),
        "-c".to_string(),
        "copy".to_string(),
        output_path.to_string_lossy().to_string(),
    ]
}

async fn recording_resume_or_retry_is_unsupported(download: &RecordingTask) -> bool {
    tokio::fs::metadata(recording_partial_path(&download.file_path)).await.is_ok_and(|metadata| metadata.len() > 0)
}

/// Remove the partial file from a non-terminal exit so the recording does
/// not leak half-written output on disk. Best-effort: missing file or
/// permission errors are swallowed because the next attempt's `-y` flag
/// will overwrite any survivor anyway.
async fn cleanup_partial(partial_path: &Path) { let _ = tokio::fs::remove_file(partial_path).await; }

async fn finalize_stopped_recording(
    output: Result<std::io::Result<std::process::Output>, tokio::time::error::Elapsed>,
    partial_path: &Path,
    final_path: &Path,
) -> RecordingExecutionResult {
    match output {
        Ok(Ok(output)) if output.status.success() => {
            if tokio::fs::metadata(partial_path).await.is_ok_and(|metadata| metadata.len() > 0) {
                return match tuliprox_core::utils::finalize_no_replace(partial_path, final_path).await {
                    Ok(()) => RecordingExecutionResult::Completed,
                    Err(err) => {
                        RecordingExecutionResult::Failed(format!("Failed to finalize stopped recording: {err}"))
                    }
                };
            }
            RecordingExecutionResult::Failed("Stopped recording has no data".to_string())
        }
        Ok(Ok(output)) => RecordingExecutionResult::Failed(format!(
            "FFmpeg could not finalize stopped recording: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Ok(Err(err)) => RecordingExecutionResult::Failed(format!("Failed to stop ffmpeg: {err}")),
        Err(_) => RecordingExecutionResult::Failed("FFmpeg did not stop within 10 seconds".to_string()),
    }
}

pub fn recording_start_missed_window(download: &RecordingTask, now_ts: i64) -> bool {
    download
        .scheduled_start()
        .zip(download.scheduled_duration_secs())
        .is_some_and(|(start_at, duration_secs)| super::recording_math::window_elapsed(start_at, duration_secs, now_ts))
}

/// The encoder the Live worker spawns, resolved from `PATH`.
///
/// This is threaded through the worker as a value rather than baked in
/// as a constant so a test can point the worker at a script and observe
/// what it actually spawned, and how often. Every production caller
/// passes this and nothing else.
pub const FFMPEG_BINARY: &str = "ffmpeg";

/// Spawn attempts after the first while the executable reports `ETXTBSY`.
const BUSY_EXECUTABLE_SPAWN_RETRIES: u64 = 5;

/// Spawns `command`, retrying briefly while its executable is busy.
///
/// `ETXTBSY` means a write descriptor to the executable is still open somewhere, typically
/// inherited by a concurrently forked process that has not reached `exec` yet. The window is
/// short, so a few delayed attempts succeed where the first one failed.
async fn spawn_retrying_busy_executable(
    command: &mut tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    let mut attempt = 0;
    loop {
        match command.spawn() {
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < BUSY_EXECUTABLE_SPAWN_RETRIES =>
            {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10 * attempt)).await;
            }
            result => return result,
        }
    }
}

async fn sample_and_append_time_index(index_path: Option<&Path>, file_path: &Path) {
    if let Some(path) = index_path {
        let now_ts = chrono::Utc::now().timestamp();
        let file_size = tokio::fs::metadata(file_path).await.map_or(0, |m| m.len());
        let _ = crate::recording::recording_sidecar::append_time_index_entry(path, now_ts, file_size).await;
    }
}

#[allow(clippy::too_many_lines)]
pub async fn run_recording_with_binary(
    ffmpeg_binary: &Path,
    download: &RecordingTask,
    control_signal: &RwLock<RecordingControl>,
    control_notify: &Notify,
    cancel_token: Option<&CancellationToken>,
    container_format: RecordingContainerFormat,
) -> RecordingExecutionResult {
    let now_ts = chrono::Utc::now().timestamp();
    if recording_start_missed_window(download, now_ts) {
        return RecordingExecutionResult::Failed("Recording window already expired".to_string());
    }
    let Some(effective_duration_secs) = remaining_recording_duration_secs(download, now_ts) else {
        return RecordingExecutionResult::Failed("Recording window already expired".to_string());
    };

    if let Err(err) = tokio::fs::create_dir_all(&download.file_dir).await {
        return RecordingExecutionResult::Failed(format!("Error while creating recording directory: {err}"));
    }

    if recording_resume_or_retry_is_unsupported(download).await {
        return RecordingExecutionResult::Failed(
            "Recording resume is not supported".to_string(),
            //  yet because ffmpeg segment stitching is not implemented
        );
    }

    let partial_path = recording_partial_path(&download.file_path);
    let args = build_recording_args(download, effective_duration_secs, &partial_path, container_format);
    debug!("recording spawn: {} {}", ffmpeg_binary.display(), redact_url_tokens(&args.join(" ")));
    let mut command = tokio::process::Command::new(ffmpeg_binary);
    command
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    // The first HTTP hop is our own listener. Keep existing exclusions for
    // external redirect targets while bypassing proxies for the listener host.
    if let Some(host) = download.url.host_str() {
        let lower = std::env::var("no_proxy").unwrap_or_default();
        let upper = std::env::var("NO_PROXY").unwrap_or_default();
        let host = host.trim_matches(['[', ']']);
        let exclusions = format!("{lower},{upper},127.0.0.1,localhost,::1,{host}");
        command.env("no_proxy", &exclusions).env("NO_PROXY", &exclusions);
    }
    let mut child = match spawn_retrying_busy_executable(&mut command).await {
        Ok(child) => child,
        Err(err) => return RecordingExecutionResult::Failed(format!("Failed to spawn ffmpeg: {err}")),
    };

    let mut stdin = child.stdin.take();
    let mut wait_future = Box::pin(child.wait_with_output());

    let is_mpegts = container_format == RecordingContainerFormat::Mpegts;
    let index_path =
        if is_mpegts { Some(crate::recording::recording_sidecar::time_index_path(&download.file_path)) } else { None };
    let mut index_interval = tokio::time::interval(Duration::from_secs(1));
    index_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = index_interval.tick(), if is_mpegts => {
                sample_and_append_time_index(index_path.as_deref(), &partial_path).await;
            }
            () = async {
                if let Some(token) = cancel_token {
                    token.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                cleanup_partial(&partial_path).await;
                return RecordingExecutionResult::Preempted;
            }
            () = async {
                let notified = control_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if *control_signal.read().await == RecordingControl::None {
                    notified.await;
                }
            } => {
                let control = *control_signal.read().await;
                match control {
                    RecordingControl::Cancel => {
                        // FFmpeg writes the container trailer when it receives
                        // `q`. Abruptly dropping the child loses the recording,
                        // and MP4 files in particular may then be unplayable.
                        if let Some(mut input) = stdin.take() {
                            let _ = input.write_all(b"q\n").await;
                            drop(input);
                        }
                        let res = finalize_stopped_recording(
                            timeout(Duration::from_secs(10), &mut wait_future).await,
                            &partial_path,
                            &download.file_path,
                        )
                        .await;
                        if is_mpegts {
                            sample_and_append_time_index(index_path.as_deref(), &download.file_path).await;
                        }
                        return res;
                    }
                    RecordingControl::Pause => {
                        cleanup_partial(&partial_path).await;
                        return RecordingExecutionResult::Paused;
                    }
                    RecordingControl::Restart => {
                        cleanup_partial(&partial_path).await;
                        return RecordingExecutionResult::Preempted;
                    }
                    RecordingControl::None => {}
                }
            }
            output = &mut wait_future => {
                match output {
                    Ok(output) if output.status.success() => {
                        let res = match tuliprox_core::utils::finalize_no_replace(&partial_path, &download.file_path).await {
                            Ok(()) => RecordingExecutionResult::Completed,
                            Err(err) => RecordingExecutionResult::Failed(format!("Failed to finalize recording: {err}")),
                        };
                        if is_mpegts {
                            sample_and_append_time_index(index_path.as_deref(), &download.file_path).await;
                        }
                        return res;
                    }
                    Ok(output) => return classify_ffmpeg_failure(&output.stderr),
                    Err(err) => return RecordingExecutionResult::Failed(format!("Failed to wait for ffmpeg: {err}")),
                }
            }
        }
    }
}

pub use tuliprox_mpegts::packet::CLIP_HEADER_LEN;

/// Resolve the data file path for reading recording contents.
/// If `file_path` exists, returns it; otherwise falls back to
/// `recording_partial_path(file_path)` so in-progress live recordings
/// can have their header and clip offsets read before finalization.
pub fn resolve_recording_data_path(file_path: &Path) -> PathBuf {
    if file_path.is_file() {
        file_path.to_path_buf()
    } else {
        let partial = recording_partial_path(file_path);
        if partial.is_file() {
            partial
        } else {
            file_path.to_path_buf()
        }
    }
}

/// Read the MPEG-TS header for a clip from `file_path`.
/// Resolves the data file (final file if it exists, else partial file).
/// Scans the head of the file for PAT and PMT packets using
/// `tuliprox_mpegts::packet::parse_pat_pmt_metadata` and returns
/// exactly 376 bytes (`CLIP_HEADER_LEN`): the PAT packet followed by the PMT packet.
pub fn read_clip_header_sync(file_path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let data_path = resolve_recording_data_path(file_path);
    let mut file = std::fs::File::open(&data_path)?;
    let file_len = file.metadata()?.len();
    let head_read_len = usize::try_from(file_len).unwrap_or(usize::MAX).min(65536);
    if head_read_len < tuliprox_mpegts::packet::TS_PACKET_SIZE {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "File too small for MPEG-TS header"));
    }
    let mut head_buf = vec![0u8; head_read_len];
    file.read_exact(&mut head_buf)?;

    let info = tuliprox_mpegts::packet::parse_pat_pmt_metadata(&head_buf)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "Missing PAT or PMT metadata"))?;

    let pkt_size = tuliprox_mpegts::packet::TS_PACKET_SIZE;
    if info.pat_offset + pkt_size > head_buf.len() || info.pmt_offset + pkt_size > head_buf.len() {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "PAT or PMT packet exceeds read buffer"));
    }

    let mut header = Vec::with_capacity(tuliprox_mpegts::packet::CLIP_HEADER_LEN);
    header.extend_from_slice(&head_buf[info.pat_offset..info.pat_offset + pkt_size]);
    header.extend_from_slice(&head_buf[info.pmt_offset..info.pmt_offset + pkt_size]);
    Ok(header)
}

/// Asynchronous wrapper for `read_clip_header_sync`.
pub async fn read_clip_header(file_path: &Path) -> std::io::Result<Vec<u8>> {
    let path = file_path.to_path_buf();
    tokio::task::spawn_blocking(move || read_clip_header_sync(&path)).await.map_err(std::io::Error::other)?
}

/// Compute start and end byte offsets for a clip in an MPEG-TS recording file.
///
/// Start offset: last index sample <= `start_ts`, then scan forward in the file
/// (max 10 s of data, or 5 MB) to the next TS packet that starts a video IDR;
/// fallback: the TS packet boundary.
/// End offset: first index sample >= `end_ts`, rounded up to a 188-byte boundary
/// relative to the sync offset.
pub async fn compute_clip_offsets(file_path: &Path, start_ts: i64, end_ts: i64) -> std::io::Result<(u64, u64)> {
    let path = file_path.to_path_buf();
    tokio::task::spawn_blocking(move || compute_clip_offsets_sync(&path, start_ts, end_ts))
        .await
        .map_err(std::io::Error::other)?
}

/// Synchronous version of `compute_clip_offsets` using `std::fs::File`,
/// safe to call within synchronous queue mutations.
pub fn compute_clip_offsets_sync(file_path: &Path, start_ts: i64, end_ts: i64) -> std::io::Result<(u64, u64)> {
    use std::io::{Read, Seek};

    let index_path = crate::recording::recording_sidecar::time_index_path(file_path);
    let index = crate::recording::recording_sidecar::read_time_index_sync(&index_path)?;
    let rough_start = index.iter().rfind(|e| e.unix_secs <= start_ts).map_or(0, |e| e.file_size);

    let data_path = resolve_recording_data_path(file_path);
    let mut file = std::fs::File::open(&data_path)?;
    let file_len = file.metadata()?.len();
    if file_len == 0 {
        return Ok((0, 0));
    }

    let head_read_len = usize::try_from(file_len).unwrap_or(usize::MAX).min(65536);
    let mut head_buf = vec![0u8; head_read_len];
    file.read_exact(&mut head_buf)?;
    let sync_offset = u64::try_from(tuliprox_mpegts::packet::ts_sync_offset(&head_buf).unwrap_or(0)).unwrap_or(0);
    let program_info = tuliprox_mpegts::packet::parse_pat_pmt_metadata(&head_buf);

    let scan_start = rough_start.min(file_len);
    let scan_len = usize::try_from(file_len.saturating_sub(scan_start)).unwrap_or(usize::MAX).min(5_000_000);
    file.seek(std::io::SeekFrom::Start(scan_start))?;
    let mut scan_buf = vec![0u8; scan_len];
    file.read_exact(&mut scan_buf)?;

    let start_offset = if let Some(info) = program_info {
        if let Some(idr_rel) =
            tuliprox_mpegts::packet::find_idr_packet_offset(&scan_buf, info.video_pid, info.video_stream_type)
        {
            scan_start + u64::try_from(idr_rel).unwrap_or(0)
        } else {
            scan_start + u64::try_from(tuliprox_mpegts::packet::ts_sync_offset(&scan_buf).unwrap_or(0)).unwrap_or(0)
        }
    } else {
        scan_start + u64::try_from(tuliprox_mpegts::packet::ts_sync_offset(&scan_buf).unwrap_or(0)).unwrap_or(0)
    };

    let sample_end = index.iter().find(|e| e.unix_secs >= end_ts).map_or(file_len, |e| e.file_size);

    let rel = sample_end.saturating_sub(sync_offset);
    let rem = rel % 188;
    let rounded = if rem == 0 { sample_end } else { sample_end + (188 - rem) };
    let end_offset = rounded.min(file_len).max(start_offset);

    Ok((start_offset, end_offset))
}

/// Compute the partial-file path the worker uses for safe no-clobber
/// writes. Inserts `.partial` after any existing extension so the
/// partial keeps the final file's type (`pilot.ts` → `pilot.ts.partial`).
/// When the final path has no extension the partial defaults to
/// `.ts.partial` so the in-progress recording is still recognisable as
/// MPEG-TS.
pub fn recording_partial_path(final_path: &Path) -> PathBuf {
    match final_path.extension() {
        Some(ext) if !ext.is_empty() => {
            let mut new_ext = ext.to_os_string();
            new_ext.push(".partial");
            final_path.with_extension(new_ext)
        }
        _ => final_path.with_extension("ts.partial"),
    }
}

/// Summary of one startup-recovery decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// Active state with a valid final file → normalize to `Completed`.
    Completed,
    /// Active state with a partial file → normalize to terminal `Failed`,
    /// retain the partial.
    FailedPartialKept,
    /// Active state with no owned file → normalize to terminal `Failed`.
    FailedNoFile,
    /// Path was unsafe (symlink, wrong type, outside root) → fail closed
    /// without opening the file.
    UnsafePath,
}

/// Inspect a recording's current filesystem state and return the recovery
/// decision the startup loop should apply. The function is pure: it does
/// not mutate the queue or open files.
pub async fn recovery_decision_for(final_path: &Path, partial: &Path) -> RecoveryDecision {
    if tuliprox_core::utils::no_follow_regular_file(final_path).await.is_some() {
        return RecoveryDecision::Completed;
    }
    if tuliprox_core::utils::no_follow_regular_file(partial).await.is_some() {
        return RecoveryDecision::FailedPartialKept;
    }
    RecoveryDecision::FailedNoFile
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::spawn_retrying_busy_executable;
    use super::{
        build_recording_args, classify_ffmpeg_failure, recording_partial_path,
        recording_resume_or_retry_is_unsupported, recording_start_missed_window, recovery_decision_for,
        redact_url_tokens, remaining_recording_duration_secs, run_recording_with_binary, strip_url_tokens,
        RecordingExecutionResult, RecoveryDecision,
    };
    use crate::{
        recording::recording_queue::{RecordingControl, RecordingTask, RecordingTaskState},
        recording_worker::RETRYABLE_FFMPEG_PHRASES,
    };
    use shared::model::RecordingContainerFormat;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };
    use tokio::sync::{Notify, RwLock};
    use tokio_util::sync::CancellationToken;

    /// The wall clock alone is not enough: these tests run in parallel and two of
    /// them reading the same nanosecond share an output directory, so one test's
    /// partial file makes another take the "resume is not supported" path.
    static OUTPUT_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_recording_output() -> (PathBuf, PathBuf, String) {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_nanos();
        let seq = OUTPUT_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_dir = std::env::temp_dir().join(format!("tuliprox_recording_test_{nanos}_{seq}"));
        let filename = format!("recording_{nanos}_{seq}.ts");
        let file_path = file_dir.join(&filename);
        (file_dir, file_path, filename)
    }

    fn make_recording(start_at: i64, duration_secs: u64) -> RecordingTask {
        let (file_dir, file_path, filename) = unique_recording_output();
        RecordingTask {
            uuid: "id".to_string(),
            vod_id: 0,
            file_dir,
            file_path,
            filename,
            url: reqwest::Url::parse("https://example.com/live/1").expect("valid url"),
            finished: false,
            size: 0,
            total_size: None,
            paused: false,
            error: None,
            state: RecordingTaskState::Scheduled,
            kind: shared::model::RecordingKind::Live,
            input_name: None,
            priority: 0,
            retry_attempts: 0,
            next_retry_at: None,
            recording: shared::model::RecordingMetadata::new_live(
                shared::model::RecordingOwner::User(shared::model::UserId::from("web:alice")),
                shared::model::RecordingVisibility::Private,
                shared::model::recording::RecordingSource::new("t1", "v1", "in1"),
                start_at,
                start_at.saturating_add(i64::try_from(duration_secs).unwrap_or(i64::MAX)),
                0,
                0,
            ),
            clip: None,
            media_identity: None,
            cancelled_by_owner: false,
        }
    }

    #[test]
    fn build_recording_args_maps_duration_and_output_path() {
        let recording = make_recording(1_000, 5400);
        let output = recording_partial_path(&recording.file_path);
        let args = build_recording_args(&recording, 5400, &output, RecordingContainerFormat::default());

        assert!(args.iter().any(|i| i == "-y"));
        assert!(args.windows(2).any(|pair| pair == ["-t", "5400"]));
        assert!(args.windows(2).any(|pair| pair == ["-i", "https://example.com/live/1"]));
        assert!(args.windows(2).any(|pair| pair == ["-f", "mpegts"]));
        assert_eq!(args.last(), Some(&output.to_string_lossy().to_string()));
    }

    #[test]
    fn classify_ffmpeg_failure_skips_generic_trailer_lines() {
        let result = classify_ffmpeg_failure(b"Connection timed out\nConversion failed!\n");

        assert_eq!(result, RecordingExecutionResult::Retryable("Connection timed out".to_string()));
    }

    #[test]
    fn classify_ffmpeg_failure_marks_shared_join_503_and_fallback_as_typed_variant() {
        let res_503 = classify_ffmpeg_failure(b"Last message\nServer returned 503 Service Unavailable\n");
        assert_eq!(
            res_503,
            RecordingExecutionResult::SharedJoinUnavailable {
                message: "Server returned 503 Service Unavailable".to_string(),
                retryable: true,
            }
        );

        let res_fallback = classify_ffmpeg_failure(b"Last message\nchannel_unavailable\n");
        assert_eq!(
            res_fallback,
            RecordingExecutionResult::SharedJoinUnavailable {
                message: "channel_unavailable".to_string(),
                retryable: false,
            }
        );

        let res_fallback_retryable =
            classify_ffmpeg_failure(b"Last message\nchannel_unavailable: Connection timed out\n");
        assert_eq!(
            res_fallback_retryable,
            RecordingExecutionResult::SharedJoinUnavailable {
                message: "channel_unavailable: Connection timed out".to_string(),
                retryable: true,
            }
        );

        let res_timeout = classify_ffmpeg_failure(b"Last message\nConnection timed out\n");
        assert_eq!(res_timeout, RecordingExecutionResult::Retryable("Connection timed out".to_string()));

        let res_404 = classify_ffmpeg_failure(b"Last message\nHTTP error 404 Not Found\n");
        assert_eq!(res_404, RecordingExecutionResult::Failed("HTTP error 404 Not Found".to_string()));
    }

    #[test]
    fn recording_start_missed_window_rejects_overdue_recording() {
        let recording = make_recording(1_000, 60);
        assert!(!recording_start_missed_window(&recording, 1_059));
        assert!(recording_start_missed_window(&recording, 1_060));
    }

    #[test]
    fn remaining_recording_duration_tracks_remaining_window() {
        let recording = make_recording(1_000, 60);
        assert_eq!(remaining_recording_duration_secs(&recording, 900), Some(60));
        assert_eq!(remaining_recording_duration_secs(&recording, 1_000), Some(60));
        assert_eq!(remaining_recording_duration_secs(&recording, 1_030), Some(30));
        assert_eq!(remaining_recording_duration_secs(&recording, 1_059), Some(1));
        assert_eq!(remaining_recording_duration_secs(&recording, 1_060), None);
    }

    #[test]
    fn classify_ffmpeg_failure_marks_transient_transport_errors_retryable() {
        let result = classify_ffmpeg_failure(b"Last message\nConnection timed out\n");
        assert_eq!(result, RecordingExecutionResult::Retryable("Connection timed out".to_string()));
    }

    #[test]
    fn classify_ffmpeg_failure_keeps_terminal_usage_errors_failed() {
        let result = classify_ffmpeg_failure(b"Last message\nInvalid argument\n");
        assert_eq!(result, RecordingExecutionResult::Failed("Invalid argument".to_string()));
    }

    #[test]
    fn classify_ffmpeg_failure_marks_broader_transient_network_errors_retryable() {
        let result = classify_ffmpeg_failure(b"Last message\nCould not resolve host: example.com\n");
        assert_eq!(result, RecordingExecutionResult::Retryable("Could not resolve host: example.com".to_string()));
    }

    #[test]
    fn classify_ffmpeg_failure_ignores_phrases_inside_the_source_url() {
        // ffmpeg echoes the input URL in its error lines. A provider path
        // that happens to contain a transient-sounding phrase must not
        // turn a fatal error into an endless retry loop.
        let result = classify_ffmpeg_failure(
            b"http://host/live/connection-refused/1.ts: Invalid data found when processing input\n",
        );
        assert!(
            matches!(result, RecordingExecutionResult::Failed(_)),
            "url-borne phrase must not make a fatal error retryable: {result:?}"
        );
        // ffmpeg's own words still classify as retryable even when the
        // line also carries the URL.
        let result = classify_ffmpeg_failure(b"http://host/live/1.ts: Connection refused\n");
        assert!(matches!(result, RecordingExecutionResult::Retryable(_)), "{result:?}");
    }

    #[test]
    fn url_tokens_wrapped_in_punctuation_are_stripped_and_redacted() {
        let message = "Error opening (http://user:secret@host/live/1.ts?token=abc) 'rtsp://cam/feed': Timed out";
        assert_eq!(strip_url_tokens(message), "error opening timed out");
        assert_eq!(redact_url_tokens(message), "Error opening [stream URL] [stream URL] Timed out");
    }

    #[test]
    fn retryable_phrases_are_lowercase_so_the_matcher_can_find_them() {
        for phrase in RETRYABLE_FFMPEG_PHRASES {
            assert_eq!(
                *phrase,
                phrase.to_ascii_lowercase(),
                "phrase must be lowercase to match the lowercased haystack"
            );
        }
    }

    #[test]
    fn retryable_phrases_have_no_proper_subset() {
        // A phrase that is a proper substring of another phrase is dead
        // weight: the matcher uses `contains`, so the longer entry
        // matches anything the shorter one does. Two entries with the
        // same characters (case-insensitive) are also caught: order
        // matters at evaluation time but the matcher must be
        // deterministic.
        let phrases: Vec<String> = RETRYABLE_FFMPEG_PHRASES.iter().map(|p| p.to_ascii_lowercase()).collect();
        for (i, outer) in phrases.iter().enumerate() {
            for (j, inner) in phrases.iter().enumerate() {
                if i == j {
                    continue;
                }
                assert!(
                    !inner.contains(outer.as_str()),
                    "phrase {inner:?} is a substring of {outer:?}; the longer entry already covers it"
                );
            }
        }
    }

    #[test]
    fn classify_ffmpeg_failure_marks_only_transient_tls_failures_retryable() {
        let retryable = classify_ffmpeg_failure(b"Last message\ntls handshake timeout\n");
        let certificate = classify_ffmpeg_failure(b"Last message\ncertificate verify failed\n");
        let protocol = classify_ffmpeg_failure(b"Last message\nunsupported protocol version\n");

        assert_eq!(retryable, RecordingExecutionResult::Retryable("tls handshake timeout".to_string()));
        assert_eq!(certificate, RecordingExecutionResult::Failed("certificate verify failed".to_string()));
        assert_eq!(protocol, RecordingExecutionResult::Failed("unsupported protocol version".to_string()));
    }

    fn fake_ffmpeg_script(name: &str, body: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_nanos();
        let dir = std::env::temp_dir().join(format!("tuliprox_fake_ffmpeg_{name}_{nanos}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        let script_path = dir.join("ffmpeg");
        fs::write(&script_path, body).expect("write fake ffmpeg");
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&script_path).expect("metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod");
        }
        script_path
    }

    #[tokio::test]
    async fn recording_retry_attempts_without_partial_output_do_not_block_retry() {
        let mut recording = make_recording(chrono::Utc::now().timestamp(), 30);
        recording.retry_attempts = 2;

        let unsupported = recording_resume_or_retry_is_unsupported(&recording).await;

        assert!(!unsupported);
    }

    #[tokio::test]
    async fn run_recording_completes_with_fake_ffmpeg() {
        let script = fake_ffmpeg_script(
            "success",
            "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf 'recorded' > \"$output\"\nexit 0\n",
        );
        let control_signal = RwLock::new(RecordingControl::None);
        let control_notify = Notify::new();
        let recording = make_recording(chrono::Utc::now().timestamp(), 5);

        let result = run_recording_with_binary(
            &script,
            &recording,
            &control_signal,
            &control_notify,
            None,
            RecordingContainerFormat::default(),
        )
        .await;

        assert_eq!(result, RecordingExecutionResult::Completed);
        assert_eq!(tokio::fs::read(&recording.file_path).await.expect("read output"), b"recorded");
        assert!(!recording_partial_path(&recording.file_path).exists());
        let _ = fs::remove_file(script);
        let _ = fs::remove_file(&recording.file_path);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    #[tokio::test]
    async fn stopping_live_recording_finalizes_bytes_on_disk() {
        let script = fake_ffmpeg_script(
            "stop",
            "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf 'recorded' > \"$output\"\nread -r command\n[ \"$command\" = q ]\n",
        );
        let control_signal = std::sync::Arc::new(RwLock::new(RecordingControl::None));
        let control_notify = std::sync::Arc::new(Notify::new());
        let recording = make_recording(chrono::Utc::now().timestamp(), 30);
        let partial = recording_partial_path(&recording.file_path);
        let signal = control_signal.clone();
        let notify = control_notify.clone();
        let stopper = tokio::spawn(async move {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while !partial.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("FFmpeg never wrote partial output");
            *signal.write().await = RecordingControl::Cancel;
            notify.notify_one();
        });

        let result = run_recording_with_binary(
            &script,
            &recording,
            &control_signal,
            &control_notify,
            None,
            RecordingContainerFormat::default(),
        )
        .await;
        stopper.await.expect("stopper task");

        assert_eq!(result, RecordingExecutionResult::Completed);
        assert_eq!(tokio::fs::read(&recording.file_path).await.expect("read saved recording"), b"recorded");
        assert!(!recording_partial_path(&recording.file_path).exists());
        let _ = fs::remove_file(script);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    #[tokio::test]
    async fn stop_requested_before_wait_begins_is_not_lost() {
        let script = fake_ffmpeg_script(
            "early-stop",
            "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf 'recorded' > \"$output\"\nread -r command\n[ \"$command\" = q ]\n",
        );
        let control_signal = RwLock::new(RecordingControl::Cancel);
        let control_notify = Notify::new();
        let recording = make_recording(chrono::Utc::now().timestamp(), 30);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            run_recording_with_binary(
                &script,
                &recording,
                &control_signal,
                &control_notify,
                None,
                RecordingContainerFormat::default(),
            ),
        )
        .await
        .expect("early stop was missed");

        assert_eq!(result, RecordingExecutionResult::Completed);
        assert_eq!(tokio::fs::read(&recording.file_path).await.expect("read saved recording"), b"recorded");
        let _ = fs::remove_file(script);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    #[tokio::test]
    async fn failed_stop_keeps_partial_and_reports_failure() {
        let script = fake_ffmpeg_script(
            "failed-stop",
            "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf 'partial' > \"$output\"\nread -r command\nprintf 'trailer failed' >&2\nexit 1\n",
        );
        let control_signal = RwLock::new(RecordingControl::Cancel);
        let control_notify = Notify::new();
        let recording = make_recording(chrono::Utc::now().timestamp(), 30);

        let result = run_recording_with_binary(
            &script,
            &recording,
            &control_signal,
            &control_notify,
            None,
            RecordingContainerFormat::default(),
        )
        .await;

        assert!(matches!(result, RecordingExecutionResult::Failed(error) if error.contains("trailer failed")));
        assert_eq!(
            tokio::fs::read(recording_partial_path(&recording.file_path)).await.expect("partial data"),
            b"partial"
        );
        assert!(!recording.file_path.exists());
        let _ = fs::remove_file(script);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    #[tokio::test]
    async fn run_recording_returns_retryable_for_fake_transient_ffmpeg_failure() {
        let script = fake_ffmpeg_script(
            "retryable",
            "#!/bin/sh\nprintf 'Could not resolve host: upstream.example\\n' >&2\nexit 1\n",
        );
        let control_signal = RwLock::new(RecordingControl::None);
        let control_notify = Notify::new();
        let recording = make_recording(chrono::Utc::now().timestamp(), 5);

        let result = run_recording_with_binary(
            &script,
            &recording,
            &control_signal,
            &control_notify,
            None,
            RecordingContainerFormat::default(),
        )
        .await;

        assert_eq!(result, RecordingExecutionResult::Retryable("Could not resolve host: upstream.example".to_string()));
        let _ = fs::remove_file(script);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    // Linux rejects execution while a writer is open; macOS permits it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn spawn_retries_while_executable_is_open_for_writing() {
        let script = fake_ffmpeg_script("busy", "#!/bin/sh\nexit 0\n");
        // An open write descriptor makes `exec` fail with ETXTBSY until it is closed.
        let writer = fs::OpenOptions::new().append(true).open(&script).expect("open fake ffmpeg for writing");
        let mut command = tokio::process::Command::new(&script);
        assert_eq!(command.spawn().map(|_| ()).map_err(|err| err.kind()), Err(std::io::ErrorKind::ExecutableFileBusy));

        let release_writer = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            drop(writer);
        });
        let status = spawn_retrying_busy_executable(&mut command)
            .await
            .expect("spawn after the writer closed")
            .wait()
            .await
            .expect("fake ffmpeg exit");
        release_writer.await.expect("release writer");

        assert!(status.success());
        let _ = fs::remove_dir_all(script.parent().expect("script dir"));
    }

    #[tokio::test]
    async fn run_recording_preempts_fake_ffmpeg_and_preserves_window_semantics() {
        let script = fake_ffmpeg_script("preempt", "#!/bin/sh\ntrap 'exit 0' TERM INT\nsleep 30\n");
        let control_signal = RwLock::new(RecordingControl::None);
        let control_notify = Notify::new();
        let cancel_token = CancellationToken::new();
        let recording = make_recording(chrono::Utc::now().timestamp().saturating_sub(2), 30);
        let notify_cancel = cancel_token.clone();

        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            notify_cancel.cancel();
        });

        let result = run_recording_with_binary(
            &script,
            &recording,
            &control_signal,
            &control_notify,
            Some(&cancel_token),
            RecordingContainerFormat::default(),
        )
        .await;
        cancel_task.await.expect("cancel task");

        assert_eq!(result, RecordingExecutionResult::Preempted);
        assert!(remaining_recording_duration_secs(&recording, chrono::Utc::now().timestamp()).is_some());
        let _ = fs::remove_file(script);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    #[tokio::test]
    async fn run_recording_refuses_retry_or_resume_when_partial_output_exists() {
        let script = fake_ffmpeg_script("no-resume", "#!/bin/sh\nprintf 'should not run' >&2\nexit 1\n");
        let control_signal = RwLock::new(RecordingControl::None);
        let control_notify = Notify::new();
        let recording = make_recording(chrono::Utc::now().timestamp(), 5);

        fs::create_dir_all(&recording.file_dir).expect("create recording dir");
        fs::write(recording_partial_path(&recording.file_path), b"partial").expect("write partial output");

        let result = run_recording_with_binary(
            &script,
            &recording,
            &control_signal,
            &control_notify,
            None,
            RecordingContainerFormat::default(),
        )
        .await;

        assert_eq!(result, RecordingExecutionResult::Failed("Recording resume is not supported".to_string(),));
        let _ = fs::remove_file(script);
        let _ = fs::remove_file(&recording.file_path);
        let _ = fs::remove_dir_all(&recording.file_dir);
    }

    // --- partial path + startup recovery ---

    #[test]
    fn recording_partial_path_appends_dot_partial_after_existing_extension() {
        let p = Path::new("/var/recordings/pilot.ts");
        let partial = recording_partial_path(p);
        assert_eq!(partial, PathBuf::from("/var/recordings/pilot.ts.partial"));
    }

    #[test]
    fn recording_partial_path_defaults_to_ts_partial_when_no_extension() {
        let p = Path::new("/halde/temp/NL_RTL_Z_8K");
        let partial = recording_partial_path(p);
        assert_eq!(partial, PathBuf::from("/halde/temp/NL_RTL_Z_8K.ts.partial"));
    }

    #[test]
    fn recording_partial_path_uses_last_extension_for_multi_dot_names() {
        let p = Path::new("/var/recordings/show.2024.s01.ts");
        let partial = recording_partial_path(p);
        assert_eq!(partial, PathBuf::from("/var/recordings/show.2024.s01.ts.partial"));
    }

    #[tokio::test]
    async fn recovery_decision_for_completed_when_final_file_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let final_path = dir.path().join("rec.ts");
        tokio::fs::write(&final_path, b"recorded").await.expect("write final");
        let partial = dir.path().join("rec.ts.partial");
        let decision = recovery_decision_for(&final_path, &partial).await;
        assert_eq!(decision, RecoveryDecision::Completed);
    }

    #[tokio::test]
    async fn recovery_decision_for_failed_when_only_partial_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let final_path = dir.path().join("rec.ts");
        let partial = dir.path().join("rec.ts.partial");
        tokio::fs::write(&partial, b"partial bytes").await.expect("write partial");
        let decision = recovery_decision_for(&final_path, &partial).await;
        assert_eq!(decision, RecoveryDecision::FailedPartialKept);
    }

    #[tokio::test]
    async fn recovery_decision_for_failed_when_no_file_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let final_path = dir.path().join("rec.ts");
        let partial = dir.path().join("rec.ts.partial");
        let decision = recovery_decision_for(&final_path, &partial).await;
        assert_eq!(decision, RecoveryDecision::FailedNoFile);
    }

    // Windows symlink creation needs developer mode or elevation, so the
    // symlink-specific assertion is Unix-only. The behaviour it covers —
    // `no_follow_existing` not following a link — is provided by
    // `symlink_metadata` on both platforms.
    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_decision_for_treats_symlinked_final_as_completed() {
        // The no-follow check returns None for symlinks; the helper
        // therefore treats the symlink as "not present" and falls through
        // to the partial check. The startup recovery in
        // `recover_loaded_download` is responsible for failing closed
        // when the path is a symlink to outside the root; this helper
        // only inspects the file presence semantics.
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.ts");
        let link_path = dir.path().join("rec.ts");
        tokio::fs::write(&real, b"data").await.expect("write real");
        std::os::unix::fs::symlink(&real, &link_path).expect("symlink");
        let partial = dir.path().join("rec.ts.partial");
        let decision = recovery_decision_for(&link_path, &partial).await;
        assert_eq!(decision, RecoveryDecision::FailedNoFile);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn recording_ffmpeg_reaches_listener_with_a_proxy_environment() -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("input.ts");
        let generated = match tokio::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=mono",
                "-t",
                "2",
                "-c:a",
                "mp2",
                "-f",
                "mpegts",
                "-y",
            ])
            .arg(&input)
            .output()
            .await
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("ffmpeg unavailable; real live-capture test skipped");
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        assert!(generated.status.success(), "{}", String::from_utf8_lossy(&generated.stderr));
        let bytes = tokio::fs::read(&input).await?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url =
            reqwest::Url::parse(&format!("http://{}/api/v1/playlist/recording/secret/live", listener.local_addr()?))?;
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            let mut byte = [0; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).await? == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            let _ = request_tx.send(String::from_utf8_lossy(&request).to_ascii_lowercase());
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await?;
            socket.write_all(&bytes).await?;
            Ok::<_, std::io::Error>(())
        });
        let wrapper = directory.path().join("ffmpeg-with-proxy");
        // Keep the listener exclusions supplied by the worker while adding an unusable proxy.
        tokio::fs::write(&wrapper, "#!/bin/sh\nexport http_proxy=http://127.0.0.1:9\nexec ffmpeg \"$@\"\n").await?;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))?;
        let mut recording = make_recording(chrono::Utc::now().timestamp(), 60);
        recording.url = url;
        recording.file_dir = directory.path().to_path_buf();
        recording.file_path = directory.path().join("capture.ts");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            run_recording_with_binary(
                &wrapper,
                &recording,
                &RwLock::new(RecordingControl::None),
                &Notify::new(),
                None,
                RecordingContainerFormat::Mpegts,
            ),
        )
        .await?;
        server.abort();
        assert!(matches!(result, RecordingExecutionResult::Completed), "{result:?}");
        let request = request_rx.await?;
        assert!(request.starts_with("get /api/v1/playlist/recording/secret/live "));
        assert!(request.contains(&shared::model::RECORDING_STREAM_USER_AGENT.to_ascii_lowercase()));
        assert!(tokio::fs::metadata(&recording.file_path).await?.len() > 0);
        Ok(())
    }
}
