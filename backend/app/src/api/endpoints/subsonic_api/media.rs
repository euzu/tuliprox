//! Media retrieval endpoints: stream, download and cover art.
//!
//! Stream and download resolve the track id through the index only,
//! verify the file sits inside an enabled scan directory, then hand
//! the file to the shared local-file streaming path, so Range
//! handling, throttling and connection accounting match the library
//! endpoints. A stream that asks for another format or a lower bit
//! rate runs through ffmpeg instead; the response body owns the
//! ffmpeg child, the connection slot and the transcode permit, so a
//! disconnect releases all three. Cover art serves a folder image or
//! the extracted thumbnail, scaled on demand into a bounded disk
//! cache.

use super::{
    auth::SubsonicUser,
    response::{SubsonicError, SubsonicResult},
    SubsonicRequest,
};
use crate::{
    api::{
        api_utils::{
            activate_local_file_stream, admit_local_file_connection, apply_stream_throttle, create_session_fingerprint,
            is_library_path_allowed, local_stream_response, mark_response_as_uncompressed,
            resolve_playback_request_admission, AllowedLibraryRoot, EvictionReentryGuard, PlaybackRequestClass,
        },
        model::{AppState, BoxedProviderStream, ConnectionKind, StreamError, TranscodePermit},
    },
    auth::Fingerprint,
    library::{resolve_metadata_storage_path, MetadataStorage},
    model::ConfigInput,
};
use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures::StreamExt;
use log::warn;
use shared::{
    model::{InputType, PlaylistItemType, StreamChannel, UserConnectionPermission},
    utils::sanitize_sensitive_info,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::io::AsyncReadExt;
use tuliprox_core::utils::ffmpeg::{FfmpegExecutor, TranscodeChild};
use tuliprox_library::library::music_index::{MusicCover, MusicIndex, MusicTrack};

/// Stream request parameters that steer the serving decision.
pub struct StreamRequestParams {
    pub max_bit_rate: Option<i64>,
    pub format: Option<String>,
    pub time_offset: Option<f64>,
    pub estimate_content_length: bool,
}

/// Target shape of one transcoded stream.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscodePlan {
    pub codec: &'static str,
    pub container: &'static str,
    pub content_type: &'static str,
    pub bit_rate_kbps: u32,
    pub time_offset_secs: f64,
    pub estimate_content_length: bool,
}

/// How one stream request is served. Raw serves the file as stored.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamPlan {
    Raw,
    Transcode(TranscodePlan),
}

struct TranscodeTarget {
    codec: &'static str,
    container: &'static str,
    content_type: &'static str,
    default_bit_rate_kbps: u32,
}

fn transcode_target(format: &str) -> TranscodeTarget {
    match format {
        "opus" | "ogg" => TranscodeTarget {
            codec: "libopus",
            container: "ogg",
            content_type: "audio/ogg",
            default_bit_rate_kbps: 192,
        },
        "aac" | "m4a" => {
            TranscodeTarget { codec: "aac", container: "adts", content_type: "audio/aac", default_bit_rate_kbps: 256 }
        }
        _ => TranscodeTarget {
            codec: "libmp3lame",
            container: "mp3",
            content_type: "audio/mpeg",
            default_bit_rate_kbps: 320,
        },
    }
}

fn bit_rate_fits(track: &MusicTrack, params: &StreamRequestParams) -> bool {
    let Some(max) = params.max_bit_rate.filter(|value| *value > 0) else { return true };
    let Some(track_bit_rate) = track.bit_rate_kbps else { return true };
    u32::try_from(max).unwrap_or(u32::MAX) >= track_bit_rate
}

fn transcode_plan(params: &StreamRequestParams, format: &str) -> TranscodePlan {
    let target = transcode_target(format);
    let bit_rate_kbps = match params.max_bit_rate.filter(|value| *value > 0) {
        Some(max) => u32::try_from(max).unwrap_or(u32::MAX).min(target.default_bit_rate_kbps).max(32),
        None => target.default_bit_rate_kbps,
    };
    TranscodePlan {
        codec: target.codec,
        container: target.container,
        content_type: target.content_type,
        bit_rate_kbps,
        time_offset_secs: params.time_offset.filter(|value| value.is_finite()).map_or(0.0, |value| value.max(0.0)),
        estimate_content_length: params.estimate_content_length,
    }
}

/// The single decision point for stream serving. Raw wins when the
/// client asks for the stored format (or raw) inside its bit rate
/// limit; anything else transcodes, unless transcoding is off. The
/// caller injects the cached ffmpeg availability, so a plan decision
/// never spawns a probe.
pub fn stream_plan(track: &MusicTrack, params: &StreamRequestParams, transcoding_enabled: bool) -> StreamPlan {
    stream_plan_with_availability(track, params, transcoding_enabled, true)
}

/// [`stream_plan`] with the ffmpeg availability injected by the caller.
/// Without ffmpeg every transcode decision falls back to raw.
pub fn stream_plan_with_availability(
    track: &MusicTrack,
    params: &StreamRequestParams,
    transcoding_enabled: bool,
    ffmpeg_available: bool,
) -> StreamPlan {
    if !transcoding_enabled || !ffmpeg_available {
        return StreamPlan::Raw;
    }
    let format =
        params.format.as_deref().map(|value| value.trim().to_ascii_lowercase()).filter(|value| !value.is_empty());
    let Some(format) = format else {
        return if bit_rate_fits(track, params) {
            StreamPlan::Raw
        } else {
            StreamPlan::Transcode(transcode_plan(params, "mp3"))
        };
    };
    if format == "raw" {
        return StreamPlan::Raw;
    }
    if format == track.suffix.to_ascii_lowercase() && bit_rate_fits(track, params) {
        return StreamPlan::Raw;
    }
    StreamPlan::Transcode(transcode_plan(params, &format))
}

/// Estimated transcoded size from the remaining duration at the
/// target bit rate. None when the track has no duration left.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn estimated_content_length(duration_secs: Option<u32>, bit_rate_kbps: u32, time_offset_secs: f64) -> Option<u64> {
    let duration = f64::from(duration_secs?);
    let remaining = (duration - time_offset_secs.max(0.0)).max(0.0);
    if remaining <= 0.0 || bit_rate_kbps == 0 {
        return None;
    }
    Some((remaining * f64::from(bit_rate_kbps) * 1000.0 / 8.0) as u64)
}

pub async fn stream(req: SubsonicRequest) -> SubsonicResult<Response> { stream_file(req, false).await }

pub async fn download(req: SubsonicRequest) -> SubsonicResult<Response> { stream_file(req, true).await }

async fn stream_file(req: SubsonicRequest, download: bool) -> SubsonicResult<Response> {
    let id = req.params.get("id").ok_or_else(|| SubsonicError::missing_parameter("id"))?;
    let track = req.index.track(id).ok_or_else(SubsonicError::not_found)?.clone();
    let checked_path = checked_track_path(&req.state, &track.path).await.ok_or_else(SubsonicError::not_found)?;
    let Some(user) = req.user.clone() else { return Err(SubsonicError::not_authorized()) };
    if download {
        return Ok(serve_track_file(&req, &track, &user, true).await);
    }
    let transcoding_enabled =
        req.state.app_config.config.load().subsonic.as_ref().is_some_and(|config| config.transcoding);
    match stream_plan(&track, &stream_params(&req), transcoding_enabled) {
        StreamPlan::Raw => Ok(serve_track_file(&req, &track, &user, false).await),
        StreamPlan::Transcode(_) => {
            // The availability probe is cached by the media tool
            // capabilities, so only the first transcode request of the
            // process runs ffmpeg -version.
            let available = req.state.app_config.is_ffmpeg_available().await;
            match stream_plan_with_availability(&track, &stream_params(&req), transcoding_enabled, available) {
                StreamPlan::Transcode(plan) => Ok(serve_transcoded(&req, &track, &user, &plan, &checked_path).await),
                StreamPlan::Raw => Ok(serve_track_file(&req, &track, &user, false).await),
            }
        }
    }
}

fn stream_params(req: &SubsonicRequest) -> StreamRequestParams {
    StreamRequestParams {
        max_bit_rate: req.params.get_i64("maxBitRate"),
        format: req.params.get("format").map(str::to_string),
        time_offset: req.params.get("timeOffset").and_then(|value| value.parse().ok()),
        estimate_content_length: req
            .params
            .get("estimateContentLength")
            .is_some_and(|value| value.eq_ignore_ascii_case("true")),
    }
}

/// Playback session token of one track stream. The raw and the
/// transcoded paths share it, so both take the same transition guard.
fn track_session_token(fingerprint: &Fingerprint, username: &str, track: &MusicTrack) -> String {
    create_session_fingerprint(fingerprint, username, track_virtual_id(track), false)
}

/// Takes the playback transition guard for one session. Admission and
/// activation of one session must not interleave with another request
/// of that session, so callers hold the guard across both steps.
async fn acquire_track_transition(
    state: &Arc<AppState>,
    username: &str,
    token: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    state.active_users.acquire_playback_transition(username, token).await
}

/// Admission values and channel identity shared by the raw and the
/// transcoded serving paths. The playback admission runs first,
/// exactly like a library stream, so the user connection limit
/// decides before any byte is sent.
struct TrackStreamSetup {
    token: String,
    request_class: PlaybackRequestClass,
    permission: UserConnectionPermission,
    kind: ConnectionKind,
    channel: StreamChannel,
    item_type: PlaylistItemType,
    input: ConfigInput,
}

async fn track_stream_setup(
    req: &SubsonicRequest,
    track: &MusicTrack,
    user: &SubsonicUser,
) -> Result<TrackStreamSetup, Box<Response>> {
    let credentials = &user.credentials;
    let virtual_id = track_virtual_id(track);
    let token = track_session_token(&req.fingerprint, &user.username, track);
    let user_session = req.state.active_users.get_and_update_user_session(&user.username, &token).await;
    let (admission, _grace_mode, request_class) = resolve_playback_request_admission(
        &req.state.admission_ctx(),
        credentials,
        &req.fingerprint,
        user_session.as_ref(),
        &token,
        false,
        EvictionReentryGuard::Session(&token),
        false,
        false,
    )
    .await;
    if admission.is_reentry_suppressed() {
        return Err(Box::new(super::response::respond(&req.params, Err(SubsonicError::not_authorized()))));
    }
    let item_type = PlaylistItemType::LocalVideo;
    let channel = StreamChannel {
        target_id: user.target.id,
        virtual_id,
        provider_id: 0,
        input_name: Arc::from("library"),
        item_type,
        cluster: item_type.cluster(),
        group: Arc::from(""),
        title: Arc::from(track.title.as_ref()),
        url: Arc::from(format!("file://{}", track.path)),
        ..StreamChannel::default()
    };
    let input = ConfigInput { name: Arc::from("library"), input_type: InputType::Library, ..ConfigInput::default() };
    Ok(TrackStreamSetup {
        token,
        request_class,
        permission: admission.permission(),
        kind: admission.kind().unwrap_or(ConnectionKind::Normal),
        channel,
        item_type,
        input,
    })
}

/// Serves one track file through the shared local-file path. The
/// returned body owns the registration; dropping it releases the slot.
async fn serve_track_file(req: &SubsonicRequest, track: &MusicTrack, user: &SubsonicUser, download: bool) -> Response {
    let credentials = &user.credentials;
    let setup = match track_stream_setup(req, track, user).await {
        Ok(setup) => setup,
        Err(response) => return *response,
    };
    let TrackStreamSetup { token, request_class, permission, kind, channel, input, .. } = setup;
    let mut response = local_stream_response(
        &req.fingerprint,
        &req.state,
        channel,
        &req.headers,
        &input,
        &user.target,
        credentials,
        permission,
        kind,
        Some(&token),
        Some(request_class),
        true,
    )
    .await
    .into_response();
    if matches!(response.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
        if !track.content_type.is_empty() {
            if let Ok(value) = HeaderValue::from_str(&track.content_type) {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
        }
        if download {
            if let Ok(value) = HeaderValue::from_str(&content_disposition(&track.path)) {
                response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
            }
        }
    }
    response
}

/// How long a transcode request waits for a free permit before the
/// busy answer. Most transcodes that free a slot do so within it.
const TRANSCODE_WAIT: Duration = Duration::from_secs(5);

/// State owned by the transcoded body stream. Dropping the state
/// drops the child (which kills ffmpeg) and the permit together.
struct TranscodeStreamState {
    child: Option<tokio::process::Child>,
    stdout: tokio::process::ChildStdout,
    _permit: TranscodePermit,
    stderr_tail: Arc<std::sync::Mutex<Vec<u8>>>,
    buffer: Vec<u8>,
    finished: bool,
}

impl TranscodeStreamState {
    /// Logs the last stderr lines when ffmpeg exits non-zero. A child
    /// that still runs at end of output hands the wait to a task, so
    /// the log line still lands after the stream has ended.
    fn log_exit(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let tail = Arc::clone(&self.stderr_tail);
        match child.try_wait() {
            Ok(Some(status)) => log_transcode_exit(status, &tail),
            Ok(None) => {
                tokio::spawn(async move {
                    if let Ok(status) = child.wait().await {
                        log_transcode_exit(status, &tail);
                    }
                });
            }
            Err(_) => {}
        }
    }
}

fn log_transcode_exit(status: std::process::ExitStatus, tail: &Arc<std::sync::Mutex<Vec<u8>>>) {
    if status.success() {
        return;
    }
    let text = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let lossy = String::from_utf8_lossy(&text);
    let joined = lossy.lines().rev().take(3).collect::<Vec<_>>();
    let joined = joined.into_iter().rev().collect::<Vec<_>>().join(" | ");
    warn!("subsonic ffmpeg transcode exited with {status}: {}", sanitize_sensitive_info(&joined));
}

/// Body stream over ffmpeg stdout. Reading ends at EOF; a read error
/// surfaces once as a stream error and then ends the body.
fn transcode_body_stream(process: TranscodeChild, permit: TranscodePermit) -> BoxedProviderStream {
    let state = TranscodeStreamState {
        child: Some(process.child),
        stdout: process.stdout,
        _permit: permit,
        stderr_tail: process.stderr_tail,
        buffer: vec![0u8; 32 * 1024],
        finished: false,
    };
    futures::stream::unfold(state, |mut state| async move {
        if state.finished {
            return None;
        }
        match state.stdout.read(&mut state.buffer).await {
            Ok(0) => {
                state.finished = true;
                state.log_exit();
                None
            }
            Ok(count) => Some((Ok(Bytes::copy_from_slice(&state.buffer[..count])), state)),
            Err(err) => {
                state.finished = true;
                state.log_exit();
                Some((Err(StreamError::Stream(err.to_string())), state))
            }
        }
    })
    .boxed()
}

/// Busy answer for a saturated transcode gate. A plain 503 with
/// Retry-After beats the Subsonic error envelope here: stream
/// responses are binary, and clients retry a 503 after the hint
/// instead of showing a generic protocol error.
fn transcode_busy_response() -> Response {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::RETRY_AFTER, "5")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Serves one track through ffmpeg. The transition guard is held
/// across admission and activation, like the local-file path, so two
/// requests of one session cannot interleave. Order matters for
/// cleanup: the permit comes before admission, then the child. Every
/// early return drops the locals taken so far, and the activated
/// stream owns the permit and the child from then on. A Range header
/// never applies; the whole transcoded body streams from the start.
/// ffmpeg reads the canonical path from the root check, never the
/// unchecked index path.
async fn serve_transcoded(
    req: &SubsonicRequest,
    track: &MusicTrack,
    user: &SubsonicUser,
    plan: &TranscodePlan,
    source_path: &Path,
) -> Response {
    let credentials = &user.credentials;
    let token = track_session_token(&req.fingerprint, &user.username, track);
    let _transition_guard = acquire_track_transition(&req.state, &user.username, &token).await;
    let max_transcodes = req.state.app_config.config.load().subsonic.as_ref().map_or(4, |config| config.max_transcodes);
    // Config validation demands at least 1; the clamp only guards a
    // config that reached this path without validation.
    let limit = usize::from(max_transcodes.max(1));
    let Some(permit) = req.state.subsonic_transcodes.acquire(limit, TRANSCODE_WAIT).await else {
        return transcode_busy_response();
    };
    let setup = match track_stream_setup(req, track, user).await {
        Ok(setup) => setup,
        Err(response) => return *response,
    };
    let permission = match admit_local_file_connection(
        &req.fingerprint,
        &req.state,
        &setup.channel,
        &req.headers,
        &setup.input,
        credentials,
        setup.permission,
        Some(&setup.token),
    )
    .await
    {
        Ok(permission) => permission,
        Err(response) => return *response,
    };
    let input_path = source_path.to_string_lossy().into_owned();
    let process = match FfmpegExecutor::new().spawn_transcode(
        &input_path,
        plan.codec,
        plan.container,
        plan.bit_rate_kbps,
        plan.time_offset_secs,
    ) {
        Ok(process) => process,
        Err(err) => {
            warn!("subsonic ffmpeg transcode spawn failed: {err}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let stream = transcode_body_stream(process, permit);
    let stream = apply_stream_throttle(&req.state, setup.item_type, stream);
    let stream = match activate_local_file_stream(
        &req.state,
        &req.fingerprint,
        &setup.channel,
        &req.headers,
        &setup.input,
        credentials,
        permission,
        setup.kind,
        Some(&setup.token),
        Some(setup.request_class),
        stream,
    )
    .await
    {
        Ok(stream) => stream,
        Err(response) => return *response,
    };
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(plan.content_type));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    if plan.estimate_content_length {
        if let Some(length) = estimated_content_length(track.duration_secs, plan.bit_rate_kbps, plan.time_offset_secs) {
            if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
                headers.insert(header::CONTENT_LENGTH, value);
            }
        }
    }
    mark_response_as_uncompressed(&mut response);
    response
}

/// Stable per-track virtual id for the playback session accounting.
fn track_virtual_id(track: &MusicTrack) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in track.path.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Scan roots the local-file check accepts. Only enabled directories
/// count, so a track under a disabled directory never opens.
async fn allowed_roots(state: &Arc<AppState>) -> Vec<AllowedLibraryRoot> {
    let dirs: Vec<(String, bool)> = {
        let config = state.app_config.config.load();
        config.library.as_ref().map_or_else(Vec::new, |library| {
            library
                .scan_directories
                .iter()
                .filter(|dir| dir.enabled)
                .map(|dir| (dir.path.clone(), dir.follow_symlinks))
                .collect()
        })
    };
    let mut roots = Vec::with_capacity(dirs.len());
    for (path, follow_symlinks) in dirs {
        let canonical = if follow_symlinks { None } else { tokio::fs::canonicalize(&path).await.ok() };
        let Ok(lexical) = std::path::absolute(&path) else { continue };
        roots.push(AllowedLibraryRoot { lexical, canonical, follow_symlinks });
    }
    roots
}

/// Returns the canonical track path when it stays inside an enabled
/// scan directory, with the same symlink rules the library check
/// applies. Callers hand this path to the opener (ffmpeg, a file
/// read) instead of the unchecked input path, so a symlink swapped
/// after the check cannot redirect the open outside the roots.
pub(super) async fn checked_track_path(state: &Arc<AppState>, track_path: &str) -> Option<PathBuf> {
    let requested = PathBuf::from(track_path);
    let canonical = tokio::fs::canonicalize(&requested).await.ok()?;
    let requested = std::path::absolute(&requested).unwrap_or(requested);
    let roots = allowed_roots(state).await;
    is_library_path_allowed(&requested, &canonical, &roots).then_some(canonical)
}

/// RFC 6266 disposition: quoted ASCII fallback plus UTF-8 filename*.
fn content_disposition(path: &str) -> String {
    let name = path.rsplit('/').next().filter(|value| !value.is_empty()).unwrap_or("download");
    let fallback: String = name
        .chars()
        .map(|ch| if ch.is_ascii() && !ch.is_control() && ch != '"' && ch != '\\' { ch } else { '_' })
        .collect();
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if is_attr_char(byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn is_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
}

const COVER_CACHE_CAP_BYTES: u64 = 512 * 1024 * 1024;
const COVER_CACHE_CONTROL: &str = "public, max-age=86400";
const COVER_SCALE_PERMITS: usize = 2;
const COVER_SCALE_WAIT: Duration = Duration::from_secs(5);
const COVER_EVICT_INTERVAL: Duration = Duration::from_secs(60);

/// Gate for cover scaling: at most two ffmpeg renders run at once.
/// A request that waits out the timeout serves the unscaled source.
fn cover_scale_semaphore() -> &'static tokio::sync::Semaphore {
    static COVER_SCALE_SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    COVER_SCALE_SEMAPHORE.get_or_init(|| tokio::sync::Semaphore::new(COVER_SCALE_PERMITS))
}

async fn acquire_cover_scale_permit(sem: &tokio::sync::Semaphore) -> Option<tokio::sync::SemaphorePermit<'_>> {
    tokio::time::timeout(COVER_SCALE_WAIT, sem.acquire()).await.ok()?.ok()
}

/// Next allowed cache eviction walk. Eviction scans the whole cache
/// directory, so misses claim it at most once per interval.
static COVER_EVICT_NEXT: std::sync::Mutex<Option<tokio::time::Instant>> = std::sync::Mutex::new(None);

fn cover_eviction_due(next: &std::sync::Mutex<Option<tokio::time::Instant>>) -> bool {
    let mut next = next.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = tokio::time::Instant::now();
    if next.is_some_and(|due| now < due) {
        return false;
    }
    *next = Some(now + COVER_EVICT_INTERVAL);
    true
}

pub async fn get_cover_art(req: SubsonicRequest) -> SubsonicResult<Response> {
    let id = req.params.get("id").ok_or_else(|| SubsonicError::missing_parameter("id"))?;
    let Some(cover) = resolve_cover(&req.index, id) else { return Err(SubsonicError::not_found()) };
    let storage = storage_for(&req.state);
    let mut source_path = match &cover {
        MusicCover::Path(path) => PathBuf::from(path.as_ref()),
        MusicCover::Thumbnail(hash) => storage.get_thumbnail_path(hash),
    };
    // Folder images come from the index, so they pass the same scan
    // root check as stream files and keep the canonical path the
    // check approved. Thumbnails sit in the metadata storage by
    // construction and need no check.
    if matches!(cover, MusicCover::Path(_)) {
        let requested = source_path.to_string_lossy().into_owned();
        source_path = match checked_track_path(&req.state, &requested).await {
            Some(canonical) => canonical,
            None => return Err(SubsonicError::not_found()),
        };
    }
    let (mtime_secs, mtime_nanos) = source_mtime(&source_path).await;
    let key = cover_key(&source_path, mtime_secs, mtime_nanos);
    let source_etag = format!("\"{key}-0\"");
    if let Some(size) = cover_size(&req) {
        let etag = format!("\"{key}-{size}\"");
        if etag_matches(&req.headers, &etag) {
            return Ok(not_modified(&etag));
        }
        if let Some(bytes) = scaled_cover(&storage, &source_path, &key, size).await {
            return Ok(image_response(bytes, "image/jpeg", &etag));
        }
    }
    if etag_matches(&req.headers, &source_etag) {
        return Ok(not_modified(&source_etag));
    }
    match tokio::fs::read(&source_path).await {
        Ok(bytes) => {
            let content_type = sniff_image(&bytes);
            Ok(image_response(bytes, content_type, &source_etag))
        }
        Err(_) => Err(SubsonicError::not_found()),
    }
}

fn storage_for(state: &Arc<AppState>) -> MetadataStorage {
    let config = state.app_config.config.load();
    let path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
    MetadataStorage::new(path)
}

/// Cover source for one id: an album cover, the first album cover of
/// an artist, the album cover of a track, or the cover of a track in
/// a directory.
fn resolve_cover(index: &MusicIndex, id: &str) -> Option<MusicCover> {
    if let Some(album) = index.album(id) {
        return album.cover.clone();
    }
    if let Some(artist) = index.artist(id) {
        if artist.cover.is_some() {
            return artist.cover.clone();
        }
        return artist
            .album_ids
            .iter()
            .find_map(|album_id| index.albums().get(*album_id).and_then(|album| album.cover.clone()));
    }
    if let Some(track) = index.track(id) {
        if let Some(album) = index.albums().get(track.album_id) {
            if album.cover.is_some() {
                return album.cover.clone();
            }
        }
        return track.cover.clone();
    }
    let dir = index.dir(id)?;
    dir.track_ids.iter().find_map(|track_id| -> Option<MusicCover> {
        let track = index.tracks().get(*track_id)?;
        if let Some(album) = index.albums().get(track.album_id) {
            if album.cover.is_some() {
                return album.cover.clone();
            }
        }
        track.cover.clone()
    })
}

fn cover_size(req: &SubsonicRequest) -> Option<u32> {
    let raw = req.params.get("size")?.parse::<i64>().ok()?;
    u32::try_from(raw.clamp(16, 2048)).ok()
}

async fn source_mtime(path: &Path) -> (i64, u32) {
    let fallback = (0, 0);
    let Ok(meta) = tokio::fs::metadata(path).await else { return fallback };
    let Ok(modified) = meta.modified() else { return fallback };
    let Ok(duration) = modified.duration_since(SystemTime::UNIX_EPOCH) else { return fallback };
    (i64::try_from(duration.as_secs()).unwrap_or(i64::MAX), duration.subsec_nanos())
}

fn cover_key(source: &Path, mtime_secs: i64, mtime_nanos: u32) -> String {
    let text = format!("{}|{mtime_secs}.{mtime_nanos}", source.display());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Scaled JPEG bytes for one cover, from the disk cache when present.
/// A render lands in a temp file first and renames over the cache
/// file, so concurrent readers never see a partial image. Renders
/// take a permit from the small scale gate; a timed-out gate and any
/// failure return None and the caller serves the source instead.
/// Eviction walks the cache directory at most once per interval.
async fn scaled_cover(storage: &MetadataStorage, source: &Path, key: &str, size: u32) -> Option<Vec<u8>> {
    let dir = storage.covers_dir();
    tokio::fs::create_dir_all(&dir).await.ok()?;
    let file_name = format!("{key}-{size}.jpg");
    let cache_path = dir.join(&file_name);
    if tokio::fs::try_exists(&cache_path).await.unwrap_or(false) {
        touch_file(&cache_path);
        return tokio::fs::read(&cache_path).await.ok();
    }
    let permit = acquire_cover_scale_permit(cover_scale_semaphore()).await?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let tmp_path = dir.join(format!("{key}-{size}.tmp-{}-{stamp}.jpg", std::process::id()));
    let input = source.to_string_lossy().into_owned();
    if FfmpegExecutor::new().scale_image_to_jpeg(&input, &tmp_path, size).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return None;
    }
    if tokio::fs::rename(&tmp_path, &cache_path).await.is_err() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return None;
    }
    drop(permit);
    if cover_eviction_due(&COVER_EVICT_NEXT) {
        evict_cover_cache(&dir).await;
    }
    tokio::fs::read(&cache_path).await.ok()
}

/// Caps the cache directory by deleting the oldest files first.
async fn evict_cover_cache(dir: &Path) {
    let Ok(mut read_dir) = tokio::fs::read_dir(dir).await else { return };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("jpg") {
            continue;
        }
        if let Ok(meta) = entry.metadata().await {
            files.push((entry.path(), meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        }
    }
    let mut total: u64 = files.iter().map(|file| file.1).sum();
    if total <= COVER_CACHE_CAP_BYTES {
        return;
    }
    files.sort_by_key(|file| file.2);
    for (path, len, _) in &files {
        if total <= COVER_CACHE_CAP_BYTES || files.len() <= 1 {
            break;
        }
        if tokio::fs::remove_file(path).await.is_ok() {
            total -= len;
        }
    }
}

fn touch_file(path: &Path) {
    let now = SystemTime::now();
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let times = std::fs::FileTimes::new().set_accessed(now).set_modified(now);
        let _ = file.set_times(times);
    }
}

fn sniff_image(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers.get(header::IF_NONE_MATCH).and_then(|value| value.to_str().ok()) else {
        return false;
    };
    value.split(',').any(|part| {
        let part = part.trim();
        part == "*" || part.strip_prefix("W/").unwrap_or(part) == etag
    })
}

fn image_response(bytes: Vec<u8>, content_type: &str, etag: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, COVER_CACHE_CONTROL)
        .header(header::ETAG, etag)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn not_modified(etag: &str) -> Response {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::CACHE_CONTROL, COVER_CACHE_CONTROL)
        .header(header::ETAG, etag)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod tests {
    use super::{
        acquire_cover_scale_permit, acquire_track_transition, checked_track_path, content_disposition,
        cover_eviction_due, estimated_content_length, etag_matches, sniff_image, stream_plan,
        stream_plan_with_availability, track_session_token, track_virtual_id, StreamPlan, StreamRequestParams,
        TranscodePlan,
    };
    use axum::http::{header, HeaderMap, HeaderValue};
    use std::sync::Arc;
    use tuliprox_library::library::music_index::MusicTrack;

    fn plan_track(suffix: &str, bit_rate_kbps: Option<u32>) -> MusicTrack {
        MusicTrack {
            id: Arc::from("tr-1"),
            title: Arc::from("Title"),
            title_sort: None,
            artist_ids: Vec::new(),
            album_artist_ids: Vec::new(),
            album_id: 0,
            disc: None,
            track_number: None,
            year: None,
            genre_ids: Vec::new(),
            duration_secs: Some(200),
            path: Arc::from("/music/song.flac"),
            cover: None,
            created: 0,
            compilation: false,
            music_folder_id: None,
            disc_subtitle: None,
            mb_track_id: None,
            mb_recording_id: None,
            size_bytes: 0,
            suffix: Arc::from(suffix),
            content_type: Arc::from("audio/flac"),
            bit_rate_kbps,
            replay_gain: None,
            bpm: None,
            isrc: Vec::new(),
            comment: None,
            lyrics: None,
            lyrics_path: None,
        }
    }

    fn plan_params(max_bit_rate: Option<i64>, format: Option<&str>) -> StreamRequestParams {
        StreamRequestParams {
            max_bit_rate,
            format: format.map(str::to_string),
            time_offset: None,
            estimate_content_length: false,
        }
    }

    fn mp3_plan(bit_rate_kbps: u32) -> StreamPlan {
        StreamPlan::Transcode(TranscodePlan {
            codec: "libmp3lame",
            container: "mp3",
            content_type: "audio/mpeg",
            bit_rate_kbps,
            time_offset_secs: 0.0,
            estimate_content_length: false,
        })
    }

    #[tokio::test]
    async fn second_plan_decision_reuses_the_cached_availability_probe() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // The counting probe stands in for ffmpeg -version; the caller
        // caches its answer and injects it into every plan decision.
        let probes = Arc::new(AtomicUsize::new(0));
        let cache = tokio::sync::OnceCell::new();
        let track = plan_track("flac", Some(900));
        let params = plan_params(Some(128), Some("mp3"));
        let mut plans = Vec::new();
        for _ in 0..2 {
            let counter = Arc::clone(&probes);
            let available = *cache
                .get_or_init(|| async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    true
                })
                .await;
            plans.push(stream_plan_with_availability(&track, &params, true, available));
        }
        assert_eq!(probes.load(Ordering::SeqCst), 1, "the second decision must not probe again");
        assert_eq!(plans[0], mp3_plan(128));
        assert_eq!(plans[1], plans[0]);
        assert_eq!(stream_plan_with_availability(&track, &params, true, false), StreamPlan::Raw);
    }

    #[test]
    fn plan_no_format_no_limit_is_raw() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(None, None), true), StreamPlan::Raw);
    }

    #[test]
    fn plan_format_raw_is_raw_even_over_limit() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(Some(128), Some("raw")), true), StreamPlan::Raw);
    }

    #[test]
    fn plan_format_equal_to_suffix_within_limit_is_raw() {
        let track = plan_track("mp3", Some(128));
        assert_eq!(stream_plan(&track, &plan_params(Some(256), Some("mp3")), true), StreamPlan::Raw);
        assert_eq!(stream_plan(&track, &plan_params(None, Some("MP3")), true), StreamPlan::Raw);
    }

    #[test]
    fn plan_flac_over_limit_without_format_transcodes_to_mp3() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(Some(320), None), true), mp3_plan(320));
    }

    #[test]
    fn plan_opus_request_uses_opus_default_capped_by_limit() {
        let track = plan_track("flac", Some(900));
        let capped = stream_plan(&track, &plan_params(Some(128), Some("opus")), true);
        assert_eq!(
            capped,
            StreamPlan::Transcode(TranscodePlan {
                codec: "libopus",
                container: "ogg",
                content_type: "audio/ogg",
                bit_rate_kbps: 128,
                time_offset_secs: 0.0,
                estimate_content_length: false,
            })
        );
        let uncapped = stream_plan(&track, &plan_params(None, Some("ogg")), true);
        assert_eq!(
            uncapped,
            StreamPlan::Transcode(TranscodePlan {
                codec: "libopus",
                container: "ogg",
                content_type: "audio/ogg",
                bit_rate_kbps: 192,
                time_offset_secs: 0.0,
                estimate_content_length: false,
            })
        );
    }

    #[test]
    fn plan_aac_and_m4a_map_to_adts_aac() {
        let track = plan_track("flac", Some(900));
        for format in ["aac", "m4a"] {
            assert_eq!(
                stream_plan(&track, &plan_params(None, Some(format)), true),
                StreamPlan::Transcode(TranscodePlan {
                    codec: "aac",
                    container: "adts",
                    content_type: "audio/aac",
                    bit_rate_kbps: 256,
                    time_offset_secs: 0.0,
                    estimate_content_length: false,
                }),
                "format {format}"
            );
        }
    }

    #[test]
    fn plan_unknown_format_falls_back_to_mp3() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(None, Some("xyz")), true), mp3_plan(320));
    }

    #[test]
    fn plan_transcoding_disabled_is_always_raw() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(Some(128), Some("mp3")), false), StreamPlan::Raw);
        assert_eq!(stream_plan(&track, &plan_params(Some(128), None), false), StreamPlan::Raw);
    }

    #[test]
    fn plan_time_offset_is_ignored_for_raw() {
        let track = plan_track("flac", Some(900));
        let mut params = plan_params(None, None);
        params.time_offset = Some(30.0);
        assert_eq!(stream_plan(&track, &params, true), StreamPlan::Raw);
    }

    #[test]
    fn plan_time_offset_carries_into_transcode_only() {
        let track = plan_track("flac", Some(900));
        let mut params = plan_params(Some(128), Some("mp3"));
        params.time_offset = Some(12.5);
        params.estimate_content_length = true;
        assert_eq!(
            stream_plan(&track, &params, true),
            StreamPlan::Transcode(TranscodePlan {
                codec: "libmp3lame",
                container: "mp3",
                content_type: "audio/mpeg",
                bit_rate_kbps: 128,
                time_offset_secs: 12.5,
                estimate_content_length: true,
            })
        );
    }

    #[test]
    fn plan_bit_rate_floor_is_32() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(Some(16), Some("mp3")), true), mp3_plan(32));
    }

    #[test]
    fn plan_zero_and_negative_limits_mean_no_limit() {
        let track = plan_track("flac", Some(900));
        assert_eq!(stream_plan(&track, &plan_params(Some(0), None), true), StreamPlan::Raw);
        assert_eq!(stream_plan(&track, &plan_params(Some(-5), None), true), StreamPlan::Raw);
    }

    #[test]
    fn plan_suffix_over_limit_transcodes_at_the_cap() {
        let track = plan_track("mp3", Some(320));
        assert_eq!(stream_plan(&track, &plan_params(Some(128), Some("mp3")), true), mp3_plan(128));
    }

    #[test]
    fn estimate_is_duration_times_bit_rate_over_eight() {
        assert_eq!(estimated_content_length(Some(200), 320, 0.0), Some(8_000_000));
        assert_eq!(estimated_content_length(Some(200), 128, 50.0), Some(2_400_000));
        assert_eq!(estimated_content_length(None, 320, 0.0), None);
        assert_eq!(estimated_content_length(Some(10), 320, 20.0), None);
    }

    #[test]
    fn disposition_quotes_ascii_and_encodes_utf8() {
        assert_eq!(
            content_disposition("/music/Beyoncé/Halo (Live).mp3"),
            "attachment; filename=\"Halo (Live).mp3\"; filename*=UTF-8''Halo%20%28Live%29.mp3"
        );
        assert_eq!(
            content_disposition("/music/Café.mp3"),
            "attachment; filename=\"Caf_.mp3\"; filename*=UTF-8''Caf%C3%A9.mp3"
        );
        assert_eq!(
            content_disposition("/music/plain-file.mp3"),
            "attachment; filename=\"plain-file.mp3\"; filename*=UTF-8''plain-file.mp3"
        );
    }

    #[test]
    fn sniffing_covers_the_image_formats() {
        assert_eq!(sniff_image(b"\xff\xd8\xff\xe0data"), "image/jpeg");
        assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\n"), "image/png");
        assert_eq!(sniff_image(b"RIFF\x24\x00\x00\x00WEBP"), "image/webp");
        assert_eq!(sniff_image(b"GIF89a"), "image/gif");
        assert_eq!(sniff_image(b"GIF87a"), "image/gif");
        assert_eq!(sniff_image(b"plain"), "application/octet-stream");
        assert_eq!(sniff_image(b""), "application/octet-stream");
    }

    #[tokio::test(start_paused = true)]
    async fn track_transition_serializes_same_session_token() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let fingerprint = crate::auth::Fingerprint::from_headers_and_addr(
            &HeaderMap::new(),
            std::net::SocketAddr::from(([127, 0, 0, 1], 12345)),
        );
        let track = plan_track("flac", Some(900));
        let token = track_session_token(&fingerprint, "alice", &track);
        assert_eq!(
            token,
            crate::api::api_utils::create_session_fingerprint(&fingerprint, "alice", track_virtual_id(&track), false)
        );
        let wait = std::time::Duration::from_secs(5);
        let first = acquire_track_transition(&state, "alice", &token).await;
        let blocked = tokio::time::timeout(wait, acquire_track_transition(&state, "alice", &token)).await;
        assert!(blocked.is_err(), "second transition for the same session must wait");
        drop(first);
        let admitted = tokio::time::timeout(wait, acquire_track_transition(&state, "alice", &token)).await;
        assert!(admitted.is_ok(), "transition frees after the first holder drops");
    }

    #[tokio::test(start_paused = true)]
    async fn cover_scale_permit_times_out_when_gate_is_full() {
        let sem = tokio::sync::Semaphore::new(2);
        let first = acquire_cover_scale_permit(&sem).await.expect("first permit");
        let second = acquire_cover_scale_permit(&sem).await.expect("second permit");
        assert!(acquire_cover_scale_permit(&sem).await.is_none());
        drop(first);
        let third = acquire_cover_scale_permit(&sem).await.expect("permit after a release");
        drop(second);
        drop(third);
    }

    #[tokio::test(start_paused = true)]
    async fn cover_eviction_runs_at_most_once_per_minute() {
        let next: std::sync::Mutex<Option<tokio::time::Instant>> = std::sync::Mutex::new(None);
        assert!(cover_eviction_due(&next));
        assert!(!cover_eviction_due(&next));
        tokio::time::advance(std::time::Duration::from_secs(59)).await;
        assert!(!cover_eviction_due(&next));
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        assert!(cover_eviction_due(&next));
        assert!(!cover_eviction_due(&next));
    }

    #[tokio::test]
    async fn checked_track_path_returns_canonical_path_for_ffmpeg() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&lib).expect("lib dir");
        let real = lib.join("song.mp3");
        std::fs::write(&real, b"audio").expect("song writes");
        let foreign = dir.path().join("foreign.mp3");
        std::fs::write(&foreign, b"secret").expect("foreign writes");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        {
            let mut stored = (*state.app_config.config.load_full()).clone();
            stored.library = Some(crate::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![crate::model::LibraryScanDirectory {
                    enabled: true,
                    path: lib.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    ..Default::default()
                }],
                supported_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: Arc::from(""),
                    series_category: Arc::from(""),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            });
            state.app_config.config.store(Arc::new(stored));
        }
        let canonical_real = tokio::fs::canonicalize(&real).await.expect("canonical real");
        assert_eq!(checked_track_path(&state, &real.to_string_lossy()).await, Some(canonical_real.clone()));
        assert_eq!(checked_track_path(&state, &foreign.to_string_lossy()).await, None);
        assert_eq!(checked_track_path(&state, "/nonexistent/song.mp3").await, None);
        #[cfg(unix)]
        {
            let link = lib.join("link.mp3");
            std::os::unix::fs::symlink(&real, &link).expect("symlink writes");
            let checked = checked_track_path(&state, &link.to_string_lossy()).await;
            assert_eq!(checked, Some(canonical_real.clone()));
            let args = tuliprox_core::utils::ffmpeg::FfmpegExecutor::transcode_args(
                &canonical_real.to_string_lossy(),
                "libmp3lame",
                "mp3",
                128,
                0.0,
            );
            assert!(args.iter().any(|arg| arg == &canonical_real.to_string_lossy().into_owned()));
            assert!(!args.iter().any(|arg| arg == &link.to_string_lossy().into_owned()));
        }
    }

    #[test]
    fn etag_matching_accepts_weak_and_list_values() {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"other\", W/\"mine-1\""));
        assert!(etag_matches(&headers, "\"mine-1\""));
        assert!(!etag_matches(&headers, "\"other-2\""));
        assert!(!etag_matches(&HeaderMap::new(), "\"mine-1\""));
    }
}
