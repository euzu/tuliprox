use crate::model::{ProxyConfig, ResolvedProxy};
use log::{debug, warn};
use reqwest::{
    header::{CONTENT_RANGE, RANGE, USER_AGENT},
    Client, StatusCode,
};
use serde_json::Value;
use shared::{
    defaults::{default_thumbnail_height, default_thumbnail_width},
    model::MediaQuality,
    utils::{is_dash_url, is_hls_url, sanitize_sensitive_info},
};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    fs::{self, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    process::Command,
};
use url::Url;

/// Largest cover image kept in memory, for extracted art and for
/// cover files the API serves. Anything over the cap reads as no
/// cover instead of one unbounded allocation.
pub const MAX_COVER_ART_BYTES: u64 = 20 * 1024 * 1024;

/// Reads a whole file only when its metadata length fits the cap;
/// the bounded read guards a file that grows after the check.
async fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>, String> {
    let metadata = tokio::fs::metadata(path).await.map_err(|e| format!("Failed to stat cover file: {e}"))?;
    if metadata.len() > cap {
        return Err(format!("cover file exceeds the {cap} byte cap"));
    }
    let file = tokio::fs::File::open(path).await.map_err(|e| format!("Failed to read cover art: {e}"))?;
    let mut data = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut data)
        .await
        .map_err(|e| format!("Failed to read cover art: {e}"))?;
    if (data.len() as u64) > cap {
        return Err(format!("cover file exceeds the {cap} byte cap"));
    }
    Ok(data)
}

const FFMPEG_TIMEOUT: Duration = Duration::from_mins(1);
const IMAGE_SCALE_TIMEOUT: Duration = Duration::from_secs(15);
const FFPROBE_SEEKABLE_MAX_WINDOW_BYTES: u64 = 32 * 1024 * 1024;
const FFPROBE_MAX_REDIRECTS: usize = 10;
const FFPROBE_TEMP_STALE_MAX_AGE: Duration = Duration::from_hours(24);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailureKind {
    NotFound,
    Cancelled,
    Other,
}

pub enum ProbeUrlOutcome {
    Success(MediaQuality, Option<Value>, Option<Value>, ProbeStreamStats),
    Failed(ProbeFailureKind),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeStreamStats {
    pub duration_secs: Option<u32>,
    pub bitrate: Option<u32>,
}

/// Common parameters shared across all probe variants.
#[derive(Debug, Clone, Copy)]
pub struct ProbeParams<'a> {
    pub url: &'a str,
    pub user_agent: Option<&'a str>,
    pub analyze_duration: u64,
    pub probe_size: u64,
    pub timeout_secs: u64,
}

/// One running ffmpeg transcode. The caller owns the child, so dropping
/// it (or the struct) kills the process. `stderr_tail` holds the last
/// bytes of stderr for the exit log line.
pub struct TranscodeChild {
    pub child: tokio::process::Child,
    pub stdout: tokio::process::ChildStdout,
    pub stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

const TRANSCODE_STDERR_CAP: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, Default)]
pub struct FfmpegExecutor;

#[derive(Debug, Clone, Copy)]
struct SeekableProbeStage {
    content_length: Option<u64>,
    head_bytes: u64,
    tail_start: Option<u64>,
    fully_materialized: bool,
    range_supported: bool,
}

#[derive(Debug, Clone, Copy)]
struct SpanWriteResult {
    status: StatusCode,
    total_length: Option<u64>,
    bytes_written: u64,
    response_exhausted: bool,
}

impl FfmpegExecutor {
    #[must_use]
    pub const fn new() -> Self { Self }

    /// Checks if the system `ffmpeg` binary is available.
    pub async fn check_ffmpeg_availability(&self) -> bool { self.check_binary_availability("ffmpeg").await }

    // Checks if ffprobe is available in the system path
    pub async fn check_ffprobe_availability(&self) -> bool { self.check_binary_availability("ffprobe").await }

    /// Extracts a JPEG thumbnail from a local file.
    /// Attempts a frame at 180s first and falls back to 0s for short videos.
    pub async fn create_thumbnail(&self, input_path: &str, width: u32, height: u32) -> Result<Vec<u8>, String> {
        let temp_dir = tempfile::tempdir().map_err(|e| format!("Failed to create temp dir: {e}"))?;
        let output_path = temp_dir.path().join("thumb.jpg");
        let scale_filter = build_thumbnail_scale_filter(width, height);

        let output = self
            .run_ffmpeg_with_timeout(&build_thumbnail_args(input_path, &output_path, &scale_filter, 180))
            .await
            .map_err(|e| format!("Failed to run ffmpeg: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("Output file is empty") || stderr.contains("nothing was encoded") {
                debug!("Video shorter than 180s, retrying at position 0: {input_path}");
                let retry = self
                    .run_ffmpeg_with_timeout(&build_thumbnail_args(input_path, &output_path, &scale_filter, 0))
                    .await
                    .map_err(|e| format!("Failed to run ffmpeg retry: {e}"))?;

                if !retry.status.success() {
                    let retry_stderr = String::from_utf8_lossy(&retry.stderr);
                    return Err(format!("ffmpeg failed at position 0: {retry_stderr}"));
                }
            } else {
                return Err(format!("ffmpeg failed: {stderr}"));
            }
        }

        tokio::fs::read(&output_path).await.map_err(|e| format!("Failed to read thumbnail: {e}"))
    }

    pub async fn probe_url(&self, params: &ProbeParams<'_>, proxy: ResolvedProxy<'_>) -> ProbeUrlOutcome {
        match self.exec_ffprobe_output(params, proxy).await {
            Some(output) => parse_ffprobe_output(params.url, &output),
            None => ProbeUrlOutcome::Failed(ProbeFailureKind::Other),
        }
    }

    /// Runs ffprobe like [`Self::probe_url`] and returns the parsed JSON
    /// document (`streams` and `format`) when the probe succeeds.
    pub async fn probe_format(&self, params: &ProbeParams<'_>, proxy: ResolvedProxy<'_>) -> Option<Value> {
        let output = self.exec_ffprobe_output(params, proxy).await?;
        if !output.status.success() {
            return None;
        }
        if let Ok(json) = serde_json::from_slice::<Value>(&output.stdout) {
            Some(json)
        } else {
            warn!("Failed to parse ffprobe json output for {}", sanitize_sensitive_info(params.url));
            None
        }
    }

    /// Extracts embedded cover art from a local media file as JPEG bytes.
    /// Returns an error when the file carries no attached picture or ffmpeg
    /// cannot encode it.
    pub async fn extract_cover_art(&self, input_path: &str) -> Result<Vec<u8>, String> {
        let temp_dir = tempfile::tempdir().map_err(|e| format!("Failed to create temp dir: {e}"))?;
        let output_path = temp_dir.path().join("cover.jpg");
        let args = build_cover_art_args(input_path, &output_path);

        let output = self.run_ffmpeg_with_timeout(&args).await.map_err(|e| format!("Failed to run ffmpeg: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("ffmpeg failed: {stderr}"));
        }

        let data = read_capped(&output_path, MAX_COVER_ART_BYTES).await?;
        if data.is_empty() {
            return Err("ffmpeg produced no cover art".to_string());
        }
        Ok(data)
    }

    /// Scales one image file to a JPEG that fits inside a size by size
    /// box, keeping the aspect ratio. The process runs async under a
    /// short timeout, so one slow render never blocks other requests.
    pub async fn scale_image_to_jpeg(&self, input_path: &str, output_path: &Path, size: u32) -> Result<(), String> {
        let args = build_image_scale_args(input_path, output_path, size);
        let output =
            self.run_ffmpeg_for(&args, IMAGE_SCALE_TIMEOUT).await.map_err(|e| format!("Failed to run ffmpeg: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("ffmpeg failed: {stderr}"));
        }
        Ok(())
    }

    /// Arguments for one audio transcode to stdout. A positive offset
    /// seeks before the input opens, so the decoder skips quickly and
    /// the output starts at the requested position.
    pub fn transcode_args(
        input_path: &str,
        codec: &str,
        container: &str,
        bit_rate_kbps: u32,
        time_offset_secs: f64,
    ) -> Vec<String> {
        let mut args = vec!["-hide_banner".to_string(), "-loglevel".to_string(), "error".to_string()];
        if time_offset_secs > 0.0 {
            args.push("-ss".to_string());
            args.push(time_offset_secs.to_string());
        }
        args.extend([
            "-i".to_string(),
            input_path.to_string(),
            "-map".to_string(),
            "0:a:0".to_string(),
            "-vn".to_string(),
            "-sn".to_string(),
            "-dn".to_string(),
            "-c:a".to_string(),
            codec.to_string(),
            "-b:a".to_string(),
            format!("{bit_rate_kbps}k"),
            "-f".to_string(),
            container.to_string(),
            "pipe:1".to_string(),
        ]);
        args
    }

    /// Starts one audio transcode and drains stderr into a bounded
    /// tail buffer on a background task. The child dies when the
    /// returned handle drops, and the drain task ends with the pipe.
    pub fn spawn_transcode(
        &self,
        input_path: &str,
        codec: &str,
        container: &str,
        bit_rate_kbps: u32,
        time_offset_secs: f64,
    ) -> Result<TranscodeChild, String> {
        let args = Self::transcode_args(input_path, codec, container, bit_rate_kbps, time_offset_secs);
        Self::spawn_transcode_args(&args, Stdio::null())
    }

    /// Starts one audio transcode that reads the input from the
    /// given open file on stdin. On Linux the input name is
    /// `/dev/stdin`, which opens the inherited descriptor: the
    /// child reads the checked file itself, so no pathname swap
    /// between the check and the spawn can redirect it, and a
    /// regular file keeps seeking for a positive time offset.
    pub fn spawn_transcode_stdin(
        &self,
        input: std::fs::File,
        codec: &str,
        container: &str,
        bit_rate_kbps: u32,
        time_offset_secs: f64,
    ) -> Result<TranscodeChild, String> {
        use std::io::Seek as _;
        let mut input = input;
        let _ = input.seek(std::io::SeekFrom::Start(0));
        let args = Self::transcode_args("/dev/stdin", codec, container, bit_rate_kbps, time_offset_secs);
        Self::spawn_transcode_args(&args, Stdio::from(input))
    }

    fn spawn_transcode_args(args: &[String], stdin: Stdio) -> Result<TranscodeChild, String> {
        let mut child = Command::new("ffmpeg")
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| format!("Failed to spawn ffmpeg: {err}"))?;
        let Some(stdout) = child.stdout.take() else {
            return Err("ffmpeg stdout unavailable".to_string());
        };
        let Some(mut stderr) = child.stderr.take() else {
            return Err("ffmpeg stderr unavailable".to_string());
        };
        let stderr_tail: std::sync::Arc<std::sync::Mutex<Vec<u8>>> = std::sync::Arc::default();
        let drain_tail = std::sync::Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 4096];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        let mut tail = drain_tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        append_tail(&mut tail, &buffer[..count]);
                    }
                }
            }
        });
        Ok(TranscodeChild { child, stdout, stderr_tail })
    }

    async fn exec_ffprobe_output(&self, params: &ProbeParams<'_>, proxy: ResolvedProxy<'_>) -> Option<Output> {
        let ProbeParams { url, user_agent, analyze_duration, probe_size, timeout_secs } = *params;
        // Determine timeout: Ensure it's at least as long as the analyze duration + buffer,
        // but respect the user setting if it's longer.
        let analyze_overhead = Duration::from_micros(analyze_duration) + Duration::from_secs(5);
        let config_timeout = Duration::from_secs(timeout_secs);
        let timeout_val = std::cmp::max(analyze_overhead, config_timeout);

        let mut command = Command::new("ffprobe");

        // Ensure the child process is killed if this future is dropped (e.g. by connection preemption)
        command.kill_on_drop(true);

        command
            .arg("-v")
            .arg("error")
            .arg("-show_streams")
            .arg("-show_format")
            .arg("-of")
            .arg("json")
            .arg("-analyzeduration")
            .arg(analyze_duration.to_string())
            .arg("-probesize")
            .arg(probe_size.to_string());

        if apply_proxy_to_ffprobe(&mut command, proxy).is_err() {
            warn!("Invalid ffprobe proxy configuration for {}", sanitize_sensitive_info(url));
            return None;
        }

        if let Some(ua) = user_agent {
            command.arg("-user_agent").arg(ua);
        }

        command.arg(url);

        let output_result = tokio::time::timeout(timeout_val, command.output()).await;

        match output_result {
            Ok(Ok(output)) => Some(output),
            Ok(Err(e)) => {
                warn!("ffprobe execution failed for {}: {}", sanitize_sensitive_info(url), e);
                None
            }
            Err(_) => {
                warn!("ffprobe timed out after {:?} for {}", timeout_val, sanitize_sensitive_info(url));
                None
            }
        }
    }

    pub async fn probe_remote_url(&self, client: &Client, params: &ProbeParams<'_>) -> ProbeUrlOutcome {
        let ProbeParams { url, user_agent, analyze_duration, probe_size, timeout_secs } = *params;
        let analyze_overhead = Duration::from_micros(analyze_duration) + Duration::from_secs(5);
        let config_timeout = Duration::from_secs(timeout_secs);
        let timeout_val = std::cmp::max(analyze_overhead, config_timeout);

        let probe_result = tokio::time::timeout(
            timeout_val,
            self.probe_remote_url_inner(client, url, user_agent, analyze_duration, probe_size),
        )
        .await;

        if let Ok(outcome) = probe_result {
            outcome
        } else {
            warn!("ffprobe remote stdin probe timed out after {:?} for {}", timeout_val, sanitize_sensitive_info(url));
            ProbeUrlOutcome::Failed(ProbeFailureKind::Other)
        }
    }

    pub async fn probe_remote_seekable_url(&self, client: &Client, params: &ProbeParams<'_>) -> ProbeUrlOutcome {
        let ProbeParams { url, user_agent, analyze_duration, probe_size, timeout_secs } = *params;
        let analyze_overhead = Duration::from_micros(analyze_duration) + Duration::from_secs(5);
        let config_timeout = Duration::from_secs(timeout_secs);
        let timeout_val = std::cmp::max(analyze_overhead, config_timeout);

        let probe_result = tokio::time::timeout(
            timeout_val,
            self.probe_remote_seekable_url_inner(client, url, user_agent, analyze_duration, probe_size),
        )
        .await;

        if let Ok(outcome) = probe_result {
            outcome
        } else {
            warn!(
                "ffprobe remote seekable probe timed out after {:?} for {}",
                timeout_val,
                sanitize_sensitive_info(url)
            );
            ProbeUrlOutcome::Failed(ProbeFailureKind::Other)
        }
    }

    /// Wrapper around `Self::probe_url` that races the probe against an optional cancellation token.
    pub async fn probe_url_with_cancel(
        &self,
        params: &ProbeParams<'_>,
        proxy: ResolvedProxy<'_>,
        cancel_token: Option<&tokio_util::sync::CancellationToken>,
    ) -> ProbeUrlOutcome {
        if let Some(token) = cancel_token {
            tokio::select! {
                biased;
                () = token.cancelled() => {
                    warn!("Probe preempted for {}", shared::utils::sanitize_sensitive_info(params.url));
                    ProbeUrlOutcome::Failed(ProbeFailureKind::Cancelled)
                }
                result = self.probe_url(params, proxy) => result,
            }
        } else {
            self.probe_url(params, proxy).await
        }
    }

    pub async fn probe_remote_url_with_cancel(
        &self,
        client: &Client,
        params: &ProbeParams<'_>,
        cancel_token: Option<&tokio_util::sync::CancellationToken>,
    ) -> ProbeUrlOutcome {
        if let Some(token) = cancel_token {
            tokio::select! {
                biased;
                () = token.cancelled() => {
                    warn!("Probe preempted for {}", shared::utils::sanitize_sensitive_info(params.url));
                    ProbeUrlOutcome::Failed(ProbeFailureKind::Cancelled)
                }
                result = self.probe_remote_url(client, params) => result,
            }
        } else {
            self.probe_remote_url(client, params).await
        }
    }

    pub async fn probe_remote_seekable_url_with_cancel(
        &self,
        client: &Client,
        params: &ProbeParams<'_>,
        cancel_token: Option<&tokio_util::sync::CancellationToken>,
    ) -> ProbeUrlOutcome {
        if let Some(token) = cancel_token {
            tokio::select! {
                biased;
                () = token.cancelled() => {
                    warn!("Probe preempted for {}", shared::utils::sanitize_sensitive_info(params.url));
                    ProbeUrlOutcome::Failed(ProbeFailureKind::Cancelled)
                }
                result = self.probe_remote_seekable_url(client, params) => result,
            }
        } else {
            self.probe_remote_seekable_url(client, params).await
        }
    }

    async fn check_binary_availability(&self, binary: &str) -> bool {
        let mut command = Command::new(binary);
        command.arg("-version").kill_on_drop(true);

        match tokio::time::timeout(FFMPEG_TIMEOUT, command.output()).await {
            Ok(Ok(output)) => output.status.success(),
            Ok(Err(_)) | Err(_) => false,
        }
    }

    async fn run_ffmpeg_with_timeout(&self, args: &[String]) -> Result<std::process::Output, String> {
        self.run_ffmpeg_for(args, FFMPEG_TIMEOUT).await
    }

    async fn run_ffmpeg_for(&self, args: &[String], timeout: Duration) -> Result<std::process::Output, String> {
        let child = Command::new("ffmpeg")
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Failed to spawn ffmpeg: {e}"))?;

        tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| format_ffmpeg_timeout_error(args, timeout))?
            .map_err(|e| e.to_string())
    }

    async fn probe_remote_url_inner(
        &self,
        client: &Client,
        url: &str,
        user_agent: Option<&str>,
        analyze_duration: u64,
        probe_size: u64,
    ) -> ProbeUrlOutcome {
        let mut command = Command::new("ffprobe");
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .arg("-v")
            .arg("error")
            .arg("-show_streams")
            .arg("-show_format")
            .arg("-of")
            .arg("json")
            .arg("-analyzeduration")
            .arg(analyze_duration.to_string())
            .arg("-probesize")
            .arg(probe_size.to_string())
            .arg("-i")
            .arg("pipe:0");

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                warn!("ffprobe execution failed for {}: {}", sanitize_sensitive_info(url), err);
                return ProbeUrlOutcome::Failed(ProbeFailureKind::Other);
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            warn!("ffprobe stdin unavailable for {}", sanitize_sensitive_info(url));
            return ProbeUrlOutcome::Failed(ProbeFailureKind::Other);
        };

        let max_bytes = if probe_size == 0 { usize::MAX } else { usize::try_from(probe_size).unwrap_or(usize::MAX) };
        let fetch_result =
            stream_probe_bytes_to_stdin(&mut stdin, client, url, user_agent, probe_size, max_bytes).await;

        let stdin_err = match fetch_result {
            Ok(()) => None,
            Err(ProbeFailureKind::NotFound) => {
                let _ = child.kill().await;
                return ProbeUrlOutcome::Failed(ProbeFailureKind::NotFound);
            }
            Err(kind) => Some(kind),
        };

        if let Err(err) = stdin.shutdown().await {
            if err.kind() != ErrorKind::BrokenPipe {
                debug!(
                    "ffprobe stdin shutdown reported {} for {}, continuing with child output",
                    err,
                    sanitize_sensitive_info(url)
                );
            }
        }
        drop(stdin);

        match child.wait_with_output().await {
            Ok(output) => {
                if let Some(kind) = stdin_err {
                    debug!(
                        "ffprobe remote stdin probe had fetch error, checking child output for {}",
                        sanitize_sensitive_info(url)
                    );
                    let outcome = parse_ffprobe_output(url, &output);
                    if matches!(outcome, ProbeUrlOutcome::Success(..)) {
                        return outcome;
                    }
                    ProbeUrlOutcome::Failed(kind)
                } else {
                    parse_ffprobe_output(url, &output)
                }
            }
            Err(err) => {
                warn!("ffprobe execution failed for {}: {}", sanitize_sensitive_info(url), err);
                ProbeUrlOutcome::Failed(stdin_err.unwrap_or(ProbeFailureKind::Other))
            }
        }
    }

    async fn probe_remote_seekable_url_inner(
        &self,
        client: &Client,
        url: &str,
        user_agent: Option<&str>,
        analyze_duration: u64,
        probe_size: u64,
    ) -> ProbeUrlOutcome {
        let temp_file = match create_seekable_probe_temp_file().await {
            Ok(temp_file) => temp_file,
            Err(kind) => return ProbeUrlOutcome::Failed(kind),
        };
        let temp_path = temp_file.path().to_path_buf();

        let stage = match stage_seekable_probe_file(client, url, user_agent, probe_size, &temp_path).await {
            Ok(stage) => stage,
            Err(kind) => return ProbeUrlOutcome::Failed(kind),
        };

        if !stage.fully_materialized {
            debug!("Running seekable ffprobe probe with staged head/tail data for {}", sanitize_sensitive_info(url));
        }
        probe_local_path_with_ffprobe(&temp_path, analyze_duration, probe_size).await
    }
}

#[must_use]
pub fn is_supported_probe_url(url: &str) -> bool {
    // TODO: HLS manifests are intentionally unsupported for ffprobe-based metadata extraction for now.
    // Probing them correctly requires explicit variant selection and base-url aware follow-up fetching,
    // which we do not model yet. Revisit this once HLS probing semantics are defined.
    // DASH manifests are also excluded for the same reason.
    !is_hls_url(url) && !is_dash_url(url)
}

fn format_ffmpeg_timeout_error(args: &[String], timeout: Duration) -> String {
    let summary = args.join(" ");
    format!("Timed out running ffmpeg after {}s: {summary}", timeout.as_secs())
}

fn probe_bytes_limit(probe_size: u64) -> usize {
    if probe_size == 0 {
        usize::MAX
    } else {
        usize::try_from(probe_size).unwrap_or(usize::MAX)
    }
}

fn seekable_probe_window_bytes(probe_size: u64) -> u64 {
    if probe_size == 0 {
        FFPROBE_SEEKABLE_MAX_WINDOW_BYTES
    } else {
        std::cmp::min(probe_size.max(1), FFPROBE_SEEKABLE_MAX_WINDOW_BYTES)
    }
}

fn seekable_probe_temp_dir() -> PathBuf { std::env::temp_dir().join("ffprobe") }

async fn create_seekable_probe_temp_file() -> Result<tempfile::NamedTempFile, ProbeFailureKind> {
    let temp_dir = seekable_probe_temp_dir();
    if let Err(err) = fs::create_dir_all(&temp_dir).await {
        warn!("Failed to create ffprobe temp dir {}: {}", temp_dir.display(), err);
        return Err(ProbeFailureKind::Other);
    }
    if let Err(err) = cleanup_stale_seekable_probe_files(&temp_dir).await {
        debug!("Failed to cleanup stale ffprobe temp files in {}: {}", temp_dir.display(), err);
    }

    tempfile::Builder::new().prefix("probe-").suffix(".bin").tempfile_in(&temp_dir).map_err(|err| {
        warn!("Failed to create ffprobe temp file in {}: {}", temp_dir.display(), err);
        ProbeFailureKind::Other
    })
}

async fn cleanup_stale_seekable_probe_files(temp_dir: &Path) -> std::io::Result<()> {
    let mut entries = match fs::read_dir(temp_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.starts_with("probe-") {
            continue;
        }

        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(modified_elapsed) = modified.elapsed() else {
            continue;
        };
        if modified_elapsed <= FFPROBE_TEMP_STALE_MAX_AGE {
            continue;
        }

        if let Err(err) = fs::remove_file(&path).await {
            debug!("Failed to remove stale ffprobe temp file {}: {}", path.display(), err);
        }
    }

    Ok(())
}

async fn ensure_probe_file_length(path: &Path, content_length: Option<u64>) -> Result<(), ProbeFailureKind> {
    let Some(content_length) = content_length else {
        return Ok(());
    };
    let file = OpenOptions::new().create(true).write(true).truncate(false).open(path).await.map_err(|err| {
        warn!("Failed to open seekable ffprobe temp file {}: {}", path.display(), err);
        ProbeFailureKind::Other
    })?;
    file.set_len(content_length).await.map_err(|err| {
        warn!("Failed to resize seekable ffprobe temp file {}: {}", path.display(), err);
        ProbeFailureKind::Other
    })
}

async fn flush_probe_file(file: &mut fs::File, path: &Path) -> Result<(), ProbeFailureKind> {
    file.flush().await.map_err(|err| {
        warn!("Failed to flush seekable ffprobe temp file {}: {}", path.display(), err);
        ProbeFailureKind::Other
    })
}

async fn probe_local_path_with_ffprobe(path: &Path, analyze_duration: u64, probe_size: u64) -> ProbeUrlOutcome {
    let display_path = path.to_string_lossy().into_owned();
    let mut command = Command::new("ffprobe");
    command
        .kill_on_drop(true)
        .arg("-v")
        .arg("error")
        .arg("-show_streams")
        .arg("-show_format")
        .arg("-of")
        .arg("json")
        .arg("-analyzeduration")
        .arg(analyze_duration.to_string())
        .arg("-probesize")
        .arg(probe_size.to_string())
        .arg(path);

    match command.output().await {
        Ok(output) => parse_ffprobe_output(&display_path, &output),
        Err(err) => {
            warn!("ffprobe execution failed for {}: {}", sanitize_sensitive_info(&display_path), err);
            ProbeUrlOutcome::Failed(ProbeFailureKind::Other)
        }
    }
}

async fn stage_seekable_probe_file(
    client: &Client,
    url: &str,
    user_agent: Option<&str>,
    probe_size: u64,
    temp_path: &Path,
) -> Result<SeekableProbeStage, ProbeFailureKind> {
    let head_window = seekable_probe_window_bytes(probe_size);
    let tail_window = seekable_probe_window_bytes(probe_size);
    let head_result = fetch_remote_span_to_file(&RemoteSpanRequest {
        client,
        url,
        user_agent,
        range: Some((0, head_window.saturating_sub(1))),
        path: temp_path,
        offset: 0,
        max_bytes: probe_bytes_limit(head_window),
        allow_full_body_write_on_200: true,
    })
    .await?;

    ensure_probe_file_length(temp_path, head_result.total_length).await?;

    let mut stage = SeekableProbeStage {
        content_length: head_result.total_length,
        head_bytes: head_result.bytes_written,
        tail_start: None,
        fully_materialized: head_result.status != StatusCode::PARTIAL_CONTENT
            && head_result.response_exhausted
            && head_result.total_length.is_none_or(|content_length| head_result.bytes_written >= content_length),
        range_supported: head_result.status == StatusCode::PARTIAL_CONTENT,
    };

    if stage.fully_materialized || !stage.range_supported {
        if stage.fully_materialized {
            debug!(
                "Seekable ffprobe probe fully materialized from the first pass for {}",
                sanitize_sensitive_info(url)
            );
        }
        return Ok(stage);
    }

    let Some(content_length) = stage.content_length else {
        return Ok(stage);
    };
    if content_length <= stage.head_bytes {
        stage.fully_materialized = true;
        return Ok(stage);
    }

    let tail_start = content_length.saturating_sub(tail_window).max(stage.head_bytes);
    if tail_start >= content_length {
        return Ok(stage);
    }

    debug!(
        "Staging seekable ffprobe head/tail windows for {} (head={} bytes, tail_start={})",
        sanitize_sensitive_info(url),
        stage.head_bytes,
        tail_start
    );

    let tail_result = fetch_remote_span_to_file(&RemoteSpanRequest {
        client,
        url,
        user_agent,
        range: Some((tail_start, content_length - 1)),
        path: temp_path,
        offset: tail_start,
        max_bytes: probe_bytes_limit(content_length - tail_start),
        allow_full_body_write_on_200: false,
    })
    .await?;

    if tail_result.status == StatusCode::PARTIAL_CONTENT && tail_result.bytes_written > 0 {
        stage.tail_start = Some(tail_start);
        if tail_start == stage.head_bytes && tail_result.bytes_written == content_length - tail_start {
            stage.fully_materialized = true;
        }
    } else {
        debug!(
            "Remote server ignored seekable ffprobe tail range for {}, falling back without tail staging",
            sanitize_sensitive_info(url)
        );
        stage.range_supported = false;
    }

    Ok(stage)
}

/// Sends the probe request and follows redirects with `client`, so every hop keeps the route of
/// the client. A client that does not follow redirects itself (manual redirect mode) still reaches
/// the final resource.
async fn send_probe_request(
    client: &Client,
    url: &str,
    user_agent: Option<&str>,
    range: Option<(u64, u64)>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut current = url.to_string();
    let mut redirects = 0;
    loop {
        let mut request = client.get(&current);
        if let Some(ua) = user_agent {
            request = request.header(USER_AGENT, ua);
        }
        if let Some((start, end)) = range {
            request = request.header(RANGE, format!("bytes={start}-{end}"));
        }
        let response = request.send().await?;
        if !response.status().is_redirection() || redirects >= FFPROBE_MAX_REDIRECTS {
            return Ok(response);
        }
        let next = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| response.url().join(location).ok())
            .filter(|next| matches!(next.scheme(), "http" | "https"));
        let Some(next) = next else {
            return Ok(response);
        };
        current = next.into();
        redirects += 1;
    }
}

struct RemoteSpanRequest<'a> {
    client: &'a Client,
    url: &'a str,
    user_agent: Option<&'a str>,
    range: Option<(u64, u64)>,
    path: &'a Path,
    offset: u64,
    max_bytes: usize,
    allow_full_body_write_on_200: bool,
}

async fn fetch_remote_span_to_file(req: &RemoteSpanRequest<'_>) -> Result<SpanWriteResult, ProbeFailureKind> {
    let RemoteSpanRequest { client, url, user_agent, range, path, offset, max_bytes, allow_full_body_write_on_200 } =
        *req;
    let mut response = match send_probe_request(client, url, user_agent, range).await {
        Ok(response) => response,
        Err(err) => {
            warn!("ffprobe fetch failed for {}: {}", sanitize_sensitive_info(url), err);
            return Err(ProbeFailureKind::Other);
        }
    };

    let status = response.status();
    if status == StatusCode::NOT_FOUND {
        return Err(ProbeFailureKind::NotFound);
    }
    if !status.is_success() && status != StatusCode::PARTIAL_CONTENT {
        warn!("ffprobe fetch returned {} for {}", status, sanitize_sensitive_info(url));
        return Err(ProbeFailureKind::Other);
    }

    let total_length = parse_remote_content_length(&response);
    if status == StatusCode::OK && range.is_some() && !allow_full_body_write_on_200 {
        return Ok(SpanWriteResult { status, total_length, bytes_written: 0, response_exhausted: false });
    }

    let mut file = OpenOptions::new().create(true).write(true).truncate(false).open(path).await.map_err(|err| {
        warn!("Failed to open seekable ffprobe temp file {}: {}", path.display(), err);
        ProbeFailureKind::Other
    })?;
    file.seek(std::io::SeekFrom::Start(offset)).await.map_err(|err| {
        warn!("Failed to seek seekable ffprobe temp file {}: {}", path.display(), err);
        ProbeFailureKind::Other
    })?;

    let mut bytes_written: usize = 0;
    let mut response_exhausted = false;
    while bytes_written < max_bytes {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                response_exhausted = true;
                break;
            }
            Err(err) => {
                warn!("ffprobe fetch body failed for {}: {}", sanitize_sensitive_info(url), err);
                return Err(ProbeFailureKind::Other);
            }
        };

        let remaining = max_bytes.saturating_sub(bytes_written);
        let to_write = chunk.len().min(remaining);
        if to_write == 0 {
            break;
        }
        file.write_all(&chunk[..to_write]).await.map_err(|err| {
            warn!("Failed to write seekable ffprobe temp file {}: {}", path.display(), err);
            ProbeFailureKind::Other
        })?;
        bytes_written += to_write;

        if bytes_written >= max_bytes {
            break;
        }
    }
    flush_probe_file(&mut file, path).await?;

    Ok(SpanWriteResult {
        status,
        total_length,
        bytes_written: u64::try_from(bytes_written).unwrap_or(u64::MAX),
        response_exhausted,
    })
}

fn parse_remote_content_length(response: &reqwest::Response) -> Option<u64> {
    if response.status() == StatusCode::PARTIAL_CONTENT {
        return response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range_total_length);
    }
    response.content_length()
}

fn parse_content_range_total_length(header_value: &str) -> Option<u64> {
    let (_, total_length) = header_value.rsplit_once('/')?;
    if total_length == "*" {
        None
    } else {
        total_length.parse::<u64>().ok()
    }
}

async fn stream_probe_bytes_to_stdin<W>(
    stdin: &mut W,
    client: &Client,
    url: &str,
    user_agent: Option<&str>,
    probe_size_header: u64,
    max_bytes: usize,
) -> Result<(), ProbeFailureKind>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let range = (probe_size_header > 0).then(|| (0, probe_size_header.saturating_sub(1)));
    let mut response = match send_probe_request(client, url, user_agent, range).await {
        Ok(response) => response,
        Err(err) => {
            warn!("ffprobe fetch failed for {}: {}", sanitize_sensitive_info(url), err);
            return Err(ProbeFailureKind::Other);
        }
    };

    if response.status() == StatusCode::NOT_FOUND {
        return Err(ProbeFailureKind::NotFound);
    }
    if !response.status().is_success() && response.status() != StatusCode::PARTIAL_CONTENT {
        warn!("ffprobe fetch returned {} for {}", response.status(), sanitize_sensitive_info(url));
        return Err(ProbeFailureKind::Other);
    }

    let mut total_written: usize = 0;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                warn!("ffprobe fetch body failed for {}: {}", sanitize_sensitive_info(url), err);
                return Err(ProbeFailureKind::Other);
            }
        };

        let remaining = max_bytes.saturating_sub(total_written);
        let to_write = if chunk.len() <= remaining { chunk.len() } else { remaining };

        if to_write > 0 {
            match stdin.write_all(&chunk[..to_write]).await {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                    debug!("ffprobe closed stdin early for {}, stopping fetch", sanitize_sensitive_info(url));
                    return Ok(());
                }
                Err(err) => {
                    warn!("ffprobe stdin write failed for {}: {}", sanitize_sensitive_info(url), err);
                    return Err(ProbeFailureKind::Other);
                }
            }
            total_written += to_write;
        }

        if total_written >= max_bytes {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
async fn fetch_probe_bytes(
    client: &Client,
    url: &str,
    user_agent: Option<&str>,
    probe_size: u64,
) -> Result<Vec<u8>, ProbeFailureKind> {
    let max_bytes = if probe_size == 0 { usize::MAX } else { usize::try_from(probe_size).unwrap_or(usize::MAX) };
    let mut request = client.get(url);
    if let Some(ua) = user_agent {
        request = request.header(USER_AGENT, ua);
    }
    if probe_size > 0 {
        request = request.header(RANGE, format!("bytes=0-{}", probe_size.saturating_sub(1)));
    }

    let mut response = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            warn!("ffprobe fetch failed for {}: {}", sanitize_sensitive_info(url), err);
            return Err(ProbeFailureKind::Other);
        }
    };

    if response.status() == StatusCode::NOT_FOUND {
        return Err(ProbeFailureKind::NotFound);
    }
    if !response.status().is_success() && response.status() != StatusCode::PARTIAL_CONTENT {
        warn!("ffprobe fetch returned {} for {}", response.status(), sanitize_sensitive_info(url));
        return Err(ProbeFailureKind::Other);
    }

    let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
    while bytes.len() < max_bytes {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                warn!("ffprobe fetch body failed for {}: {}", sanitize_sensitive_info(url), err);
                return Err(ProbeFailureKind::Other);
            }
        };

        let remaining = max_bytes.saturating_sub(bytes.len());
        if chunk.len() <= remaining {
            bytes.extend_from_slice(&chunk);
        } else {
            bytes.extend_from_slice(&chunk[..remaining]);
            break;
        }
    }

    Ok(bytes)
}

#[cfg(test)]
async fn write_probe_bytes_to_stdin<W>(stdin: &mut W, probe_bytes: &[u8], url: &str) -> Result<(), ProbeFailureKind>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    match stdin.write_all(probe_bytes).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => {
            debug!("ffprobe closed stdin early for {}, continuing with child output", sanitize_sensitive_info(url));
            Ok(())
        }
        Err(err) => {
            warn!("ffprobe stdin write failed for {}: {}", sanitize_sensitive_info(url), err);
            Err(ProbeFailureKind::Other)
        }
    }
}

#[cfg(test)]
async fn run_ffprobe_with_stdin(mut child: tokio::process::Child, probe_bytes: &[u8], url: &str) -> ProbeUrlOutcome {
    let Some(mut stdin) = child.stdin.take() else {
        warn!("ffprobe stdin unavailable for {}", sanitize_sensitive_info(url));
        return ProbeUrlOutcome::Failed(ProbeFailureKind::Other);
    };

    if let Err(kind) = write_probe_bytes_to_stdin(&mut stdin, probe_bytes, url).await {
        return ProbeUrlOutcome::Failed(kind);
    }

    if let Err(err) = stdin.shutdown().await {
        if err.kind() != ErrorKind::BrokenPipe {
            debug!(
                "ffprobe stdin shutdown reported {} for {}, continuing with child output",
                err,
                sanitize_sensitive_info(url)
            );
        }
    }
    drop(stdin);

    match child.wait_with_output().await {
        Ok(output) => parse_ffprobe_output(url, &output),
        Err(err) => {
            warn!("ffprobe execution failed for {}: {}", sanitize_sensitive_info(url), err);
            ProbeUrlOutcome::Failed(ProbeFailureKind::Other)
        }
    }
}

fn build_ffprobe_proxy_url(proxy_cfg: &ProxyConfig) -> Result<String, ()> {
    let mut proxy_url = Url::parse(proxy_cfg.url.as_str()).map_err(|_| ())?;
    if let Some(username) = proxy_cfg.username.as_deref() {
        proxy_url.set_username(username)?;
        if let Some(password) = proxy_cfg.password.as_deref() {
            proxy_url.set_password(Some(password))?;
        }
    }
    Ok(proxy_url.to_string())
}

const PROXY_ENV_VARS: [&str; 6] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"];

// An unusable proxy config fails closed instead of falling back to ambient proxy env vars.
fn apply_proxy_to_ffprobe(command: &mut Command, proxy: ResolvedProxy<'_>) -> Result<(), ()> {
    match proxy {
        ResolvedProxy::Default => Ok(()),
        ResolvedProxy::Direct => {
            // Direct must not fail open to ambient proxy env vars.
            for key in PROXY_ENV_VARS {
                command.env_remove(key);
            }
            Ok(())
        }
        ResolvedProxy::Proxy(proxy_cfg) => {
            let proxy_url = build_ffprobe_proxy_url(proxy_cfg)?;

            // ffprobe is an external process and does not consume the app's reqwest proxy config.
            // Export proxy env vars explicitly so all probe requests honor the configured upstream proxy.
            for key in PROXY_ENV_VARS {
                command.env(key, proxy_url.as_str());
            }
            Ok(())
        }
    }
}

fn parse_ffprobe_output(url: &str, output: &Output) -> ProbeUrlOutcome {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        debug!("ffprobe failed for {}: {}", sanitize_sensitive_info(url), sanitize_sensitive_info(&stderr));
        if is_not_found_probe_error(&stderr) {
            return ProbeUrlOutcome::Failed(ProbeFailureKind::NotFound);
        }
        return ProbeUrlOutcome::Failed(ProbeFailureKind::Other);
    }

    if let Ok(json) = serde_json::from_slice::<Value>(&output.stdout) {
        parse_ffprobe_json_value(&json)
    } else {
        warn!("Failed to parse ffprobe json output for {}", sanitize_sensitive_info(url));
        ProbeUrlOutcome::Failed(ProbeFailureKind::Other)
    }
}

fn parse_ffprobe_json_value(json: &Value) -> ProbeUrlOutcome {
    if let Some(stream_list) = json.get("streams").and_then(Value::as_array) {
        let mut video_stream: Option<&Value> = None;
        let mut audio_stream: Option<&Value> = None;

        for stream in stream_list {
            let codec_type = stream.get("codec_type").and_then(Value::as_str);
            if video_stream.is_none()
                && (codec_type == Some("video")
                    || (codec_type.is_none() && (stream.get("width").is_some() || stream.get("height").is_some())))
                && !is_attached_pic(stream)
            {
                video_stream = Some(stream);
            } else if audio_stream.is_none()
                && (codec_type == Some("audio")
                    || (codec_type.is_none()
                        && (stream.get("channels").is_some() || stream.get("channel_layout").is_some())))
            {
                audio_stream = Some(stream);
            }
            if video_stream.is_some() && audio_stream.is_some() {
                break;
            }
        }

        if video_stream.is_some() || audio_stream.is_some() {
            let video_str = video_stream.map(Value::to_string);
            let audio_str = audio_stream.map(Value::to_string);
            let mq = MediaQuality::from_ffprobe_info(audio_str.as_deref(), video_str.as_deref());
            if let Some(quality) = mq {
                let stats = extract_probe_stream_stats(json, video_stream, audio_stream);
                return ProbeUrlOutcome::Success(quality, video_stream.cloned(), audio_stream.cloned(), stats);
            }
        }
    }

    ProbeUrlOutcome::Failed(ProbeFailureKind::Other)
}

/// Returns `true` when the stream is an embedded thumbnail / cover art
/// (e.g. PNG or MJPEG poster images inside MKV containers).
/// ffprobe reports these as `codec_type: "video"` but with
/// `disposition.attached_pic: 1`.
fn is_attached_pic(stream: &Value) -> bool {
    stream.get("disposition").and_then(|d| d.get("attached_pic")).and_then(Value::as_u64) == Some(1)
}

fn is_not_found_probe_error(stderr: &str) -> bool {
    let normalized = stderr.to_ascii_lowercase();
    ["http error 404", "404 not found", "http/1.1 404", "http/2 404", "server returned 404"]
        .iter()
        .any(|needle| normalized.contains(needle))
}

fn extract_probe_stream_stats(
    json: &Value,
    video_stream: Option<&Value>,
    audio_stream: Option<&Value>,
) -> ProbeStreamStats {
    let format = json.get("format");
    ProbeStreamStats {
        duration_secs: format
            .and_then(|value| parse_duration_secs(value.get("duration")))
            .or_else(|| parse_duration_secs(video_stream.and_then(|value| value.get("duration"))))
            .or_else(|| parse_duration_secs(audio_stream.and_then(|value| value.get("duration")))),
        bitrate: format.and_then(|value| parse_u32_field(value.get("bit_rate"))).or_else(|| {
            let video_bitrate = parse_u32_field(video_stream.and_then(|value| value.get("bit_rate")));
            let audio_bitrate = parse_u32_field(audio_stream.and_then(|value| value.get("bit_rate")));
            match (video_bitrate, audio_bitrate) {
                (Some(video), Some(audio)) => Some(video.saturating_add(audio)),
                (Some(bitrate), None) | (None, Some(bitrate)) => Some(bitrate),
                (None, None) => None,
            }
        }),
    }
}

fn parse_duration_secs(value: Option<&Value>) -> Option<u32> {
    let seconds = value.and_then(|value| match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    })?;

    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }

    let rounded = seconds.round();
    if !(1.0..=f64::from(u32::MAX)).contains(&rounded) {
        return None;
    }

    Some(rounded_duration_secs_to_u32(rounded))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn rounded_duration_secs_to_u32(rounded_seconds: f64) -> u32 { rounded_seconds as u32 }

fn parse_u32_field(value: Option<&Value>) -> Option<u32> {
    let raw = value.and_then(|value| match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    })?;

    u32::try_from(raw).ok().filter(|parsed| *parsed > 0)
}

/// Keeps only the last [`TRANSCODE_STDERR_CAP`] bytes of the tail.
fn append_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.len() >= TRANSCODE_STDERR_CAP {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - TRANSCODE_STDERR_CAP..]);
        return;
    }
    tail.extend_from_slice(chunk);
    if tail.len() > TRANSCODE_STDERR_CAP {
        let excess = tail.len() - TRANSCODE_STDERR_CAP;
        tail.drain(..excess);
    }
}

fn build_thumbnail_scale_filter(width: u32, height: u32) -> String {
    let w = if width < 1 { default_thumbnail_width() } else { width };
    let h = if height < 1 { default_thumbnail_height() } else { height };
    format!("scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h}")
}

fn build_image_scale_args(input_path: &str, output_path: &Path, size: u32) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-i".to_string(),
        input_path.to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        "-vf".to_string(),
        format!("scale={size}:{size}:force_original_aspect_ratio=decrease"),
        "-q:v".to_string(),
        "3".to_string(),
        output_path.to_string_lossy().into_owned(),
    ]
}

fn build_cover_art_args(input_path: &str, output_path: &Path) -> Vec<String> {
    vec![
        "-y".to_string(),
        "-i".to_string(),
        input_path.to_string(),
        "-an".to_string(),
        "-c:v".to_string(),
        "mjpeg".to_string(),
        "-q:v".to_string(),
        "2".to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        output_path.to_string_lossy().into_owned(),
    ]
}

fn build_thumbnail_args(input_path: &str, output_path: &Path, scale_filter: &str, seek_seconds: u32) -> Vec<String> {
    vec![
        "-ss".to_string(),
        seek_seconds.to_string(),
        "-i".to_string(),
        input_path.to_string(),
        "-frames:v".to_string(),
        "1".to_string(),
        "-vf".to_string(),
        scale_filter.to_string(),
        "-q:v".to_string(),
        "1".to_string(),
        "-y".to_string(),
        output_path.to_string_lossy().into_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        append_tail, build_cover_art_args, build_ffprobe_proxy_url, build_image_scale_args, build_thumbnail_args,
        build_thumbnail_scale_filter, ensure_probe_file_length, extract_probe_stream_stats, fetch_probe_bytes,
        format_ffmpeg_timeout_error, parse_content_range_total_length, run_ffprobe_with_stdin,
        seekable_probe_window_bytes, stage_seekable_probe_file, stream_probe_bytes_to_stdin,
        write_probe_bytes_to_stdin, FfmpegExecutor, ProbeFailureKind, ProbeParams, ProbeStreamStats, ProbeUrlOutcome,
        FFMPEG_TIMEOUT,
    };
    use crate::model::{ProxyConfig, ResolvedProxy};
    use serde_json::json;
    use shared::defaults::{default_thumbnail_height, default_thumbnail_width};
    use std::{
        io,
        path::Path,
        pin::Pin,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        task::{Context, Poll},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
        net::TcpListener,
        process::Command,
    };

    async fn start_test_http_server(
        status_line: &str,
        body: &'static [u8],
    ) -> std::io::Result<(String, Arc<Mutex<Vec<u8>>>, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let request_capture = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let request_capture_clone = Arc::clone(&request_capture);
        let accepted_clone = Arc::clone(&accepted);
        let content_length = body.len();
        let status_line = status_line.to_string();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    continue;
                };
                accepted_clone.fetch_add(1, Ordering::SeqCst);
                let request_capture = Arc::clone(&request_capture_clone);
                let status_line = status_line.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    if let Ok(read) = socket.read(&mut buf).await {
                        if read > 0 {
                            let mut guard = request_capture.lock().expect("request capture mutex poisoned");
                            guard.extend_from_slice(&buf[..read]);
                        }
                    }
                    let response_head =
                        format!("{status_line}\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n");
                    let _ = socket.write_all(response_head.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        Ok((format!("http://127.0.0.1:{}/probe.ts", addr.port()), request_capture, accepted, handle))
    }

    /// Answers `/start` with a redirect to `/final` and `/final` with `body`.
    async fn start_redirecting_http_server(
        body: &'static [u8],
    ) -> std::io::Result<(String, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let Ok(read) = socket.read(&mut buf).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                    let response = if request.starts_with("GET /start") {
                        "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    } else {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                    if !request.starts_with("GET /start") {
                        let _ = socket.write_all(body).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });
        Ok((format!("http://127.0.0.1:{}/start", addr.port()), handle))
    }

    async fn start_range_test_http_server(
        body: Arc<Vec<u8>>,
    ) -> std::io::Result<(String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let accepted = Arc::new(AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    continue;
                };
                accepted_clone.fetch_add(1, Ordering::SeqCst);
                let body = Arc::clone(&body);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0_u8; 4096];
                    loop {
                        match socket.read(&mut buf).await {
                            Ok(0) => break,
                            Ok(read) => {
                                request.extend_from_slice(&buf[..read]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => return,
                        }
                    }

                    let request_text = String::from_utf8_lossy(&request);
                    let range_header = request_text
                        .lines()
                        .find_map(|line| line.strip_prefix("Range: bytes="))
                        .or_else(|| request_text.lines().find_map(|line| line.strip_prefix("range: bytes=")));

                    let (status_line, content_range, payload) = if let Some(range_header) = range_header {
                        let (start, end) = range_header
                            .split_once('-')
                            .and_then(|(start, end)| Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?)))
                            .unwrap_or((0, body.len().saturating_sub(1)));
                        let bounded_end = end.min(body.len().saturating_sub(1));
                        let bounded_start = start.min(bounded_end);
                        (
                            "HTTP/1.1 206 Partial Content".to_string(),
                            Some(format!("Content-Range: bytes {}-{}/{}\r\n", bounded_start, bounded_end, body.len())),
                            body[bounded_start..=bounded_end].to_vec(),
                        )
                    } else {
                        ("HTTP/1.1 200 OK".to_string(), None, body.as_ref().clone())
                    };

                    let mut response_head = format!(
                        "{status_line}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n",
                        payload.len()
                    );
                    if let Some(content_range) = content_range {
                        response_head.push_str(&content_range);
                    }
                    response_head.push_str("\r\n");

                    let _ = socket.write_all(response_head.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        Ok((format!("http://127.0.0.1:{}/probe.mp4", addr.port()), accepted, handle))
    }

    fn spawn_stdin_test_child(script: &str) -> tokio::process::Child {
        Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("test child should spawn")
    }

    struct ErroringWriter;

    impl AsyncWrite for ErroringWriter {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &[u8]) -> Poll<Result<usize, io::Error>> {
            Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, "synthetic write failure")))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn build_ffprobe_proxy_url_injects_credentials() {
        let proxy_cfg = ProxyConfig {
            url: "http://proxy.local:8080".to_string(),
            username: Some("alice".to_string()),
            password: Some("secret".to_string()),
        };
        let resolved = build_ffprobe_proxy_url(&proxy_cfg).expect("proxy url should parse");
        assert!(resolved.contains("alice:secret@proxy.local:8080"));
    }

    #[test]
    fn build_ffprobe_proxy_url_keeps_existing_inline_credentials() {
        let proxy_cfg =
            ProxyConfig { url: "socks5://bob:pass@proxy.local:1080".to_string(), username: None, password: None };
        let resolved = build_ffprobe_proxy_url(&proxy_cfg).expect("proxy url should parse");
        assert!(resolved.contains("bob:pass@proxy.local:1080"));
    }

    #[test]
    fn build_ffprobe_proxy_url_rejects_unusable_credentials() {
        let proxy_cfg = ProxyConfig {
            url: "socks5:opaque".to_string(),
            username: Some("alice".to_string()),
            password: Some("secret".to_string()),
        };
        assert_eq!(build_ffprobe_proxy_url(&proxy_cfg), Err(()));
    }

    #[tokio::test]
    async fn probe_url_with_invalid_proxy_does_not_spawn_ffprobe() {
        let (url, _capture, accepted, server) =
            start_test_http_server("HTTP/1.1 200 OK", b"garbage-data").await.expect("test server");
        let proxy_cfg = ProxyConfig { url: "socks5://alice:secret@:1080".to_string(), username: None, password: None };
        let outcome = FfmpegExecutor::new()
            .probe_url(
                &ProbeParams {
                    url: &url,
                    user_agent: None,
                    analyze_duration: 1_000_000,
                    probe_size: 1024,
                    timeout_secs: 5,
                },
                ResolvedProxy::Proxy(&proxy_cfg),
            )
            .await;
        assert!(matches!(outcome, ProbeUrlOutcome::Failed(ProbeFailureKind::Other)));
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "unusable proxy config must not spawn ffprobe");
        server.abort();
    }

    #[test]
    fn build_thumbnail_scale_filter_formats_dimensions() {
        let filter = build_thumbnail_scale_filter(320, 180);
        assert_eq!(filter, "scale=320:180:force_original_aspect_ratio=increase,crop=320:180");
    }

    #[test]
    fn build_thumbnail_scale_filter_uses_defaults_for_zero_dimensions() {
        let filter = build_thumbnail_scale_filter(0, 0);
        let expected = build_thumbnail_scale_filter(default_thumbnail_width(), default_thumbnail_height());
        assert_eq!(filter, expected);
    }

    #[test]
    fn build_thumbnail_args_encodes_expected_ffmpeg_call() {
        let args = build_thumbnail_args("/tmp/in.mkv", Path::new("/tmp/thumb.jpg"), "scale=320:180", 180);
        assert_eq!(
            args,
            vec![
                "-ss",
                "180",
                "-i",
                "/tmp/in.mkv",
                "-frames:v",
                "1",
                "-vf",
                "scale=320:180",
                "-q:v",
                "1",
                "-y",
                "/tmp/thumb.jpg",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn build_image_scale_args_fits_the_box_as_jpeg() {
        let args = build_image_scale_args("/tmp/cover.png", Path::new("/tmp/out.jpg"), 200);
        assert_eq!(
            args,
            vec![
                "-y",
                "-i",
                "/tmp/cover.png",
                "-frames:v",
                "1",
                "-vf",
                "scale=200:200:force_original_aspect_ratio=decrease",
                "-q:v",
                "3",
                "/tmp/out.jpg",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn build_cover_art_args_encodes_attached_picture_as_jpeg_without_audio() {
        let args = build_cover_art_args("/tmp/song.mp3", Path::new("/tmp/cover.jpg"));
        assert_eq!(
            args,
            vec!["-y", "-i", "/tmp/song.mp3", "-an", "-c:v", "mjpeg", "-q:v", "2", "-frames:v", "1", "/tmp/cover.jpg"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn transcode_args_without_offset_streams_audio_only() {
        let args = FfmpegExecutor::transcode_args("/music/song.flac", "libmp3lame", "mp3", 320, 0.0);
        assert_eq!(
            args,
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                "/music/song.flac",
                "-map",
                "0:a:0",
                "-vn",
                "-sn",
                "-dn",
                "-c:a",
                "libmp3lame",
                "-b:a",
                "320k",
                "-f",
                "mp3",
                "pipe:1",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn transcode_args_with_offset_seeks_before_input() {
        let args = FfmpegExecutor::transcode_args("/music/song.flac", "libopus", "ogg", 128, 12.5);
        assert_eq!(
            args,
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                "12.5",
                "-i",
                "/music/song.flac",
                "-map",
                "0:a:0",
                "-vn",
                "-sn",
                "-dn",
                "-c:a",
                "libopus",
                "-b:a",
                "128k",
                "-f",
                "ogg",
                "pipe:1",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn transcode_args_whole_offset_has_no_fraction() {
        let args = FfmpegExecutor::transcode_args("/music/song.flac", "aac", "adts", 256, 30.0);
        assert_eq!(args[3], "-ss");
        assert_eq!(args[4], "30");
    }

    fn wav_fixture_pcm() -> Vec<u8> {
        // 8000 mono samples at 16 bit. Each sample value equals its
        // index, so every position reads unlike every other one.
        let mut data = Vec::with_capacity(16_000);
        for index in 0..8000u32 {
            let sample = i16::try_from(index).expect("fixture sample fits i16");
            data.extend_from_slice(&sample.to_le_bytes());
        }
        data
    }

    fn wav_fixture_bytes() -> Vec<u8> {
        let sample_rate = 8000u32;
        let data = wav_fixture_pcm();
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&u32::try_from(36 + data.len()).expect("fixture wav fits u32").to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        #[allow(clippy::cast_possible_truncation)]
        let data_len = data.len() as u32;
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(&data);
        wav
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stdin_transcode_reads_the_open_handle_after_the_path_is_replaced() {
        if !FfmpegExecutor::new().check_ffmpeg_availability().await {
            return;
        }
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("song.wav");
        std::fs::write(&path, wav_fixture_bytes()).expect("wav writes");
        let handle = std::fs::File::open(&path).expect("handle opens");
        // Replace the pathname with a fifo: an open by pathname
        // would block or fail, the checked handle still reads the
        // song it was opened from.
        std::fs::remove_file(&path).expect("remove song");
        let fifo_text = std::ffi::CString::new(path.to_string_lossy().as_bytes()).expect("fifo path");
        assert_eq!(unsafe { libc::mkfifo(fifo_text.as_ptr(), 0o644) }, 0, "fifo creation succeeds");
        // Raw PCM needs no optional encoder. The fixture holds
        // 8000 mono samples at 16 bit with a distinct value per
        // position, so offset 0 must reproduce the full fixture and
        // offset 0.25 (sample 2000) the bytes from there on.
        let pcm = wav_fixture_pcm();
        for (offset, expected) in [(0.0, &pcm[..]), (0.25, &pcm[4000..])] {
            let cloned = handle.try_clone().expect("handle clones");
            let mut process = FfmpegExecutor::new()
                .spawn_transcode_stdin(cloned, "pcm_s16le", "s16le", 64, offset)
                .expect("stdin transcode spawns");
            let mut output = Vec::new();
            let outcome =
                tokio::time::timeout(std::time::Duration::from_secs(10), process.stdout.read_to_end(&mut output)).await;
            assert!(outcome.is_ok(), "transcode output finishes without opening the fifo");
            outcome.expect("read completes").expect("transcode output reads");
            let status = tokio::time::timeout(std::time::Duration::from_secs(10), process.child.wait()).await;
            assert!(status.is_ok(), "transcode process finishes");
            assert!(status.expect("wait completes").expect("wait status").success(), "transcode succeeds");
            assert_eq!(output.len() % 2, 0, "pcm output holds whole 16-bit samples at offset {offset}");
            assert_eq!(output.as_slice(), expected, "output samples start at the offset {offset} position");
        }
    }

    #[test]
    fn append_tail_keeps_only_the_last_cap_bytes() {
        let mut tail = Vec::new();
        append_tail(&mut tail, b"hello");
        assert_eq!(tail, b"hello");
        append_tail(&mut tail, &vec![b'x'; super::TRANSCODE_STDERR_CAP]);
        assert_eq!(tail.len(), super::TRANSCODE_STDERR_CAP);
        assert!(tail.iter().all(|byte| *byte == b'x'));
        append_tail(&mut tail, b"end");
        assert_eq!(tail.len(), super::TRANSCODE_STDERR_CAP);
        assert_eq!(&tail[tail.len() - 3..], b"end");
    }

    #[test]
    fn format_ffmpeg_timeout_error_includes_binary_timeout_and_args() {
        let msg = format_ffmpeg_timeout_error(
            &["-ss".to_string(), "180".to_string(), "-i".to_string(), "/tmp/in.mkv".to_string()],
            std::time::Duration::from_secs(7),
        );
        assert!(msg.contains("ffmpeg"));
        assert!(msg.contains("after 7s"));
        assert!(!msg.contains(&format!("after {}s", FFMPEG_TIMEOUT.as_secs())));
        assert!(msg.contains("-ss 180 -i /tmp/in.mkv"));
    }

    #[test]
    fn is_not_found_probe_error_only_matches_http_404_markers() {
        assert!(super::is_not_found_probe_error("HTTP error 404 Not Found"));
        assert!(super::is_not_found_probe_error("Server returned 404 Not Found"));
        assert!(super::is_not_found_probe_error("HTTP/1.1 404 Not Found"));
        assert!(!super::is_not_found_probe_error("host not found"));
        assert!(!super::is_not_found_probe_error("file not found"));
        assert!(!super::is_not_found_probe_error("protocol handler not found"));
    }

    #[cfg(unix)]
    #[test]
    fn parse_ffprobe_output_classifies_not_found_stderr() {
        use std::{os::unix::process::ExitStatusExt, process::ExitStatus};
        let not_found = std::process::Output {
            status: ExitStatus::from_raw(256),
            stdout: Vec::new(),
            stderr: b"HTTP error 404 Not Found".to_vec(),
        };
        let outcome = super::parse_ffprobe_output("http://provider.example/missing.mp3", &not_found);
        assert!(matches!(outcome, ProbeUrlOutcome::Failed(ProbeFailureKind::NotFound)));

        let other = std::process::Output {
            status: ExitStatus::from_raw(256),
            stdout: Vec::new(),
            stderr: b"Connection refused".to_vec(),
        };
        let outcome = super::parse_ffprobe_output("http://provider.example/broken.mp3", &other);
        assert!(matches!(outcome, ProbeUrlOutcome::Failed(ProbeFailureKind::Other)));
    }

    #[test]
    fn probe_support_rejects_hls_manifest_urls() {
        assert!(!super::is_supported_probe_url("http://provider.example/live/master.m3u8"));
        assert!(!super::is_supported_probe_url("http://provider.example/live/master.m3u8?token=abc"));
        assert!(super::is_supported_probe_url("http://provider.example/live/stream.ts"));
        assert!(super::is_supported_probe_url("file:///var/media/movie.mkv"));
    }

    #[test]
    fn extract_probe_stream_stats_prefers_format_section() {
        let payload = json!({
            "format": {
                "duration": "1541.4",
                "bit_rate": "3100000"
            },
        });
        let video = json!({ "bit_rate": "2500000" });
        let audio = json!({ "bit_rate": "192000" });

        assert_eq!(
            extract_probe_stream_stats(&payload, Some(&video), Some(&audio)),
            ProbeStreamStats { duration_secs: Some(1541), bitrate: Some(3_100_000) }
        );
    }

    #[test]
    fn extract_probe_stream_stats_falls_back_to_stream_values() {
        let payload = json!({});
        let video = json!({
            "duration": "120.0",
            "bit_rate": "1500"
        });

        assert_eq!(
            extract_probe_stream_stats(&payload, Some(&video), None),
            ProbeStreamStats { duration_secs: Some(120), bitrate: Some(1500) }
        );
    }

    #[test]
    fn extract_probe_stream_stats_sums_video_and_audio_bitrates() {
        let payload = json!({});
        let video = json!({ "bit_rate": "2500000" });
        let audio = json!({ "bit_rate": 192_000 });

        assert_eq!(extract_probe_stream_stats(&payload, Some(&video), Some(&audio)).bitrate, Some(2_692_000));
    }

    #[test]
    fn extract_probe_stream_stats_saturates_combined_stream_bitrate() {
        let payload = json!({});
        let video = json!({ "bit_rate": u32::MAX });
        let audio = json!({ "bit_rate": 1 });

        assert_eq!(extract_probe_stream_stats(&payload, Some(&video), Some(&audio)).bitrate, Some(u32::MAX));
    }

    #[test]
    fn seekable_probe_window_bytes_respects_probe_size_cap() {
        assert_eq!(seekable_probe_window_bytes(0), 32 * 1024 * 1024);
        assert_eq!(seekable_probe_window_bytes(1), 1);
        assert_eq!(seekable_probe_window_bytes(64 * 1024 * 1024), 32 * 1024 * 1024);
    }

    #[tokio::test]
    async fn ensure_probe_file_length_preserves_remote_logical_length() {
        let tempdir = tempfile::tempdir().expect("tempdir should succeed");
        let temp_path = tempdir.path().join("probe.bin");
        let remote_logical_length = 10 * 1024 * 1024;

        ensure_probe_file_length(&temp_path, Some(remote_logical_length)).await.expect("file length should be set");

        let metadata = tokio::fs::metadata(&temp_path).await.expect("probe file metadata should be readable");
        assert_eq!(metadata.len(), remote_logical_length);
    }

    #[test]
    fn parse_content_range_total_length_extracts_total() {
        assert_eq!(parse_content_range_total_length("bytes 10-20/999"), Some(999));
        assert_eq!(parse_content_range_total_length("bytes 0-1/*"), None);
    }

    #[tokio::test]
    async fn fetch_probe_bytes_caps_response_and_sets_headers() {
        let (url, request_capture, accepted, handle) =
            match start_test_http_server("HTTP/1.1 200 OK", b"abcdefghij").await {
                Ok(server) => server,
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    eprintln!("skipping fetch_probe_bytes_caps_response_and_sets_headers: {err}");
                    return;
                }
                Err(err) => panic!("failed to start test http server: {err}"),
            };

        let client = reqwest::Client::builder().no_proxy().build().expect("http client should build");
        let bytes = fetch_probe_bytes(&client, &url, Some("test-agent/1.0"), 5).await.expect("fetch should succeed");

        assert_eq!(bytes, b"abcde");
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        let request_text = String::from_utf8_lossy(&request_capture.lock().expect("request capture mutex poisoned"))
            .to_ascii_lowercase();
        assert!(request_text.contains("range: bytes=0-4"));
        assert!(request_text.contains("user-agent: test-agent/1.0"));

        handle.abort();
    }

    #[tokio::test]
    async fn fetch_probe_bytes_maps_404_to_not_found() {
        let (url, _request_capture, _accepted, handle) =
            match start_test_http_server("HTTP/1.1 404 Not Found", b"missing").await {
                Ok(server) => server,
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                    eprintln!("skipping fetch_probe_bytes_maps_404_to_not_found: {err}");
                    return;
                }
                Err(err) => panic!("failed to start test http server: {err}"),
            };

        let client = reqwest::Client::builder().no_proxy().build().expect("http client should build");
        let result = fetch_probe_bytes(&client, &url, None, 16).await;

        assert!(matches!(result, Err(ProbeFailureKind::NotFound)));

        handle.abort();
    }

    #[tokio::test]
    async fn probe_fetchers_follow_redirects_with_a_client_that_does_not() {
        let (url, handle) = match start_redirecting_http_server(b"abcdefghij").await {
            Ok(server) => server,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(err) => panic!("failed to start test http server: {err}"),
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client should build");

        let mut piped = Vec::new();
        stream_probe_bytes_to_stdin(&mut piped, &client, &url, None, 0, 1024)
            .await
            .expect("stream probe should follow");
        assert_eq!(piped, b"abcdefghij");

        let tempdir = tempfile::tempdir().expect("tempdir should succeed");
        let temp_path = tempdir.path().join("probe.bin");
        let stage = stage_seekable_probe_file(&client, &url, None, 5, &temp_path).await.expect("staging should follow");
        assert_eq!(stage.head_bytes, 5);
        assert_eq!(tokio::fs::read(&temp_path).await.expect("probe file")[..5], *b"abcde");

        handle.abort();
    }

    #[tokio::test]
    async fn stage_seekable_probe_file_writes_head_and_tail_segments() {
        let body = Arc::new(b"abcdefghijklmnopqrstuvwxyz".to_vec());
        let (url, accepted, handle) =
            start_range_test_http_server(Arc::clone(&body)).await.expect("range server should start");
        let tempdir = tempfile::tempdir().expect("tempdir should succeed");
        let temp_path = tempdir.path().join("probe.bin");
        let client = reqwest::Client::builder().no_proxy().build().expect("http client should build");

        let stage = stage_seekable_probe_file(&client, &url, Some("test-agent/1.0"), 5, &temp_path)
            .await
            .expect("seekable staging should succeed");

        assert_eq!(stage.content_length, Some(26));
        assert_eq!(stage.head_bytes, 5);
        assert_eq!(stage.tail_start, Some(21));
        assert!(!stage.fully_materialized);
        assert_eq!(accepted.load(Ordering::SeqCst), 2);

        let staged = tokio::fs::read(&temp_path).await.expect("staged file should be readable");
        assert_eq!(staged.len(), 26);
        assert_eq!(&staged[..5], b"abcde");
        assert_eq!(&staged[5..21], &[0; 16]);
        assert_eq!(&staged[21..], b"vwxyz");

        handle.abort();
    }

    #[tokio::test]
    async fn stage_seekable_probe_file_with_zero_probe_size_uses_bounded_default_window() {
        let body = Arc::new(b"abcdefghijklmnopqrstuvwxyz".to_vec());
        let (url, accepted, handle) =
            start_range_test_http_server(Arc::clone(&body)).await.expect("range server should start");
        let tempdir = tempfile::tempdir().expect("tempdir should succeed");
        let temp_path = tempdir.path().join("probe.bin");
        let client = reqwest::Client::builder().no_proxy().build().expect("http client should build");

        let stage = stage_seekable_probe_file(&client, &url, Some("test-agent/1.0"), 0, &temp_path)
            .await
            .expect("seekable staging should succeed");

        assert_eq!(stage.content_length, Some(26));
        assert_eq!(stage.head_bytes, 26);
        assert_eq!(stage.tail_start, None);
        assert!(stage.fully_materialized);
        assert_eq!(accepted.load(Ordering::SeqCst), 1);

        let staged = tokio::fs::read(&temp_path).await.expect("staged file should be readable");
        assert_eq!(staged, *body);

        handle.abort();
    }

    #[tokio::test]
    async fn run_ffprobe_with_stdin_tolerates_early_child_exit_on_success() {
        let child = spawn_stdin_test_child(
            "dd bs=1 count=1 of=/dev/null 2>/dev/null; \
             printf '%s' '{\"streams\":[{\"codec_type\":\"video\",\"codec_name\":\"h264\",\"width\":1920,\"height\":1080},{\"codec_type\":\"audio\",\"codec_name\":\"aac\",\"channels\":2}],\"format\":{\"duration\":\"10\",\"bit_rate\":\"1000\"}}'",
        );
        let probe_bytes = vec![b'x'; 1024 * 1024];

        let outcome = run_ffprobe_with_stdin(child, &probe_bytes, "https://example.com/live.ts").await;

        assert!(matches!(outcome, ProbeUrlOutcome::Success(..)));
    }

    #[tokio::test]
    async fn run_ffprobe_with_stdin_uses_child_failure_after_early_close() {
        let child = spawn_stdin_test_child(
            "dd bs=1 count=1 of=/dev/null 2>/dev/null; \
             printf '%s' 'Invalid data found when processing input' >&2; \
             exit 1",
        );
        let probe_bytes = vec![b'x'; 1024 * 1024];

        let outcome = run_ffprobe_with_stdin(child, &probe_bytes, "https://example.com/live.ts").await;

        assert!(matches!(outcome, ProbeUrlOutcome::Failed(ProbeFailureKind::Other)));
    }

    #[tokio::test]
    async fn write_probe_bytes_to_stdin_keeps_non_broken_pipe_failures_fatal() {
        let mut writer = ErroringWriter;
        let result = write_probe_bytes_to_stdin(&mut writer, b"abcdef", "https://example.com/live.ts").await;

        assert!(matches!(result, Err(ProbeFailureKind::Other)));
    }

    #[test]
    fn direct_proxy_removes_env_proxy_vars_from_ffprobe() {
        let config = crate::model::Config {
            proxy: Some(ProxyConfig {
                url: "http://global-proxy.local:8080".to_string(),
                username: None,
                password: None,
            }),
            ..crate::model::Config::default()
        };
        let resolved = config.resolve_proxy(&crate::model::ProxySelection::Direct).expect("direct proxy");
        let mut command = Command::new("ffprobe");
        super::apply_proxy_to_ffprobe(&mut command, resolved).expect("direct proxy applies");

        let envs: Vec<(String, Option<String>)> = command
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|val| val.to_string_lossy().into_owned())))
            .collect();
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
            assert!(
                envs.iter().any(|(k, v)| k == key && v.is_none()),
                "Direct must explicitly env_remove {key}, got envs={envs:?}"
            );
        }
    }

    #[tokio::test]
    async fn capped_cover_read_rejects_oversize_output() {
        let dir = tempfile::tempdir().expect("temp dir");
        let big = dir.path().join("big.jpg");
        let file = std::fs::File::create(&big).expect("big cover writes");
        file.set_len(super::MAX_COVER_ART_BYTES + 1).expect("sparse cover sized");
        drop(file);
        assert!(super::read_capped(&big, super::MAX_COVER_ART_BYTES).await.is_err());
        let small = dir.path().join("small.jpg");
        std::fs::write(&small, b"cover-bytes").expect("small cover writes");
        let bytes = super::read_capped(&small, super::MAX_COVER_ART_BYTES).await.expect("small cover reads");
        assert_eq!(bytes, b"cover-bytes");
    }
}
