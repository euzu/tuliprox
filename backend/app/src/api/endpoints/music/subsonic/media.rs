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
            activate_local_file_stream, admit_local_file_connection, allowed_library_roots, apply_stream_throttle,
            create_session_fingerprint_u64_with_identity, library_path_open_nofollow, local_stream_response_guarded,
            mark_response_as_uncompressed, resolve_playback_request_admission, AllowedLibraryRoot,
            EvictionReentryGuard, PlaybackRequestClass,
        },
        model::{AppState, BoxedProviderStream, ConnectionKind, StreamError, TranscodePermit},
    },
    auth::Fingerprint,
    library::{resolve_metadata_storage_path, MetadataStorage},
    model::ConfigInput,
};
use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures::StreamExt;
use log::warn;
use shared::{
    model::{InputType, PlaylistItemType, StreamChannel, UserConnectionPermission, HEADER_TULIPROX_FALLBACK},
    utils::sanitize_sensitive_info,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::io::AsyncReadExt;
use tuliprox_core::utils::{
    ffmpeg::{FfmpegExecutor, TranscodeChild, MAX_COVER_ART_BYTES},
    network::request::parse_range,
};
use tuliprox_library::library::music_index::{MusicCover, MusicTrack};
use tuliprox_session::ResolvedIdentity;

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
    // An unknown bit rate does not fit a positive limit; the caller
    // transcodes at the cap when transcoding is available.
    let Some(track_bit_rate) = track.bit_rate_kbps else { return false };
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

/// Streams one track with the transcoding switch of the caller
/// instead of the Subsonic config flag. The Web UI media route
/// passes its own switch so playback also transcodes when the
/// Subsonic API itself stays disabled; ffmpeg availability still
/// applies inside the plan decision.
pub async fn stream_with_transcoding_enabled(
    req: SubsonicRequest,
    transcoding_enabled: bool,
) -> SubsonicResult<Response> {
    stream_file_with(req, false, transcoding_enabled).await
}

pub async fn download(req: SubsonicRequest) -> SubsonicResult<Response> { stream_file(req, true).await }

async fn stream_file(req: SubsonicRequest, download: bool) -> SubsonicResult<Response> {
    let transcoding_enabled =
        req.state.app_config.config.load().subsonic.as_ref().is_some_and(|config| config.transcoding);
    stream_file_with(req, download, transcoding_enabled).await
}

async fn stream_file_with(req: SubsonicRequest, download: bool, transcoding_enabled: bool) -> SubsonicResult<Response> {
    let id = req.params.get("id").ok_or_else(|| SubsonicError::missing_parameter("id"))?;
    if !download && req.view.track_by_id(id).is_none() && shared::model::parse_radio_station_id(id).is_some() {
        if let Some(user) = req.user.as_ref() {
            let visible = crate::api::model::visible_radio_stations(&req.state.app_config, &user.target).await;
            if let Some(station) = visible.into_iter().find(|station| station.id == id) {
                return Ok(crate::api::api_utils::serve_visible_radio_station(
                    &req.state,
                    &user.target,
                    &user.credentials,
                    &station,
                    &req.headers,
                    &req.fingerprint,
                    &req.method,
                )
                .await);
            }
        }
    }
    let track = req.require_visible_track(id)?.clone();
    if req.method == Method::HEAD {
        // The size comes from the opened handle, so no second
        // metadata call can race a swapped file.
        let checked_file = checked_track_file(&req.state, &track.path).await.ok_or_else(SubsonicError::not_found)?;
        return Ok(head_track_response(&req, &track, &checked_file, download, transcoding_enabled).await);
    }
    let (serve_path, _checked_path, _) =
        checked_track_canonical(&req.state, &track.path).await.ok_or_else(SubsonicError::not_found)?;
    let Some(user) = req.user.clone() else { return Err(SubsonicError::not_authorized()) };
    if download {
        return Ok(serve_track_file(&req, &track, &user, true, &serve_path).await);
    }
    match stream_plan(&track, &stream_params(&req), transcoding_enabled) {
        StreamPlan::Raw => Ok(serve_track_file(&req, &track, &user, false, &serve_path).await),
        StreamPlan::Transcode(_) => {
            // The availability probe is cached by the media tool
            // capabilities, so only the first transcode request of the
            // process runs ffmpeg -version.
            let available = req.state.app_config.is_ffmpeg_available().await;
            match stream_plan_with_availability(&track, &stream_params(&req), transcoding_enabled, available) {
                StreamPlan::Transcode(plan) => {
                    // The checked handle stays with the request
                    // across the guard and permit waits, so ffmpeg
                    // reads the verified file and never a fifo or
                    // directory that replaced the pathname meanwhile.
                    let checked_file =
                        checked_track_file(&req.state, &track.path).await.ok_or_else(SubsonicError::not_found)?;
                    Ok(serve_transcoded(&req, &track, &user, &plan, checked_file).await)
                }
                StreamPlan::Raw => Ok(serve_track_file(&req, &track, &user, false, &serve_path).await),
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

/// Answers HEAD with the headers the GET would send, without playback
/// admission, a connection slot or a transcode spawn. The serving
/// plan matches the GET path, cached ffmpeg availability included.
async fn head_track_response(
    req: &SubsonicRequest,
    track: &MusicTrack,
    checked_file: &CheckedTrackFile,
    download: bool,
    transcoding_enabled: bool,
) -> Response {
    if download {
        return head_raw_response(req, track, checked_file.metadata.len(), true);
    }
    let params = stream_params(req);
    let plan = stream_plan(track, &params, transcoding_enabled);
    if let StreamPlan::Transcode(_) = plan {
        let available = req.state.app_config.is_ffmpeg_available().await;
        if let StreamPlan::Transcode(transcode) =
            stream_plan_with_availability(track, &params, transcoding_enabled, available)
        {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, transcode.content_type)
                .header(header::CACHE_CONTROL, COVER_CACHE_CONTROL)
                .header(header::ACCEPT_RANGES, "none");
            if transcode.estimate_content_length {
                if let Some(length) =
                    estimated_content_length(track.duration_secs, transcode.bit_rate_kbps, transcode.time_offset_secs)
                {
                    builder = builder.header(header::CONTENT_LENGTH, length.to_string());
                }
            }
            return builder.body(Body::empty()).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }
    head_raw_response(req, track, checked_file.metadata.len(), false)
}

fn head_raw_response(req: &SubsonicRequest, track: &MusicTrack, file_size: u64, download: bool) -> Response {
    let content_type = if track.content_type.is_empty() {
        HeaderValue::from_static("application/octet-stream")
    } else {
        HeaderValue::from_str(&track.content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
    };
    let range = req
        .headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_range(value, file_size));
    let mut builder = Response::builder();
    let mut status = StatusCode::OK;
    let mut length = file_size;
    if let Some((start, end_option)) = range {
        let end = end_option.unwrap_or(file_size.saturating_sub(1)).min(file_size.saturating_sub(1));
        if file_size == 0 || start >= file_size || end < start {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{file_size}"))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        status = StatusCode::PARTIAL_CONTENT;
        length = end - start + 1;
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{file_size}"));
    }
    builder = builder
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, COVER_CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, length.to_string());
    if download {
        if let Ok(value) = HeaderValue::from_str(&content_disposition(&track.path)) {
            builder = builder.header(header::CONTENT_DISPOSITION, value);
        }
    }
    builder.body(Body::empty()).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Playback session token of one track stream. The raw and the
/// transcoded paths share it, so both take the same transition guard.
fn track_session_token(
    identity: &ResolvedIdentity,
    fingerprint: &Fingerprint,
    username: &str,
    track: &MusicTrack,
) -> String {
    create_session_fingerprint_u64_with_identity(identity, fingerprint, username, track_hash64(track), false)
}

/// 64-bit FNV-1a hash of the track path for the session token. The
/// 32-bit virtual id still drives connection accounting, but two
/// tracks that collide at 32 bits keep separate session tokens.
fn track_hash64(track: &MusicTrack) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in track.path.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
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

/// Takes the transition guard only inside one shared deadline, so a
/// transcode request waits once across the guard and the permit.
async fn acquire_track_transition_at(
    state: &Arc<AppState>,
    username: &str,
    token: &str,
    deadline: tokio::time::Instant,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    tokio::time::timeout_at(deadline, acquire_track_transition(state, username, token)).await.ok()
}

/// Admission values and channel identity shared by the raw and the
/// transcoded serving paths. The playback admission runs first,
/// exactly like a library stream, so the user connection limit
/// decides before any byte is sent.
struct TrackStreamSetup {
    token: String,
    request_class: PlaybackRequestClass,
    grace_mode: Option<crate::api::model::GraceMode>,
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
    checked_path: &Path,
    identity: &ResolvedIdentity,
) -> Result<TrackStreamSetup, Box<Response>> {
    let credentials = &user.credentials;
    let virtual_id = track_virtual_id(track);
    // The caller resolved the identity before the transition gate; reusing
    // it keeps admission on the token the gate was taken for.
    let token = track_session_token(identity, &req.fingerprint, &user.username, track);
    let user_session = req.state.active_users.get_and_update_user_session(&user.username, &token).await;
    let (admission, grace_mode, request_class) = resolve_playback_request_admission(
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
    let item_type = PlaylistItemType::LocalAudio;
    let channel = StreamChannel {
        target_id: user.target.id,
        virtual_id,
        provider_id: 0,
        input_name: Arc::from("library"),
        item_type,
        cluster: item_type.cluster(),
        group: Arc::from(""),
        title: Arc::from(track.title.as_ref()),
        // The shared local-file path rechecks the authorized
        // lexical path against its roots after opening it and uses
        // the canonical path only as file identity, so it never
        // serves the unchecked index path.
        url: Arc::from(format!("file://{}", checked_path.display())),
        ..StreamChannel::default()
    };
    let input = ConfigInput { name: Arc::from("library"), input_type: InputType::Library, ..ConfigInput::default() };
    Ok(TrackStreamSetup {
        token,
        request_class,
        grace_mode,
        permission: admission.permission(),
        kind: admission.kind().unwrap_or(ConnectionKind::Normal),
        channel,
        item_type,
        input,
    })
}

/// Serves one track file through the shared local-file path. The
/// returned body owns the registration; dropping it releases the slot.
async fn serve_track_file(
    req: &SubsonicRequest,
    track: &MusicTrack,
    user: &SubsonicUser,
    download: bool,
    checked_path: &Path,
) -> Response {
    let credentials = &user.credentials;
    // Take the transition guard before admission, like the transcode
    // path, and hand it to the local stream path so admission and
    // activation stay inside one guard hold.
    let identity = req.state.active_users.resolve_identity(&user.username, &req.fingerprint).await;
    let session_token = track_session_token(&identity, &req.fingerprint, &user.username, track);
    let transition_guard = acquire_track_transition(&req.state, &user.username, &session_token).await;
    let setup = match track_stream_setup(req, track, user, checked_path, &identity).await {
        Ok(setup) => setup,
        Err(response) => return *response,
    };
    let TrackStreamSetup { token, request_class, permission, kind, channel, input, .. } = setup;
    let mut response = local_stream_response_guarded(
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
        transition_guard,
    )
    .await
    .into_response();
    // A custom rejection video answers 200 as well; its headers
    // stay untouched so clients never save it as the track file.
    if matches!(response.status(), StatusCode::OK | StatusCode::PARTIAL_CONTENT)
        && !response.headers().contains_key(HEADER_TULIPROX_FALLBACK)
    {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(COVER_CACHE_CONTROL));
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

/// Starts the transcode child for one checked track file. On
/// Linux the checked handle itself becomes the child stdin, so
/// the file identity verified before the waits is the file
/// ffmpeg reads and seeking for a time offset keeps working on
/// the regular file. Other platforms keep the canonical pathname
/// from the root check, never the unchecked index path.
async fn spawn_track_transcode(
    checked_file: CheckedTrackFile,
    input_path: &str,
    plan: &TranscodePlan,
) -> Result<TranscodeChild, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = input_path;
        let input = checked_file.file.into_std().await;
        FfmpegExecutor::new().spawn_transcode_stdin(
            input,
            plan.codec,
            plan.container,
            plan.bit_rate_kbps,
            plan.time_offset_secs,
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = checked_file;
        FfmpegExecutor::new().spawn_transcode(
            input_path,
            plan.codec,
            plan.container,
            plan.bit_rate_kbps,
            plan.time_offset_secs,
        )
    }
}

/// Serves one track through ffmpeg. The transition guard is held
/// across admission and activation, like the local-file path, so two
/// requests of one session cannot interleave. Order matters for
/// cleanup: the permit comes before admission, then the child. Every
/// early return drops the locals taken so far, and the activated
/// stream owns the permit and the child from then on. A Range header
/// never applies; the whole transcoded body streams from the start.
/// The checked file travels through every wait and becomes the
/// transcode input at spawn time.
async fn serve_transcoded(
    req: &SubsonicRequest,
    track: &MusicTrack,
    user: &SubsonicUser,
    plan: &TranscodePlan,
    checked_file: CheckedTrackFile,
) -> Response {
    let source_path = checked_file.path.clone();
    let credentials = &user.credentials;
    let identity = req.state.active_users.resolve_identity(&user.username, &req.fingerprint).await;
    let token = track_session_token(&identity, &req.fingerprint, &user.username, track);
    // One deadline covers the transition guard and the permit wait,
    // so the two waits cannot stack past TRANSCODE_WAIT.
    let deadline = tokio::time::Instant::now() + TRANSCODE_WAIT;
    let Some(_transition_guard) = acquire_track_transition_at(&req.state, &user.username, &token, deadline).await
    else {
        return transcode_busy_response();
    };
    let remaining = deadline.checked_duration_since(tokio::time::Instant::now()).unwrap_or_default();
    if remaining.is_zero() {
        return transcode_busy_response();
    }
    let gate_state = Arc::clone(&req.state);
    // Config validation demands at least 1; the clamp only guards a
    // config that reached this path without validation. The gate
    // re-reads the cap before admitting, so a lowered cap from a
    // reload stops this waiter too.
    let permit = req
        .state
        .subsonic_transcodes
        .acquire_dynamic(
            move || {
                let max_transcodes =
                    gate_state.app_config.config.load().subsonic.as_ref().map_or(4, |config| config.max_transcodes);
                usize::from(max_transcodes.max(1))
            },
            remaining,
        )
        .await;
    let Some(permit) = permit else {
        return transcode_busy_response();
    };
    let setup = match track_stream_setup(req, track, user, &source_path, &identity).await {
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
    let process = match spawn_track_transcode(checked_file, &input_path, plan).await {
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
        setup.grace_mode,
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
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(COVER_CACHE_CONTROL));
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
/// count, so a track under a disabled directory never opens. The
/// shared helper keeps this check and the guarded local-file
/// handler on one root set.
async fn allowed_roots(state: &Arc<AppState>) -> Vec<AllowedLibraryRoot> { allowed_library_roots(state).await }

/// Returns the canonical track path when it stays inside an enabled
/// scan directory, with the same symlink rules the library check
/// applies. Callers hand this path to the opener (ffmpeg, a file
/// read) instead of the unchecked input path. A by-name open can
/// still race a swapped symlink, so in-process reads use
/// [`checked_track_file`] instead.
#[cfg(test)]
pub(super) async fn checked_track_path(state: &Arc<AppState>, track_path: &str) -> Option<PathBuf> {
    let (_lexical, canonical, _nofollow) = checked_track_canonical(state, track_path).await?;
    Some(canonical)
}

/// One library file opened under the root check, with the size and
/// kind taken from the opened handle.
pub(super) struct CheckedTrackFile {
    pub path: PathBuf,
    pub metadata: std::fs::Metadata,
    pub file: tokio::fs::File,
}

/// Canonicalizes one track path and reports the authorized lexical
/// path, its canonical path plus the open mode the deciding scan
/// root requires. The lexical path is the identity the shared
/// local-file handler checks against the roots; the canonical path
/// serves only as file identity and as the ffmpeg input.
async fn checked_track_canonical(state: &Arc<AppState>, track_path: &str) -> Option<(PathBuf, PathBuf, bool)> {
    let requested = PathBuf::from(track_path);
    let canonical = tokio::fs::canonicalize(&requested).await.ok()?;
    let requested = std::path::absolute(&requested).unwrap_or(requested);
    let roots = allowed_roots(state).await;
    let nofollow = library_path_open_nofollow(&requested, &canonical, &roots)?;
    Some((requested, canonical, nofollow))
}

/// Opens one canonical track path. Under a no-follow root the open
/// passes `O_NOFOLLOW` on Unix, so a symlink swapped in after the
/// root check fails the open instead of redirecting the read. The
/// open also passes `O_NONBLOCK`, so a fifo that replaced the track
/// cannot block it; the kind check on the opened handle rejects
/// it. The returned metadata comes from the opened handle and must
/// describe a regular file.
async fn open_checked_canonical(path: &Path, nofollow: bool) -> Option<(tokio::fs::File, std::fs::Metadata)> {
    #[cfg(not(unix))]
    let _ = nofollow;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        let mut flags = libc::O_NONBLOCK;
        if nofollow {
            flags |= libc::O_NOFOLLOW;
        }
        options.custom_flags(flags);
    }
    let file = options.open(path).await.ok()?;
    let metadata = file.metadata().await.ok()?;
    // O_NONBLOCK has no effect on reads of regular files, so the
    // handle needs no flag reset.
    metadata.is_file().then_some((file, metadata))
}

/// Checks one track path against the scan roots and opens it in
/// the mode the deciding root requires. Size and kind come from
/// the opened handle, never from a second metadata call.
pub(super) async fn checked_track_file(state: &Arc<AppState>, track_path: &str) -> Option<CheckedTrackFile> {
    let (_lexical, canonical, nofollow) = checked_track_canonical(state, track_path).await?;
    let (file, metadata) = open_checked_canonical(&canonical, nofollow).await?;
    Some(CheckedTrackFile { path: canonical, metadata, file })
}

/// RFC 6266 disposition: quoted ASCII fallback plus UTF-8 filename*.
fn content_disposition(path: &str) -> String {
    let name = Path::new(path)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("download");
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
const COVER_CACHE_CONTROL: &str = "private, no-cache";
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
    let Some(cover) = resolve_cover(&req.view, id) else { return Err(SubsonicError::not_found()) };
    let storage = storage_for(&req.state);
    let mut source_path = match &cover {
        MusicCover::Path(path) => PathBuf::from(path.as_ref()),
        MusicCover::Thumbnail(hash) => storage.get_thumbnail_path(hash),
        MusicCover::Deezer(file_name) => storage.deezer_file_path(file_name),
        MusicCover::MusicBrainz(file_name) => storage.musicbrainz_dir().join(file_name.as_ref()),
        MusicCover::ArtistImage(file_name) => storage.artist_images_dir().join(file_name.as_ref()),
        MusicCover::Custom(file_name) => storage.override_cover_path(file_name),
    };
    // Folder images come from the index, so they pass the same scan
    // root check as stream files and open through the checked
    // handle. Thumbnails sit in the metadata storage by
    // construction and need no check.
    let checked_file = match &cover {
        MusicCover::Path(_) => {
            let requested = source_path.to_string_lossy().into_owned();
            Some(checked_track_file(&req.state, &requested).await.ok_or_else(SubsonicError::not_found)?)
        }
        MusicCover::Thumbnail(_)
        | MusicCover::Deezer(_)
        | MusicCover::MusicBrainz(_)
        | MusicCover::Custom(_)
        | MusicCover::ArtistImage(_) => None,
    };
    if let Some(checked) = &checked_file {
        source_path.clone_from(&checked.path);
    }
    let source_meta = match &checked_file {
        Some(checked) => checked.metadata.clone(),
        None => tokio::fs::metadata(&source_path).await.map_err(|_| SubsonicError::not_found())?,
    };
    if source_meta.len() > MAX_COVER_ART_BYTES {
        return Err(SubsonicError::not_found());
    }
    let (mtime_secs, mtime_nanos) = meta_mtime(&source_meta);
    let key = cover_key(&source_path, mtime_secs, mtime_nanos);
    let source_etag = format!("\"{key}-0\"");
    if req.method == Method::HEAD {
        let source_file = checked_file.as_ref().map(|checked| &checked.file);
        return Ok(head_cover_response(
            &req,
            &storage,
            &source_path,
            source_file,
            source_meta.len(),
            &key,
            &source_etag,
        )
        .await);
    }
    let scaled = match cover_size(&req) {
        Some(size) => {
            scaled_cover(&storage, &source_path, &key, size).await.map(|bytes| (bytes, format!("\"{key}-{size}\"")))
        }
        None => None,
    };
    match choose_cover(&req.headers, scaled, &source_etag) {
        CoverChoice::NotModified(etag) => Ok(not_modified(&etag)),
        CoverChoice::Scaled(bytes, etag) => Ok(image_response(bytes, "image/jpeg", &etag)),
        CoverChoice::Original => match read_original_cover(&source_path, checked_file.as_ref()).await {
            Some(bytes) => {
                let content_type = sniff_image(&bytes);
                Ok(image_response(bytes, content_type, &source_etag))
            }
            None => Err(SubsonicError::not_found()),
        },
    }
}

/// The representation one cover request serves. The scaled render is
/// chosen first (gate timeout or render failure fall back to the
/// original), then the chosen representation answers the `ETag` test.
#[derive(Debug, PartialEq)]
enum CoverChoice {
    NotModified(String),
    Scaled(Vec<u8>, String),
    Original,
}

fn choose_cover(headers: &HeaderMap, scaled: Option<(Vec<u8>, String)>, source_etag: &str) -> CoverChoice {
    match scaled {
        Some((bytes, etag)) => {
            if etag_matches(headers, &etag) {
                CoverChoice::NotModified(etag)
            } else {
                CoverChoice::Scaled(bytes, etag)
            }
        }
        None => {
            if etag_matches(headers, source_etag) {
                CoverChoice::NotModified(source_etag.to_string())
            } else {
                CoverChoice::Original
            }
        }
    }
}

pub(super) fn storage_for(state: &Arc<AppState>) -> MetadataStorage {
    let config = state.app_config.config.load();
    let path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
    MetadataStorage::new(path)
}

/// Cover source for one id, resolved through the view: an album
/// cover, the first visible album cover of an artist, the album
/// cover of a visible track, or the cover of a visible track in a
/// directory. Invisible and unknown ids both answer `None`.
fn resolve_cover(view: &crate::api::model::MusicView, id: &str) -> Option<MusicCover> {
    if let Some(album) = view.album_by_id(id) {
        return album.cover.clone();
    }
    if let Some(artist) = view.artist_by_id(id) {
        if artist.cover.is_some() {
            return artist.cover.clone();
        }
        return artist
            .album_ids
            .iter()
            .find_map(|album_id| view.album_by_index(*album_id).and_then(|album| album.cover.clone()));
    }
    if let Some(track) = view.track_by_id(id) {
        // A track asking for itself gets its own custom cover first;
        // tracks without one keep the album cover fallback.
        if matches!(track.cover, Some(MusicCover::Custom(_))) {
            return track.cover.clone();
        }
        if let Some(album) = view.album_by_index(track.album_id) {
            if album.cover.is_some() {
                return album.cover.clone();
            }
        }
        return track.cover.clone();
    }
    let dir = view.dir_by_id(id)?;
    dir.track_ids.iter().find_map(|track_id| -> Option<MusicCover> {
        let track = view.index().tracks().get(*track_id)?;
        if let Some(album) = view.album_by_index(track.album_id) {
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

fn meta_mtime(meta: &std::fs::Metadata) -> (i64, u32) {
    let fallback = (0, 0);
    let Ok(modified) = meta.modified() else { return fallback };
    let Ok(duration) = modified.duration_since(SystemTime::UNIX_EPOCH) else { return fallback };
    (i64::try_from(duration.as_secs()).unwrap_or(i64::MAX), duration.subsec_nanos())
}

/// Reads the original cover: library files through the checked
/// handle, storage files by name. The bounded read guards a file
/// that grows after the check.
async fn read_original_cover(path: &Path, checked: Option<&CheckedTrackFile>) -> Option<Vec<u8>> {
    match checked {
        Some(checked) => {
            if checked.metadata.len() > MAX_COVER_ART_BYTES {
                return None;
            }
            let file = checked.file.try_clone().await.ok()?;
            let mut bytes = Vec::new();
            file.take(MAX_COVER_ART_BYTES.saturating_add(1)).read_to_end(&mut bytes).await.ok()?;
            ((bytes.len() as u64) <= MAX_COVER_ART_BYTES).then_some(bytes)
        }
        None => read_cover_capped(path).await,
    }
}

/// Reads a cover file only when its metadata length fits the cap;
/// the bounded read guards a file that grows after the check.
/// Storage cache files only; library files go through
/// [`read_original_cover`].
async fn read_cover_capped(path: &Path) -> Option<Vec<u8>> {
    let meta = tokio::fs::metadata(path).await.ok()?;
    if meta.len() > MAX_COVER_ART_BYTES {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_COVER_ART_BYTES.saturating_add(1)).read_to_end(&mut bytes).await.ok()?;
    if (bytes.len() as u64) > MAX_COVER_ART_BYTES {
        return None;
    }
    Some(bytes)
}

/// Sniffs the image type from the first bytes only, for HEAD answers
/// that must not read the whole file.
async fn sniff_image_file(path: &Path) -> &'static str {
    let Ok(mut file) = tokio::fs::File::open(path).await else { return "application/octet-stream" };
    sniff_image_handle(&mut file).await
}

/// Sniffs the image type from the first bytes of an opened handle.
async fn sniff_image_handle(file: &mut tokio::fs::File) -> &'static str {
    let mut prefix = [0u8; 12];
    let read = file.read(&mut prefix).await.unwrap_or(0);
    sniff_image(&prefix[..read])
}

/// Answers HEAD for cover art from metadata alone: no render, no
/// cache write, no full read. A scaled cache hit lends its headers
/// and answers the scaled `ETag` test. A sized miss cannot know
/// the scaled headers, so it answers 200 with cache control only
/// and never tests the source `ETag`. Without a size the source
/// headers and the source `ETag` test apply.
async fn head_cover_response(
    req: &SubsonicRequest,
    storage: &MetadataStorage,
    source_path: &Path,
    source_file: Option<&tokio::fs::File>,
    source_len: u64,
    key: &str,
    source_etag: &str,
) -> Response {
    if let Some(size) = cover_size(req) {
        let cache_path = storage.covers_dir().join(format!("{key}-{size}.jpg"));
        if let Ok(meta) = tokio::fs::metadata(&cache_path).await {
            if meta.len() <= MAX_COVER_ART_BYTES {
                let etag = format!("\"{key}-{size}\"");
                if etag_matches(&req.headers, &etag) {
                    return not_modified(&etag);
                }
                let content_type = sniff_image_file(&cache_path).await;
                return cover_head_response(meta.len(), content_type, &etag);
            }
        }
        return cover_head_unknown_response();
    }
    if etag_matches(&req.headers, source_etag) {
        return not_modified(source_etag);
    }
    let content_type = match source_file {
        Some(file) => match file.try_clone().await {
            Ok(mut cloned) => sniff_image_handle(&mut cloned).await,
            Err(_) => "application/octet-stream",
        },
        None => sniff_image_file(source_path).await,
    };
    cover_head_response(source_len, content_type, source_etag)
}

fn cover_head_unknown_response() -> Response {
    // A stream body has no known length, so no layer imbues a
    // content length the handler cannot determine.
    let body = Body::from_stream(futures::stream::empty::<Result<Bytes, std::io::Error>>());
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CACHE_CONTROL, COVER_CACHE_CONTROL)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn cover_head_response(length: u64, content_type: &str, etag: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, COVER_CACHE_CONTROL)
        .header(header::ETAG, etag)
        .header(header::CONTENT_LENGTH, length.to_string())
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
        touch_file_async(&cache_path).await;
        return read_cover_capped(&cache_path).await;
    }
    // Evict before rendering: on a full disk the render would fail
    // before the post-render eviction ever runs.
    if cover_eviction_due(&COVER_EVICT_NEXT) {
        evict_cover_cache(&dir).await;
    }
    let permit = acquire_cover_scale_permit(cover_scale_semaphore()).await?;
    let tmp_path = cover_tmp_path(&dir, key, size);
    let mut tmp_guard = CoverTmpGuard::new(tmp_path.clone());
    let input = source.to_string_lossy().into_owned();
    if FfmpegExecutor::new().scale_image_to_jpeg(&input, &tmp_path, size).await.is_err() {
        return None;
    }
    if tokio::fs::rename(&tmp_path, &cache_path).await.is_err() {
        return None;
    }
    tmp_guard.disarm();
    drop(tmp_guard);
    drop(permit);
    read_cover_capped(&cache_path).await
}

/// Process-wide counter for scaled-cover temp names, so two renders
/// in the same clock tick never share a temp path.
static COVER_TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn cover_tmp_path(dir: &Path, key: &str, size: u32) -> PathBuf {
    let stamp = COVER_TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    dir.join(format!("{key}-{size}.tmp-{}-{stamp}.jpg", std::process::id()))
}

/// Removes the render temp file on drop, covering failed and
/// cancelled renders. A successful rename disarms the guard, so
/// its drop runs no file removal on the renamed cache path.
struct CoverTmpGuard {
    path: Option<PathBuf>,
}

impl CoverTmpGuard {
    fn new(path: PathBuf) -> Self { Self { path: Some(path) } }

    fn disarm(&mut self) { self.path = None; }
}

impl Drop for CoverTmpGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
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
    let mut remaining = files.len();
    for (path, len, _) in &files {
        if total <= COVER_CACHE_CAP_BYTES || remaining == 0 {
            break;
        }
        if tokio::fs::remove_file(path).await.is_ok() {
            total -= len;
            remaining -= 1;
        }
    }
}

/// Touches a cache file on the blocking pool, so cache hits keep
/// the blocking open and set-times calls off the async workers.
async fn touch_file_async(path: &Path) {
    let path = path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || touch_file(&path)).await;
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
        acquire_cover_scale_permit, acquire_track_transition, acquire_track_transition_at, checked_track_file,
        checked_track_path, choose_cover, content_disposition, cover_eviction_due, estimated_content_length,
        etag_matches, open_checked_canonical, sniff_image, spawn_track_transcode, stream_plan,
        stream_plan_with_availability, track_session_token, track_virtual_id, CoverChoice, StreamPlan,
        StreamRequestParams, TranscodePlan,
    };
    use crate::api::model::AppState;
    use axum::http::{header, HeaderMap, HeaderValue};
    use std::sync::Arc;
    use tuliprox_library::library::music_index::MusicTrack;

    fn plan_track(suffix: &str, bit_rate_kbps: Option<u32>) -> MusicTrack {
        MusicTrack {
            id: Arc::from("tr-1"),
            title: Arc::from("Title"),
            artist_ids: Vec::new(),
            album_artist_ids: Vec::new(),
            album_id: 0,
            album_name: Arc::from("Album"),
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
            size_bytes: 0,
            suffix: Arc::from(suffix),
            content_type: Arc::from("audio/flac"),
            bit_rate_kbps,
            album_sort_name: None,
            disc_subtitle: None,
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
        let identity = tuliprox_session::ResolvedIdentity::Classic(fingerprint.key.clone());
        let token = track_session_token(&identity, &fingerprint, "alice", &track);
        assert_eq!(
            token,
            crate::api::api_utils::create_session_fingerprint_u64(
                &fingerprint,
                "alice",
                super::track_hash64(&track),
                false
            )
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
        let state = state_with_library_root(dir.path(), &lib, true);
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

    fn state_with_library_root(dir: &std::path::Path, lib: &std::path::Path, follow_symlinks: bool) -> Arc<AppState> {
        let config = tuliprox_core::model::Config {
            storage_dir: dir.to_string_lossy().into_owned(),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let mut stored = (*state.app_config.config.load_full()).clone();
        stored.library = Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: lib.to_string_lossy().into_owned(),
                follow_symlinks,
                content_type: shared::model::LibraryContentType::Music,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        });
        state.app_config.config.store(Arc::new(stored));
        state
    }

    async fn read_handle(file: &tokio::fs::File) -> Vec<u8> {
        use tokio::io::AsyncReadExt as _;
        let mut cloned = file.try_clone().await.expect("handle clones");
        let mut bytes = Vec::new();
        cloned.read_to_end(&mut bytes).await.expect("handle reads");
        bytes
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checked_file_open_refuses_a_symlink_swapped_in_after_the_check() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&lib).expect("lib dir");
        let real = lib.join("song.mp3");
        std::fs::write(&real, b"audio").expect("song writes");
        let foreign = dir.path().join("foreign.mp3");
        std::fs::write(&foreign, b"secret").expect("foreign writes");
        let state = state_with_library_root(dir.path(), &lib, false);
        let canonical = tokio::fs::canonicalize(&real).await.expect("canonical real");

        let checked = checked_track_file(&state, &real.to_string_lossy()).await.expect("regular file opens");
        assert!(checked.metadata.is_file());
        assert_eq!(checked.metadata.len(), 5);
        assert_eq!(read_handle(&checked.file).await, b"audio");

        // Replace the canonical file with a symlink to outside the
        // root: the no-follow open fails where a plain open reads
        // the foreign file.
        std::fs::remove_file(&real).expect("remove real song");
        std::os::unix::fs::symlink(&foreign, &real).expect("swap in a symlink");
        assert!(open_checked_canonical(&canonical, true).await.is_none(), "O_NOFOLLOW refuses the swapped link");
        let (plain, _meta) = open_checked_canonical(&canonical, false).await.expect("plain open follows the link");
        assert_eq!(read_handle(&plain).await, b"secret", "the unfollowed mode shows what the flag prevents");
        assert!(
            checked_track_file(&state, &real.to_string_lossy()).await.is_none(),
            "the swapped canonical path now escapes the root check"
        );
        assert!(checked_track_file(&state, &lib.to_string_lossy()).await.is_none(), "a directory is not a track file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checked_file_follows_symlinks_under_a_follow_root() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&lib).expect("lib dir");
        let real = lib.join("song.mp3");
        std::fs::write(&real, b"audio").expect("song writes");
        let link = lib.join("link.mp3");
        std::os::unix::fs::symlink(&real, &link).expect("symlink writes");
        let state = state_with_library_root(dir.path(), &lib, true);
        let checked = checked_track_file(&state, &link.to_string_lossy()).await.expect("follow root opens the link");
        assert!(checked.metadata.is_file());
        assert_eq!(read_handle(&checked.file).await, b"audio");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checked_file_rejects_a_fifo_without_blocking() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&lib).expect("lib dir");
        let fifo = lib.join("fifo.mp3");
        let fifo_text = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("fifo path");
        let created = unsafe { libc::mkfifo(fifo_text.as_ptr(), 0o644) };
        assert_eq!(created, 0, "fifo creation succeeds");
        let real = lib.join("song.mp3");
        std::fs::write(&real, b"audio").expect("song writes");
        let state = state_with_library_root(dir.path(), &lib, false);

        let opened = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            checked_track_file(&state, &fifo.to_string_lossy()),
        )
        .await;
        assert!(opened.is_ok(), "opening a fifo must not block");
        assert!(opened.unwrap().is_none(), "a fifo is not a track file");

        let checked = checked_track_file(&state, &real.to_string_lossy()).await.expect("regular file opens");
        assert!(checked.metadata.is_file());
        assert_eq!(read_handle(&checked.file).await, b"audio", "reads on the opened handle still work");
    }

    fn wav_fixture_bytes() -> Vec<u8> {
        // One second of a 440 Hz sine, 16-bit mono PCM at 8000 Hz.
        let sample_rate = 8000u32;
        let mut data = Vec::with_capacity(sample_rate as usize * 2);
        for index in 0..sample_rate {
            let seconds = f64::from(index) / f64::from(sample_rate);
            let value = (seconds * 440.0 * 2.0 * std::f64::consts::PI).sin();
            #[allow(clippy::cast_possible_truncation)]
            let sample = (value * 16_000.0) as i16;
            data.extend_from_slice(&sample.to_le_bytes());
        }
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
    async fn transcode_keeps_the_checked_handle_after_the_path_is_swapped_for_a_fifo() {
        use tokio::io::AsyncReadExt as _;
        if !tuliprox_core::utils::ffmpeg::FfmpegExecutor::new().check_ffmpeg_availability().await {
            return;
        }
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&lib).expect("lib dir");
        let real = lib.join("song.wav");
        std::fs::write(&real, wav_fixture_bytes()).expect("song writes");
        let state = state_with_library_root(dir.path(), &lib, false);
        let checked = checked_track_file(&state, &real.to_string_lossy()).await.expect("regular file opens");
        // Swap the pathname after the check, as a raced replacement
        // during the guard and permit waits would: reopening the
        // pathname would now open the fifo, the kept handle still
        // reads the checked song.
        std::fs::remove_file(&real).expect("remove real song");
        let fifo_text = std::ffi::CString::new(real.to_string_lossy().as_bytes()).expect("fifo path");
        assert_eq!(unsafe { libc::mkfifo(fifo_text.as_ptr(), 0o644) }, 0, "fifo creation succeeds");
        let plan = TranscodePlan {
            codec: "libmp3lame",
            container: "mp3",
            content_type: "audio/mpeg",
            bit_rate_kbps: 64,
            time_offset_secs: 0.25,
            estimate_content_length: false,
        };
        let mut process = spawn_track_transcode(checked, &real.to_string_lossy(), &plan)
            .await
            .expect("transcode spawns from the checked handle");
        let mut output = Vec::new();
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(10), process.stdout.read_to_end(&mut output)).await;
        assert!(outcome.is_ok(), "transcode finishes without opening the fifo");
        outcome.expect("read completes").expect("transcode output reads");
        assert!(output.len() > 100, "transcoded output is present: {} bytes", output.len());
        assert!(output.starts_with(b"ID3") || output[0] == 0xFF, "mp3 header is present");
    }

    #[test]
    fn etag_matching_accepts_weak_and_list_values() {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"other\", W/\"mine-1\""));
        assert!(etag_matches(&headers, "\"mine-1\""));
        assert!(!etag_matches(&headers, "\"other-2\""));
        assert!(!etag_matches(&HeaderMap::new(), "\"mine-1\""));
    }

    #[test]
    fn cover_cache_control_is_private_no_cache() {
        use axum::response::IntoResponse as _;
        let ok = super::image_response(Vec::new(), "image/png", "\"e-1\"").into_response();
        assert_eq!(
            ok.headers().get(header::CACHE_CONTROL).expect("cache control").to_str().expect("ascii"),
            "private, no-cache"
        );
        let not_modified = super::not_modified("\"e-1\"").into_response();
        assert_eq!(
            not_modified.headers().get(header::CACHE_CONTROL).expect("cache control").to_str().expect("ascii"),
            "private, no-cache"
        );
    }

    #[test]
    fn disposition_uses_native_path_file_name() {
        let mut path = std::path::PathBuf::new();
        path.push("music");
        path.push("Café ♫");
        path.push("Halo (Live).mp3");
        assert_eq!(
            content_disposition(&path.to_string_lossy()),
            "attachment; filename=\"Halo (Live).mp3\"; filename*=UTF-8''Halo%20%28Live%29.mp3"
        );
    }

    #[tokio::test]
    async fn scaled_cover_evicts_cache_before_rendering_on_a_miss() {
        use crate::library::MetadataStorage;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        let covers = storage.covers_dir();
        std::fs::create_dir_all(&covers).expect("covers dir");
        let make_sparse = |name: &str, age_secs: u64| {
            let path = covers.join(name);
            let file = std::fs::File::create(&path).expect("cover file writes");
            file.set_len(300 * 1024 * 1024).expect("sparse cover sized");
            let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            file.set_times(std::fs::FileTimes::new().set_modified(modified)).expect("cover time set");
            path
        };
        let oldest = make_sparse("old-cover.jpg", 7200);
        let newest = make_sparse("new-cover.jpg", 0);
        *super::COVER_EVICT_NEXT.lock().expect("evict lock") = None;

        let rendered =
            super::scaled_cover(&storage, std::path::Path::new("/nonexistent/source.png"), "missingkey", 64).await;
        assert!(rendered.is_none());
        assert!(!oldest.exists(), "eviction must run before the failed render");
        assert!(newest.exists());
    }

    #[test]
    fn cover_choice_tests_the_chosen_representation_etag() {
        let with_inm = |etag: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag).expect("etag header"));
            headers
        };
        let scaled = || Some((vec![1, 2, 3], "\"k-32\"".to_string()));
        assert_eq!(
            choose_cover(&with_inm("\"k-32\""), scaled(), "\"k-0\""),
            CoverChoice::NotModified("\"k-32\"".to_string())
        );
        assert_eq!(
            choose_cover(&with_inm("\"k-0\""), scaled(), "\"k-0\""),
            CoverChoice::Scaled(vec![1, 2, 3], "\"k-32\"".to_string())
        );
        // Gate timeout chooses the original, so a scaled ETag no
        // longer answers 304; the original is served instead.
        assert_eq!(choose_cover(&with_inm("\"k-32\""), None, "\"k-0\""), CoverChoice::Original);
        assert_eq!(
            choose_cover(&with_inm("\"k-0\""), None, "\"k-0\""),
            CoverChoice::NotModified("\"k-0\"".to_string())
        );
        assert_eq!(choose_cover(&HeaderMap::new(), None, "\"k-0\""), CoverChoice::Original);
    }

    #[tokio::test(start_paused = true)]
    async fn transition_acquire_at_deadline_times_out() {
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
        let identity = tuliprox_session::ResolvedIdentity::Classic(fingerprint.key.clone());
        let token = track_session_token(&identity, &fingerprint, "alice", &track);
        let first = acquire_track_transition(&state, "alice", &token).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        assert!(acquire_track_transition_at(&state, "alice", &token, deadline).await.is_none());
        drop(first);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        assert!(acquire_track_transition_at(&state, "alice", &token, deadline).await.is_some());
    }

    #[test]
    fn plan_unknown_bit_rate_with_limit_transcodes_at_the_cap() {
        let track = plan_track("flac", None);
        assert_eq!(stream_plan(&track, &plan_params(Some(128), None), true), mp3_plan(128));
        assert_eq!(stream_plan(&track, &plan_params(Some(128), Some("mp3")), true), mp3_plan(128));
        assert_eq!(stream_plan_with_availability(&track, &plan_params(Some(128), None), true, false), StreamPlan::Raw);
        assert_eq!(stream_plan(&track, &plan_params(Some(128), None), false), StreamPlan::Raw);
        assert_eq!(stream_plan(&track, &plan_params(None, None), true), StreamPlan::Raw);
        assert_eq!(stream_plan(&track, &plan_params(Some(128), Some("raw")), true), StreamPlan::Raw);
    }

    #[test]
    fn session_token_distinguishes_32bit_colliding_paths() {
        let fingerprint = crate::auth::Fingerprint::from_headers_and_addr(
            &HeaderMap::new(),
            std::net::SocketAddr::from(([127, 0, 0, 1], 12345)),
        );
        let identity = tuliprox_session::ResolvedIdentity::Classic(fingerprint.key.clone());
        let mut first = plan_track("flac", Some(900));
        first.path = Arc::from("/music/track-522789.flac");
        let mut second = plan_track("flac", Some(900));
        second.path = Arc::from("/music/track-739192.flac");
        assert_eq!(track_virtual_id(&first), track_virtual_id(&second));
        assert_ne!(
            track_session_token(&identity, &fingerprint, "alice", &first),
            track_session_token(&identity, &fingerprint, "alice", &second)
        );
    }

    #[tokio::test]
    async fn track_stream_setup_uses_the_identity_resolved_before_the_gate() {
        use super::super::auth::SubsonicUser;
        use crate::model::{ConfigTarget, ProxyUserCredentials};
        use shared::model::ClusterFlags;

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
        let req = super::super::SubsonicRequest {
            state: Arc::clone(&state),
            params: super::super::params::SubsonicParams::from_query_and_body(Some("id=tr-1"), None),
            web_adapter: false,
            user: None,
            index: Arc::new(tuliprox_library::library::music_index::MusicIndex::empty()),
            view: crate::api::model::MusicView::build(
                Arc::new(tuliprox_library::library::music_index::MusicIndex::empty()),
                Arc::new(crate::api::model::TargetMusicSet::default()),
            ),
            headers: HeaderMap::new(),
            fingerprint: fingerprint.clone(),
            method: axum::http::Method::GET,
        };
        let mut credentials = ProxyUserCredentials::default();
        credentials.username = "alice".to_string();
        credentials.max_connections = 5;
        credentials.output_clusters = ClusterFlags::all();
        let user = SubsonicUser {
            username: "alice".to_string(),
            credentials: Arc::new(credentials),
            target: Arc::new(ConfigTarget {
                managed_channels: Vec::new(),
                curation: None,
                id: 1,
                enabled: true,
                name: "main".to_string(),
                options: None,
                sort: None,
                filter: shared::foundation::Filter::default().into(),
                output: Vec::new(),
                rename: None,
                mapping_ids: None,
                mapping: Arc::new(arc_swap::ArcSwapOption::new(None)),
                favourites: None,
                processing_order: shared::model::ProcessingOrder::default(),
                execution_plan: crate::model::TargetExecutionPlan::default(),
                watch: None,
                use_memory_cache: true,
            }),
            key: "alice".to_string(),
            epoch: 0,
        };
        let track = plan_track("mp3", Some(128));

        // The request resolves header-less before its transition gate...
        let identity = req.state.active_users.resolve_identity("alice", &fingerprint).await;
        assert_eq!(identity, tuliprox_session::ResolvedIdentity::Classic(fingerprint.key.clone()));
        // ...a header request binds an id while this request waits...
        let with_header = fingerprint.clone().with_tp_session_id(Some(Arc::from("start-1")));
        assert_eq!(
            req.state.active_users.resolve_identity("alice", &with_header).await,
            tuliprox_session::ResolvedIdentity::Tp("start-1".to_string())
        );
        // ...and the setup still builds the token of the resolved identity.
        let expected = track_session_token(&identity, &fingerprint, "alice", &track);
        let setup = super::track_stream_setup(&req, &track, &user, std::path::Path::new("/music/song.mp3"), &identity)
            .await
            .expect("setup resolves");
        assert_eq!(setup.token, expected);
    }

    #[tokio::test]
    async fn cover_cache_sole_oversize_file_is_evicted() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let file_path = dir.path().join("only-cover.jpg");
        let file = std::fs::File::create(&file_path).expect("cover file writes");
        file.set_len(super::COVER_CACHE_CAP_BYTES + 1).expect("sparse cover sized");
        drop(file);
        super::evict_cover_cache(dir.path()).await;
        assert!(!file_path.exists(), "a sole oversize cache file must be evicted");
    }

    #[tokio::test]
    async fn scaled_cover_rejects_oversize_cache_file() {
        use crate::library::MetadataStorage;
        let dir = tempfile::TempDir::new().expect("temp dir");
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        let covers = storage.covers_dir();
        std::fs::create_dir_all(&covers).expect("covers dir");
        let cache_path = covers.join("bigkey-32.jpg");
        let file = std::fs::File::create(&cache_path).expect("cache file writes");
        file.set_len(20 * 1024 * 1024 + 1).expect("sparse cache sized");
        drop(file);
        let rendered =
            super::scaled_cover(&storage, std::path::Path::new("/nonexistent/source.png"), "bigkey", 32).await;
        assert!(rendered.is_none(), "an oversize cache file must not be served");
    }

    #[tokio::test]
    async fn head_raw_response_answers_with_the_handle_size() {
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
        let req = super::super::SubsonicRequest {
            state,
            params: super::super::params::SubsonicParams::from_query_and_body(Some("id=tr-1"), None),
            web_adapter: false,
            user: None,
            index: Arc::new(tuliprox_library::library::music_index::MusicIndex::empty()),
            view: crate::api::model::MusicView::build(
                Arc::new(tuliprox_library::library::music_index::MusicIndex::empty()),
                Arc::new(crate::api::model::TargetMusicSet::default()),
            ),
            headers: HeaderMap::new(),
            fingerprint,
            method: axum::http::Method::HEAD,
        };
        let track = plan_track("mp3", Some(128));
        let present = dir.path().join("song.mp3");
        std::fs::write(&present, b"12345").expect("song writes");
        let file = tokio::fs::File::open(&present).await.expect("song opens");
        let size = file.metadata().await.expect("handle metadata").len();
        let response = super::head_raw_response(&req, &track, size, false);
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).expect("length header"), "5");
    }

    #[test]
    fn resolve_cover_prefers_each_tracks_own_custom_cover() {
        use shared::model::LibraryContentType;
        use std::collections::BTreeMap;
        use tuliprox_library::library::{
            music_index::{MusicCover, MusicIndex, MusicScanDir},
            MediaMetadata, MetadataCacheEntry, MusicMetadata, TrackMetadataOverride,
        };

        let entry = |path: &str, title: &str| {
            MetadataCacheEntry::new(
                path.to_string(),
                1,
                1,
                MediaMetadata::Music(MusicMetadata {
                    title: title.to_string(),
                    artist: "Artist".to_string(),
                    album: "Album".to_string(),
                    album_artist: Some("Artist".to_string()),
                    ..MusicMetadata::default()
                }),
            )
        };
        let entries = vec![
            entry("/music/Album/01.mp3", "One"),
            entry("/music/Album/02.mp3", "Two"),
            entry("/music/Album/03.mp3", "Three"),
        ];
        let mut overrides: BTreeMap<String, TrackMetadataOverride> = BTreeMap::new();
        overrides.insert(
            "/music/Album/01.mp3".to_string(),
            TrackMetadataOverride { cover_file: Some("cover-a.jpg".to_string()), ..Default::default() },
        );
        overrides.insert(
            "/music/Album/02.mp3".to_string(),
            TrackMetadataOverride { cover_file: Some("cover-b.jpg".to_string()), ..Default::default() },
        );
        let dirs = vec![MusicScanDir {
            path: "/music".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }];
        let index = Arc::new(MusicIndex::build_with_deezer_and_overrides(
            &entries,
            &dirs,
            "",
            &tuliprox_library::library::DeezerArtwork::default(),
            &overrides,
        ));
        assert_eq!(index.tracks().len(), 3);
        let visible =
            Arc::new(crate::api::model::TargetMusicSet::new(index.tracks().iter().map(|track| track.id.to_string())));
        let view = crate::api::model::MusicView::build(Arc::clone(&index), visible);
        let by_title = |title: &str| -> String {
            index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
        };
        assert_eq!(
            super::resolve_cover(&view, &by_title("One")),
            Some(MusicCover::Custom(Arc::from("cover-a.jpg"))),
            "a track id must return that track's own custom cover"
        );
        assert_eq!(super::resolve_cover(&view, &by_title("Two")), Some(MusicCover::Custom(Arc::from("cover-b.jpg"))));
        let album_cover = index.albums()[0].cover.clone();
        assert_eq!(
            super::resolve_cover(&view, &by_title("Three")),
            album_cover,
            "a track without a custom cover falls back to the album cover"
        );

        let track_of =
            |title: &str| index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track");
        let one = track_of("One");
        assert_eq!(
            super::super::model::track_child_view(&view, one, None).cover_art.as_deref(),
            Some(one.id.as_ref()),
            "a custom-cover track advertises its own id as the cover id"
        );
        let two = track_of("Two");
        assert_eq!(super::super::model::track_child_view(&view, two, None).cover_art.as_deref(), Some(two.id.as_ref()));
        assert_ne!(one.id, two.id);
        let three = track_of("Three");
        assert_eq!(
            super::super::model::track_child_view(&view, three, None).cover_art.as_deref(),
            Some(index.albums()[0].id.as_ref()),
            "a track without a custom cover advertises the album cover id"
        );
    }

    #[test]
    fn cover_tmp_paths_are_unique_per_render() {
        let dir = std::path::Path::new("/covers");
        let first = super::cover_tmp_path(dir, "key", 32);
        let second = super::cover_tmp_path(dir, "key", 32);
        assert_ne!(first, second);
        assert!(first.starts_with(dir));
    }

    #[tokio::test]
    async fn cover_tmp_guard_disarm_keeps_the_renamed_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = super::cover_tmp_path(dir.path(), "key", 32);
        std::fs::write(&path, b"renamed").expect("temp cover writes");
        let mut guard = super::CoverTmpGuard::new(path.clone());
        guard.disarm();
        drop(guard);
        assert_eq!(std::fs::read(&path).expect("renamed cover reads"), b"renamed");
    }

    #[tokio::test]
    async fn cover_tmp_guard_removes_file_on_drop() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = super::cover_tmp_path(dir.path(), "key", 32);
        std::fs::write(&path, b"partial").expect("temp cover writes");
        drop(super::CoverTmpGuard::new(path.clone()));
        assert!(!path.exists(), "a dropped render guard removes its temp file");
    }

    #[tokio::test]
    async fn touch_file_async_updates_modified_time() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("cached.jpg");
        std::fs::write(&path, b"cover").expect("cache file writes");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = std::fs::File::create(&path).expect("cache file writes");
        file.set_times(std::fs::FileTimes::new().set_modified(old)).expect("cache time set");
        drop(file);
        let before = std::time::SystemTime::now();
        super::touch_file_async(&path).await;
        let modified = std::fs::metadata(&path).expect("cache metadata").modified().expect("modified time");
        assert!(modified >= before, "modified time moves to the touch instant");
    }
}
