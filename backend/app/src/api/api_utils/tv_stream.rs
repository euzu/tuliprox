//! Local TV channel streams for the live routes.
//!
//! A channel item carries a `tvchannel://` URL in its original item
//! URL. The M3U and Xtream handlers route it here instead of the
//! provider path: user admission counts the viewer once (the HLS
//! session covers playlist polls and segment fetches), the channel
//! supervisor runs one shared encoder, and the media playlist
//! rewrites its segments to sealed tokens of the local HLS token
//! route. MPEG-TS requests (`.ts`, the `HDHomeRun` tune shape
//! included) stream the one shared remuxer of the channel: the TS
//! viewer joins the same viewer session as an HLS viewer, and
//! dropping the response drops its fan-out reader at once. TS
//! requests never reach a provider either.

use super::{
    activate_session_before_stream_open_with_playback_id, effective_playback_id_for_user, get_hls_session_ttl_secs,
    mark_response_as_uncompressed, resolve_token_for_route, tp_link_for_session_token, SessionActivationRequest,
};
use crate::{
    api::{
        endpoints::hls_api::hls_admission_failure_manifest_response,
        model::{AppState, BoxedProviderStream, TvPlaylistTarget, TvTsListener, TvWatchError, TV_RETRY_AFTER_SECS},
    },
    auth::Fingerprint,
    model::{ConfigInput, ConfigTarget, ProxyUserCredentials},
    processing::parser::hls::HlsResourceToken,
};
use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Response, StatusCode},
    response::IntoResponse,
};
use futures::stream::{unfold, StreamExt};
use shared::model::{
    tv_channel_id_from_url, ConnectFailureReason, PlaylistItemType, StreamChannel, UserConnectionPermission,
};
#[cfg(test)]
use std::path::Path;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio_util::io::ReaderStream;
use tuliprox_channels::FanoutError;

/// Resolves the channel id of a playlist item, when the item is a
/// channel item. The decision never reads the mappable `url`: a
/// target mapping may rewrite it in either direction. It requires
/// the `tv_channel` source input plus a `tvchannel://` original
/// item URL (the frozen `input_url`, falling back to `url`), the
/// same way radio stations route on their source input, not their
/// mapped URL.
pub(crate) fn tv_channel_id_for(input: &ConfigInput, original_url: &str) -> Option<String> {
    if !input.input_type.is_tv_channel() {
        return None;
    }
    tv_channel_id_from_url(original_url).map(str::to_string)
}

/// Parses the sealed payload of a local TV token: `tvchannel://`
/// plus the channel id, optionally followed by `/` and one segment
/// name. Anything else is not a TV resource.
pub(crate) fn tv_channel_from_sealed_url(url: &str) -> Option<(String, Option<String>)> {
    let rest = url.strip_prefix("tvchannel://")?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        Some((channel_id, segment_name)) if !channel_id.is_empty() => {
            Some((channel_id.to_string(), Some(segment_name.to_string())))
        }
        _ => Some((rest.to_string(), None)),
    }
}

/// Whether `channel_id` names a channel of `input`, which must be a
/// `tv_channel` input.
fn tv_channel_belongs_to_input(input: &ConfigInput, channel_id: &str) -> bool {
    input.input_type.is_tv_channel()
        && shared::model::parse_tv_channel_id(channel_id).is_some_and(|(input_name, _)| input_name == *input.name)
}

pub(crate) fn unavailable_response(retry_after_secs: u64) -> Response<Body> {
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// Admission exhaustion for a TS listen: the 503 pair plus the rejection
/// marker, so clients can tell it apart from a post-admission watch
/// failure that answers the same pair without the marker.
fn admission_exhausted_response(retry_after_secs: u64) -> Response<Body> {
    let mut response = unavailable_response(retry_after_secs);
    response
        .headers_mut()
        .insert(shared::model::HEADER_TULIPROX_REJECTION, HeaderValue::from_static("admission_rejected"));
    response
}

/// True when `session` is a provisional grace session of the very request
/// at hand: same input and virtual id, and not exhausted. The session token
/// names only the device and the virtual id, so the same token can reach a
/// second input inside the grace window; that session belongs to the first
/// input and must not shortcut the second admission.
fn provisional_session_matches(session: &tuliprox_session::UserSession, provider: &str, virtual_id: u32) -> bool {
    matches!(
        session.lifecycle,
        crate::api::model::PlaybackLifecycle::GraceActive
            | crate::api::model::PlaybackLifecycle::PendingProvider { .. }
    ) && session.provider.as_ref() == provider
        && session.virtual_id == virtual_id
        && session.permission != UserConnectionPermission::Exhausted
}

/// True when an exhausted admission still belongs to a live
/// session that stays counted, so the request continues as
/// Allowed like a fresh request would.
async fn exhausted_may_reopen(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    playback_session_token: Option<&str>,
    provider: &str,
    virtual_id: u32,
) -> bool {
    user.max_connections > 0
        && match playback_session_token {
            Some(session_token) => {
                // A provisional grace session of this request keeps its
                // window open: the admission recount sees an uncounted
                // PendingProvider at the limit and would resolve the
                // window early.
                let provisional = app_state
                    .active_users
                    .get_user_session(&user.username, session_token)
                    .await
                    .is_some_and(|session| provisional_session_matches(&session, provider, virtual_id));
                provisional
                    || app_state
                        .active_users
                        .connection_permission_for_session(
                            &user.username,
                            user.max_connections,
                            user.soft_connections,
                            session_token,
                        )
                        .await
                        != UserConnectionPermission::Exhausted
            }
            None => false,
        }
}

/// The fan-out body of one TS viewer. The listener value stays in
/// the stream state, so dropping the body drops its guard and
/// releases the remuxer subscription at once. Each chunk refreshes
/// the viewer last-seen time, so a long play never reaches the
/// idle expiry that releases silent HLS sessions.
struct TvTsBody {
    listener: TvTsListener,
    deadline: Option<tokio::time::Instant>,
}

/// Releases the viewer session this request created when the request
/// ends before the stream owns it. The counted session exists before
/// the channel wait, so a dropped handler future would otherwise keep
/// the slot until the idle timeout. Termination is fenced by identity:
/// a replacement session under the same token stays untouched. The
/// guard disarms once the playlist answered or the TS listener owns
/// the session.
///
/// Activation publishes the identity it created into the guard
/// before its next suspension point. Until that publish, the guard
/// owns nothing: a request cancelled before creating a session
/// terminates nothing on drop, so it can never end the session of a
/// same-token retry by inferring ownership from a later lookup. A
/// session that already stood before activation (a follow-up poll
/// of a shared session) stays untouched either way. The guard owns
/// the playback transition guard: the drop task carries it through
/// its termination, so a same-token retry can only be admitted
/// after the session this request created ended.
struct TvViewerSessionGuard {
    app_state: Arc<AppState>,
    username: String,
    session_token: String,
    owned: Option<tuliprox_session::SessionIdentity>,
    armed: bool,
    transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl TvViewerSessionGuard {
    fn new(
        app_state: &Arc<AppState>,
        username: &str,
        session_token: &str,
        transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Self {
        Self {
            app_state: Arc::clone(app_state),
            username: username.to_string(),
            session_token: session_token.to_string(),
            owned: None,
            armed: false,
            transition_guard,
        }
    }

    /// Points the guard at the resolved session token.
    fn retarget(&mut self, session_token: &str) { self.session_token = session_token.to_string(); }

    /// Records the identity of the session this request created,
    /// before any later suspension point of the activation.
    fn note_created(&mut self, identity: Option<tuliprox_session::SessionIdentity>) {
        if let Some(identity) = identity {
            self.owned = Some(identity);
            self.armed = true;
        }
    }

    /// Records the activation outcome in place. A session this request
    /// created stays armed by identity; a reused session disarms, so a
    /// cancelled follow-up poll never ends the shared session.
    fn activate_completed(&mut self, created: bool, identity: Option<tuliprox_session::SessionIdentity>) {
        if created {
            self.owned = identity;
            self.armed = identity.is_some();
        } else {
            self.owned = None;
            self.armed = false;
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.owned = None;
    }

    fn armed_identity(&self) -> Option<tuliprox_session::SessionIdentity> { self.armed.then_some(self.owned).flatten() }
}

/// Builds the viewer guard of one entry request. Without a playback
/// token there is no session to protect and the guard stays off.
fn tv_viewer_guard(
    app_state: &Arc<AppState>,
    username: &str,
    session_token: Option<&str>,
    transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> TvViewerSessionGuard {
    TvViewerSessionGuard::new(app_state, username, session_token.unwrap_or(""), transition_guard)
}

impl Drop for TvViewerSessionGuard {
    fn drop(&mut self) {
        // The transition guard moves into the termination task:
        // it stays held until this request's session ended, so a
        // same-token retry admitted right after this drop reads
        // (and keeps) a session created after the termination.
        let transition_guard = self.transition_guard.take();
        if let Some(identity) = self.armed_identity() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let app_state = Arc::clone(&self.app_state);
                let username = self.username.clone();
                let session_token = self.session_token.clone();
                handle.spawn(async move {
                    let _transition_guard = transition_guard;
                    app_state.active_users.terminate_session_if_identity(&username, &session_token, identity).await;
                });
            }
        }
    }
}

pub(crate) fn tv_ts_body_stream(listener: TvTsListener) -> BoxedProviderStream {
    tv_ts_body_stream_until(listener, None)
}

/// TS body with a hard delivery deadline: the stream ends when
/// the deadline passes, even between chunks. Used by the admin
/// preview, whose signed grant bounds one connection's lifetime
/// exactly like it bounds new requests.
/// Runs one touch under the delivery deadline: the deadline
/// bounds the wait itself, and a touch that completes at or
/// after it still reports no delivery.
async fn touch_before_deadline<F>(deadline: Option<tokio::time::Instant>, touch: F) -> bool
where
    F: std::future::Future<Output = bool>,
{
    match deadline {
        Some(deadline) => {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            match tokio::time::timeout_at(deadline, touch).await {
                Ok(touched) => touched && tokio::time::Instant::now() < deadline,
                Err(_) => false,
            }
        }
        None => touch.await,
    }
}

pub(crate) fn tv_ts_body_stream_until(
    listener: TvTsListener,
    deadline: Option<tokio::time::Instant>,
) -> BoxedProviderStream {
    unfold(TvTsBody { listener, deadline }, |mut body| async move {
        if body.deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return None;
        }
        let received = match body.deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, body.listener.reader.recv()).await {
                Ok(received) => received,
                Err(_) => return None,
            },
            None => body.listener.reader.recv().await,
        };
        match received {
            Ok(Some(chunk)) => {
                let deadline = body.deadline;
                if !touch_before_deadline(deadline, body.listener.touch()).await {
                    return None;
                }
                Some((Ok(chunk.data), body))
            }
            // A lagged listener ends here, exactly like a closed fan-out.
            Ok(None) | Err(FanoutError::Lagged) => None,
        }
    })
    .boxed()
}

static TS_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Serves one TV channel MPEG-TS request: joins the viewer to the
/// shared encoder and the shared remuxer, counts the user session
/// once like an HLS viewer, and streams fan-out chunks at
/// `video/mp2t`. Admission exhaustion and transcode saturation
/// answer 503 with `Retry-After`; a TS client has no manifest to
/// read a failure from.
#[allow(clippy::too_many_arguments)]
async fn tv_ts_response_guarded(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    pli: StreamChannel,
    channel_id: &str,
    req_headers: &HeaderMap,
    input: &ConfigInput,
    user: &ProxyUserCredentials,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    playback_session_token: Option<&str>,
    request_class: Option<super::PlaybackRequestClass>,
    granted_grace_mode: Option<crate::api::model::GraceMode>,
    transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
) -> Response<Body> {
    let connection_permission = if connection_permission == UserConnectionPermission::Exhausted {
        if !exhausted_may_reopen(app_state, user, playback_session_token, input.name.as_ref(), pli.virtual_id).await {
            return admission_exhausted_response(TV_RETRY_AFTER_SECS);
        }
        UserConnectionPermission::Allowed
    } else {
        connection_permission
    };
    let mut owned_token = match playback_session_token {
        Some(token) => token.to_string(),
        None => format!("ts:{}:{}", pli.virtual_id, TS_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)),
    };
    let guard_token = if playback_session_token.is_some() { Some(owned_token.as_str()) } else { None };
    let mut session_guard = tv_viewer_guard(app_state, &user.username, guard_token, transition_guard);
    if playback_session_token.is_some() {
        if let Ok((created, identity, token)) = activate_tv_viewer_session(
            fingerprint,
            app_state,
            &pli,
            req_headers,
            input,
            user,
            connection_permission,
            connection_kind,
            &owned_token,
            request_class,
            granted_grace_mode,
            &mut session_guard,
        )
        .await
        {
            owned_token = token;
            session_guard.retarget(&owned_token);
            session_guard.activate_completed(created, identity);
        } else {
            // Activation already cleaned up its own session:
            // the guard must not fire for a later retry. The
            // activation rejection answers with the admission
            // marker, unlike a post-admission watch failure.
            session_guard.disarm();
            return admission_exhausted_response(TV_RETRY_AFTER_SECS);
        }
    }
    let viewer_ttl = Duration::from_secs(get_hls_session_ttl_secs(app_state));
    let mut listener = match app_state.tv.watch_ts(app_state, channel_id, &owned_token, viewer_ttl).await {
        Ok(listener) => listener,
        Err(error) => {
            if let Some(identity) = session_guard.armed_identity() {
                app_state.active_users.terminate_session_if_identity(&user.username, &owned_token, identity).await;
                session_guard.disarm();
            }
            return watch_failure_response(&error);
        }
    };
    if playback_session_token.is_some() {
        listener.set_session_owner(Arc::clone(app_state), user.username.clone(), fingerprint.addr).await;
        session_guard.disarm();
    }
    let stream = tv_ts_body_stream(listener);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    mark_response_as_uncompressed(&mut response);
    response
}

pub(crate) fn playlist_response(text: String) -> Response<Body> {
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/vnd.apple.mpegurl"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    response
}

pub(crate) fn watch_failure_response(error: &TvWatchError) -> Response<Body> {
    match error {
        TvWatchError::UnknownChannel => StatusCode::NOT_FOUND.into_response(),
        other => unavailable_response(other.retry_after_secs()),
    }
}

/// Serves an already-open segment handle. Opening under the
/// origin run check (see `bound_segment_handle`) makes the
/// streamed bytes belong to the validated run even when a
/// restart replaces the directory entry afterwards.
pub(crate) fn serve_segment_handle(file: tokio::fs::File) -> Response<Body> {
    let mut response = Response::new(Body::from_stream(ReaderStream::new(file)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    // A segment index restarts with the channel directory
    // on every server start, so a cached copy must never
    // be replayed as the new run segment of the same name.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// Applies the post-registration activation of an admitted TV
/// viewer session: an `Allowed` admission becomes counted at once,
/// a `GracePeriod` admission stays provisional until its grace
/// window resolves (see [`spawn_tv_grace_resolution`]).
async fn apply_admission_activation(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    session_token: &str,
    created_identity: Option<tuliprox_session::SessionIdentity>,
    permission: UserConnectionPermission,
) -> bool {
    let limits_enabled = app_state.app_config.config.load().user_access_control
        && (user.max_connections > 0 || user.soft_connections > 0);
    if !limits_enabled {
        return true;
    }
    match permission {
        // The fenced create leaves a Prepared session, so an
        // Allowed admission still needs its counted activation.
        // The counted mark rechecks capacity in the same write-lock
        // section that increments it: a placeholder admitted
        // against a slot another viewer claimed in between stays
        // uncounted and reports failure here.
        UserConnectionPermission::Allowed => {
            // One identity-fenced write on the identity this request
            // created commits the capacity check, the kind increment,
            // and Active/Allowed together; a replacement incarnation
            // on the same token commits nothing.
            let Some(created_identity) = created_identity else {
                return false;
            };
            return app_state
                .active_users
                .try_mark_active_within_capacity(
                    &user.username,
                    session_token,
                    created_identity,
                    user.max_connections,
                    user.soft_connections,
                )
                .await;
        }
        UserConnectionPermission::GracePeriod => {
            // The grace timer arms only for the incarnation this
            // request created; a replaced or ended session fails here.
            let Some(created_identity) = created_identity else {
                return false;
            };
            let Some(session) = app_state.active_users.get_user_session(&user.username, session_token).await else {
                return false;
            };
            if session.identity() != created_identity {
                return false;
            }
            if let Some(fence) = grace_fence_for(&session.lifecycle, session.transition_version) {
                spawn_tv_grace_resolution(
                    Arc::clone(app_state),
                    user.username.clone(),
                    session_token.to_string(),
                    created_identity,
                    fence,
                );
            }
        }
        UserConnectionPermission::Exhausted => {}
    }
    true
}

/// The fence of one provisional session at arming time.
fn grace_fence_for(
    lifecycle: &crate::api::model::PlaybackLifecycle,
    transition_version: u64,
) -> Option<tuliprox_session::GraceResolutionFence> {
    match lifecycle {
        crate::api::model::PlaybackLifecycle::GraceActive => {
            Some(tuliprox_session::GraceResolutionFence::GraceActive(transition_version))
        }
        crate::api::model::PlaybackLifecycle::PendingProvider { data } => {
            Some(tuliprox_session::GraceResolutionFence::PendingProvider { version: data.version, transition_version })
        }
        _ => None,
    }
}

/// Resolves one grace-admitted TV viewer session when its grace
/// window closes. The identity and fence captured here at spawn
/// time travel with the timer; the resolution itself (capacity
/// check including soft slots, then the transition) commits in one
/// session write-lock section under the user's stored limits, so a
/// timer of an ended or replaced session cannot resolve the
/// session that now owns the token.
fn spawn_tv_grace_resolution(
    app_state: Arc<AppState>,
    username: String,
    session_token: String,
    identity: tuliprox_session::SessionIdentity,
    fence: tuliprox_session::GraceResolutionFence,
) {
    let period_millis = app_state.get_grace_options().period_millis;
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(period_millis)).await;
            app_state.active_users.resolve_grace_at_timeout(&username, &session_token, identity, fence).await;
        });
    }
}

/// Builds the admission failure manifest of one activation.
async fn tv_admission_failure_response(
    app_state: &Arc<AppState>,
    fingerprint: &Fingerprint,
    user: &ProxyUserCredentials,
    pli: &StreamChannel,
    input: &ConfigInput,
    req_headers: &HeaderMap,
) -> Box<Response<Body>> {
    Box::new(
        hls_admission_failure_manifest_response(
            app_state,
            fingerprint,
            user,
            pli.clone(),
            input.name.clone(),
            req_headers,
            ConnectFailureReason::UserConnectionsExhausted,
        )
        .await
        .into_response(),
    )
}

/// Activates and counts the viewer session of one entry request.
/// Activation reserves the slot (the same step a local-file stream
/// takes before its first byte); the counted lease is taken through
/// the grace commit so the viewer holds one slot from the first
/// playlist on, across playlist polls and segment fetches, until
/// the idle timeout releases it. An exhausted activation answers
/// the admission failure manifest.
#[allow(clippy::too_many_arguments)]
#[expect(clippy::too_many_lines, reason = "Viewer activation, session creation and counted lease share one flow.")]
async fn activate_tv_viewer_session(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    pli: &StreamChannel,
    req_headers: &HeaderMap,
    input: &ConfigInput,
    user: &ProxyUserCredentials,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    session_token: &str,
    request_class: Option<super::PlaybackRequestClass>,
    granted_grace_mode: Option<crate::api::model::GraceMode>,
    session_guard: &mut TvViewerSessionGuard,
) -> Result<(bool, Option<tuliprox_session::SessionIdentity>, String), Box<Response<Body>>> {
    let resolved_token = resolve_token_for_route(
        app_state,
        fingerprint,
        &user.username,
        pli.virtual_id,
        session_token,
        PlaylistItemType::LiveHls.uses_socket_bound_session(),
    )
    .await;
    let session_token = resolved_token.as_str();
    let existing_session = app_state.active_users.get_and_update_user_session(&user.username, session_token).await;
    let existed_before = existing_session.is_some();
    // A provisional session of this very request already owns its grace
    // fence and timer. A follow-up poll only touches its timestamp:
    // re-running admission would bump the fence, re-arm the timer past
    // the connection limit, or resolve the still-open window as
    // exhausted. A provisional session of another input or virtual id
    // (the token names neither) falls through to full activation, so
    // its playlist is never sealed with this request's token route
    // rejecting every segment.
    if let Some(session) = &existing_session {
        if provisional_session_matches(session, input.name.as_ref(), pli.virtual_id)
            && connection_permission != UserConnectionPermission::Exhausted
        {
            return Ok((false, Some(session.identity()), resolved_token.clone()));
        }
    }
    let socket_bound = PlaylistItemType::LiveHls.uses_socket_bound_session();
    let playback_id = effective_playback_id_for_user(&app_state.app_config.config.load(), user, req_headers);
    let activation = activate_session_before_stream_open_with_playback_id(
        app_state,
        SessionActivationRequest {
            fingerprint,
            input,
            user,
            session_token,
            request_class,
            virtual_id: shared::model::VirtualId::new(pli.virtual_id),
            item_type: pli.item_type,
            stream_url: &pli.url,
            connection_permission,
            connection_kind,
            granted_grace_mode,
            socket_bound,
        },
        playback_id,
    )
    .await;
    let activated_token = activation.session_token.clone();
    let session_token = activated_token.as_str();
    if activation.admission.permission() == UserConnectionPermission::Exhausted {
        // Only a placeholder this activation inserted may end here:
        // a reused placeholder belongs to the request that created
        // it, never to this failing follow-up.
        if activation.placeholder_created {
            session_guard.note_created(activation.placeholder_identity);
            match activation.placeholder_identity {
                Some(identity) => {
                    app_state.active_users.terminate_session_if_identity(&user.username, session_token, identity).await;
                }
                None => {
                    app_state.active_users.terminate_session(&user.username, session_token).await;
                }
            }
            session_guard.disarm();
        }
        return Err(tv_admission_failure_response(app_state, fingerprint, user, pli, input, req_headers).await);
    }
    let (tp_session_id, classic_fallback_token) = tp_link_for_session_token(fingerprint, session_token, socket_bound);
    let params = crate::api::model::CreateUserSessionParams {
        user,
        session_token,
        virtual_id: pli.virtual_id,
        provider: input.name.as_ref(),
        stream_url: &pli.url,
        addr: &fingerprint.addr,
        client_ip: &fingerprint.client_ip,
        connection_permission: activation.admission.permission(),
        connection_kind: activation.admission.kind().or(Some(connection_kind)),
        socket_bound,
        tp_session_id,
        classic_fallback_token,
    };
    let placeholder_created = activation.placeholder_created;
    let has_placeholder = activation.placeholder_identity.is_some();
    let mut created_token: Option<String> = None;
    let created_identity = if let Some(identity) = activation.placeholder_identity {
        // Publish before the registration suspension, but only for
        // a placeholder this request inserted: a cancel here ends
        // exactly that placeholder, never a reused live session.
        if placeholder_created {
            session_guard.retarget(session_token);
            session_guard.note_created(Some(identity));
        }
        // A rejected fenced registration means the placeholder
        // was evicted or superseded while activation ran. The
        // token may belong to a newer incarnation by now, so
        // fail the activation without touching that session.
        let registered = app_state
            .active_users
            .create_user_session_checked_with_playback_id(params, Some((identity, None)), playback_id)
            .await;
        if registered.is_none() {
            return Err(tv_admission_failure_response(app_state, fingerprint, user, pli, input, req_headers).await);
        }
        registered.map(|(token, session_identity)| {
            created_token = Some(token);
            session_identity
        })
    } else {
        // Checked creation returns its identity: no lookup suspension before publishing.
        let created =
            app_state.active_users.create_user_session_checked_with_playback_id(params, None, playback_id).await;
        let identity = created.map(|(token, identity)| {
            created_token = Some(token);
            identity
        });
        if !existed_before {
            if let Some(token) = &created_token {
                session_guard.retarget(token);
            }
            session_guard.note_created(identity);
        }
        identity
    };
    let created_token = created_token.unwrap_or_else(|| activated_token.clone());
    let session_token = created_token.as_str();
    if !apply_admission_activation(app_state, user, session_token, created_identity, activation.admission.permission())
        .await
    {
        // Capacity closed between admission and the counted mark.
        // End only the session this request created; a reused
        // session stays with the request that owns it.
        if let Some(identity) = session_guard.armed_identity() {
            app_state.active_users.terminate_session_if_identity(&user.username, session_token, identity).await;
            session_guard.disarm();
        }
        return Err(tv_admission_failure_response(app_state, fingerprint, user, pli, input, req_headers).await);
    }
    let session_created = if has_placeholder { placeholder_created } else { !existed_before };
    Ok((session_created, created_identity, created_token))
}

/// Headers-only answer of a HEAD probe on a TV entry or token
/// route. A HEAD request must not activate a viewer session,
/// create an admission placeholder ahead of the guarded entry, or
/// start the channel encoder or remuxer.
pub(crate) fn tv_head_response(is_hls_request: bool) -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if is_hls_request { "application/vnd.apple.mpegurl" } else { "video/mp2t" }),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    mark_response_as_uncompressed(&mut response);
    response
}

/// Headers-only answer of a HEAD probe on a TV entry route: the
/// channel must still exist, but no viewer session is touched and
/// the encoder does not start.
pub(crate) async fn tv_entry_head_response(
    app_state: &Arc<AppState>,
    channel_id: &str,
    is_hls_request: bool,
) -> Response<Body> {
    if app_state.tv.channel(channel_id).await.is_some() {
        tv_head_response(is_hls_request)
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

/// Serves one TV channel entry request. HLS requests admit the
/// viewer as one HLS session, join the channel supervisor, wait
/// for the first segments, and answer the rewritten media
/// playlist. Non-HLS requests (`.ts`, the `HDHomeRun` tune shape
/// included) stream the shared channel remuxer instead.
#[allow(clippy::too_many_arguments)]
#[expect(clippy::too_many_lines, reason = "TV entry admission, activation and playlist watch share one flow.")]
pub(crate) async fn tv_stream_response_guarded(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    pli: StreamChannel,
    channel_id: &str,
    req_headers: &HeaderMap,
    input: &ConfigInput,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    playback_session_token: Option<&str>,
    request_class: Option<super::PlaybackRequestClass>,
    granted_grace_mode: Option<crate::api::model::GraceMode>,
    transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    is_hls_request: bool,
    is_head: bool,
) -> impl IntoResponse + Send {
    // The caller resolved the channel from data a mapping cannot
    // change; never re-derive it from the mappable channel URL.
    if !input.input_type.is_tv_channel() {
        return StatusCode::NOT_FOUND.into_response();
    }
    // A HEAD probe answers with headers only: it must not activate
    // a viewer or start the channel encoder.
    if is_head {
        return tv_entry_head_response(app_state, channel_id, is_hls_request).await;
    }
    if !is_hls_request {
        return tv_ts_response_guarded(
            fingerprint,
            app_state,
            pli,
            channel_id,
            req_headers,
            input,
            user,
            connection_permission,
            connection_kind,
            playback_session_token,
            request_class,
            granted_grace_mode,
            transition_guard,
        )
        .await;
    }

    // A session that may reopen past the limit continues as
    // Allowed, the same decision a fresh request would get.
    let connection_permission = if connection_permission == UserConnectionPermission::Exhausted {
        if !exhausted_may_reopen(app_state, user, playback_session_token, input.name.as_ref(), pli.virtual_id).await {
            return hls_admission_failure_manifest_response(
                app_state,
                fingerprint,
                user,
                pli,
                input.name.clone(),
                req_headers,
                ConnectFailureReason::UserConnectionsExhausted,
            )
            .await;
        }
        UserConnectionPermission::Allowed
    } else {
        connection_permission
    };

    let mut session_guard = tv_viewer_guard(app_state, &user.username, playback_session_token, transition_guard);
    let mut resolved_session_token: Option<String> = playback_session_token.map(str::to_string);
    if let Some(session_token) = playback_session_token {
        match activate_tv_viewer_session(
            fingerprint,
            app_state,
            &pli,
            req_headers,
            input,
            user,
            connection_permission,
            connection_kind,
            session_token,
            request_class,
            granted_grace_mode,
            &mut session_guard,
        )
        .await
        {
            Ok((created, identity, token)) => {
                session_guard.retarget(&token);
                resolved_session_token = Some(token);
                session_guard.activate_completed(created, identity);
            }
            Err(response) => {
                // Activation already cleaned up its own session:
                // the guard must not fire for a later retry.
                session_guard.disarm();
                return *response;
            }
        }
    }

    let session_token = resolved_session_token.as_deref().unwrap_or("");
    let base_url = app_state.app_config.get_user_server_info(user).map_or_else(String::new, |info| info.get_base_url());
    let target_ref = TvPlaylistTarget {
        base_url: &base_url,
        user,
        target_id: target.id,
        input_id: input.id,
        virtual_id: pli.virtual_id,
        session_token,
    };
    let viewer_ttl = Duration::from_secs(get_hls_session_ttl_secs(app_state));
    match app_state
        .tv
        .watch(app_state, channel_id, session_token, viewer_ttl, crate::api::model::TV_PLAYLIST_WAIT, &target_ref)
        .await
    {
        Ok(text) => {
            session_guard.disarm();
            playlist_response(text)
        }
        Err(error) => {
            if let Some(identity) = session_guard.armed_identity() {
                if let Some(session_token) = resolved_session_token.as_deref() {
                    app_state.active_users.terminate_session_if_identity(&user.username, session_token, identity).await;
                    session_guard.disarm();
                }
            }
            watch_failure_response(&error)
        }
    }
}

/// Serves one sealed TV token of the HLS token route: a segment
/// file of the shared origin, or a playlist refresh for a manifest
/// shaped payload. The path credentials were already validated by
/// the route; the sealed session token must name a live viewer
/// session of this stream, or the segment stays unfetchable.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn tv_token_response(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    user: &Arc<ProxyUserCredentials>,
    target: &Arc<ConfigTarget>,
    input: &Arc<ConfigInput>,
    virtual_id: u32,
    decoded: &HlsResourceToken,
    is_head: bool,
) -> Response<Body> {
    let Some((channel_id, segment_name)) = tv_channel_from_sealed_url(&decoded.url) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // Sealed URLs also come from rewritten provider playlists. Only a
    // token resolved to a tv_channel input may reach a channel, and
    // only a channel of that same input.
    if !tv_channel_belongs_to_input(input, &channel_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(session_token) = decoded.session_token.as_deref() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    // A HEAD probe runs the same read-only checks but touches
    // nothing: no session timestamp, no http activity, no viewer.
    let session = if is_head {
        app_state.active_users.get_user_session(&user.username, session_token).await
    } else {
        app_state.active_users.get_and_update_user_session(&user.username, session_token).await
    };
    let Some(session) = session else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if session.virtual_id != virtual_id || session.permission == UserConnectionPermission::Exhausted {
        return StatusCode::FORBIDDEN.into_response();
    }
    // The session must have been admitted for this very input: a
    // sealed token replayed from another provider's playlist names
    // a live session of that provider, never of this channel input.
    if session.provider.as_ref() != input.name.as_ref() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_head {
        app_state.connection_manager.touch_http_activity(&user.username, &session.token, &fingerprint.addr).await;
    }

    let Some(channel) = app_state.tv.channel(&channel_id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(segment_name) = segment_name {
        {
            let Some(origin) = channel.current_origin().await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Some(file) = origin.bound_segment_handle(&segment_name).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if is_head {
                return tv_head_response(false);
            }
            channel.touch_viewer(session_token).await;
            serve_segment_handle(file)
        }
    } else if is_head {
        tv_head_response(true)
    } else {
        let base_url =
            app_state.app_config.get_user_server_info(user).map_or_else(String::new, |info| info.get_base_url());
        let target_ref = TvPlaylistTarget {
            base_url: &base_url,
            user,
            target_id: target.id,
            input_id: input.id,
            virtual_id,
            session_token,
        };
        let viewer_ttl = Duration::from_secs(get_hls_session_ttl_secs(app_state));
        match app_state
            .tv
            .watch(app_state, &channel_id, session_token, viewer_ttl, crate::api::model::TV_PLAYLIST_WAIT, &target_ref)
            .await
        {
            Ok(text) => playlist_response(text),
            Err(error) => watch_failure_response(&error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::model::FakeTvInstances,
        auth::Fingerprint,
        model::{Config, ConfigInput, ConfigTarget, ProxyUserCredentials},
    };
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;
    use shared::{
        model::{
            InputType, PlaylistItem, PlaylistItemHeader, PlaylistItemType, StreamChannel, XtreamCluster,
            XtreamPlaylistItem,
        },
        utils::Internable,
    };

    fn input(input_type: InputType) -> ConfigInput {
        ConfigInput { name: Arc::from("test-tv"), input_type, ..ConfigInput::default() }
    }

    fn xtream_record(url: &str, input_url: &str) -> XtreamPlaylistItem {
        XtreamPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader { url: url.intern(), input_url: input_url.intern(), ..Default::default() },
        })
    }

    #[test]
    fn channel_whose_url_a_mapping_rewrote_still_resolves() {
        let record = xtream_record("https://rewritten.example/prime.m3u8", "tvchannel://test-tv::Prime");
        assert_eq!(record.url.as_ref(), "https://rewritten.example/prime.m3u8", "mapping rewrote the target url");
        assert_eq!(
            tv_channel_id_for(&input(InputType::TvChannel), record.override_source_url()),
            Some("test-tv::Prime".to_string()),
            "the frozen original url keeps the channel routable"
        );
    }

    #[test]
    fn unmapped_channel_resolves_from_its_url() {
        let record = xtream_record("tvchannel://test-tv::Prime", "");
        assert_eq!(
            tv_channel_id_for(&input(InputType::TvChannel), record.override_source_url()),
            Some("test-tv::Prime".to_string())
        );
    }

    #[test]
    fn live_item_mapped_to_a_tv_url_never_resolves() {
        let mapped = xtream_record("tvchannel://test-tv::Prime", "https://provider.example/live/ch1.ts");
        assert_eq!(mapped.override_source_url().as_ref(), "https://provider.example/live/ch1.ts");
        assert_eq!(tv_channel_id_for(&input(InputType::M3u), mapped.override_source_url()), None);

        let unmapped_tv_url = xtream_record("tvchannel://test-tv::Prime", "");
        assert_eq!(tv_channel_id_for(&input(InputType::M3u), unmapped_tv_url.override_source_url()), None);

        let provider_original = xtream_record("https://rewritten.example/ch1", "https://provider.example/live/ch1.ts");
        assert_eq!(tv_channel_id_for(&input(InputType::TvChannel), provider_original.override_source_url()), None);
    }

    #[test]
    fn sealed_channel_must_belong_to_the_resolved_tv_input() {
        let channel = shared::model::tv_channel_id("test-tv", "Prime");
        assert!(tv_channel_belongs_to_input(&input(InputType::TvChannel), &channel));
        assert!(!tv_channel_belongs_to_input(&input(InputType::M3u), &channel), "provider input");
        assert!(!tv_channel_belongs_to_input(&input(InputType::Xtream), &channel), "provider input");
        let other = shared::model::tv_channel_id("other-tv", "Prime");
        assert!(!tv_channel_belongs_to_input(&input(InputType::TvChannel), &other), "channel of another input");
        assert!(!tv_channel_belongs_to_input(&input(InputType::TvChannel), "test-tv"), "not a channel id");
    }

    #[test]
    fn sealed_url_parsing_matrix() {
        assert_eq!(
            tv_channel_from_sealed_url("tvchannel://test-tv::Prime/seg-000001.ts"),
            Some(("test-tv::Prime".to_string(), Some("seg-000001.ts".to_string())))
        );
        assert_eq!(
            tv_channel_from_sealed_url("tvchannel://test-tv::Prime"),
            Some(("test-tv::Prime".to_string(), None))
        );
        assert_eq!(tv_channel_from_sealed_url("https://provider.example/seg.ts"), None);
        assert_eq!(tv_channel_from_sealed_url("tvchannel://"), None);
        assert_eq!(tv_channel_from_sealed_url(""), None);
    }

    fn test_target(name: &str) -> ConfigTarget {
        ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: name.to_string(),
            options: None,
            sort: None,
            filter: shared::foundation::Filter::default().into(),
            output: Vec::new(),
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(arc_swap::ArcSwapOption::default()),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        }
    }

    fn tv_channel_config() -> crate::model::TvChannel {
        crate::model::TvChannel {
            name: Arc::from("Prime"),
            schedule: vec![crate::model::TvScheduleItem {
                filter: None,
                order: shared::model::TvOrder::Chronological,
                mode: crate::model::TvMode::Flood,
                start: crate::model::TvStart::Dynamic,
                ..Default::default()
            }],
            ..crate::model::TvChannel::default()
        }
    }

    fn test_user(max_connections: u32) -> ProxyUserCredentials {
        let mut user = ProxyUserCredentials::default();
        user.username = "tv-alice".to_string();
        user.password = "tv-secret".to_string();
        user.max_connections = max_connections;
        user
    }

    fn stream_channel() -> StreamChannel {
        StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-tv"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-tv"),
            title: Arc::from("Prime"),
            url: Arc::from("tvchannel://test-tv::Prime"),
            ..StreamChannel::default()
        }
    }

    fn tv_test_state(temp: &Path) -> (Arc<AppState>, Arc<ConfigTarget>, Arc<ConfigInput>) {
        let config = Config {
            storage_dir: temp.to_string_lossy().into_owned(),
            backup_dir: Some(temp.join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        (state, Arc::new(test_target("test")), tv_input)
    }

    fn fingerprint(port: u16) -> Fingerprint { fingerprint_key("fp", port) }

    fn fingerprint_key(key: &str, port: u16) -> Fingerprint {
        Fingerprint::new(key.into(), "127.0.0.1".into(), format!("127.0.0.1:{port}").parse().expect("addr"))
    }

    async fn entry_response(
        state: &Arc<AppState>,
        target: &ConfigTarget,
        tv_input: &ConfigInput,
        user: &ProxyUserCredentials,
        fp: &Fingerprint,
        permission: UserConnectionPermission,
        is_hls: bool,
    ) -> axum::response::Response {
        entry_response_with_grace(state, target, tv_input, user, fp, permission, None, is_hls).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn entry_response_with_grace(
        state: &Arc<AppState>,
        target: &ConfigTarget,
        tv_input: &ConfigInput,
        user: &ProxyUserCredentials,
        fp: &Fingerprint,
        permission: UserConnectionPermission,
        grace_mode: Option<crate::api::model::GraceMode>,
        is_hls: bool,
    ) -> axum::response::Response {
        let fp = fp.clone();
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        tv_stream_response_guarded(
            &fp,
            state,
            stream_channel(),
            "test-tv::Prime",
            &HeaderMap::default(),
            tv_input,
            target,
            user,
            permission,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            grace_mode,
            None,
            is_hls,
            false,
        )
        .await
        .into_response()
    }

    fn segment_token(playlist: &str) -> String {
        playlist
            .lines()
            .find(|line| line.contains("/hls/"))
            .and_then(|line| line.rsplit('/').next())
            .expect("segment token present")
            .to_string()
    }

    async fn body_text(response: axum::response::Response) -> String {
        let bytes = response.into_body().collect().await.expect("body collects").to_bytes();
        String::from_utf8(bytes.to_vec()).expect("utf8 body")
    }

    /// Reads at least `minimum` bytes from a live TS body and
    /// returns the body alive, so drop timing stays testable.
    async fn read_prefix(mut body: axum::body::Body, minimum: usize) -> (Vec<u8>, axum::body::Body) {
        let mut bytes = Vec::new();
        while bytes.len() < minimum {
            let frame = tokio::time::timeout(Duration::from_secs(15), body.frame())
                .await
                .expect("body frame arrives in time")
                .expect("body frame is readable")
                .expect("body does not end early");
            if let Some(data) = frame.data_ref() {
                bytes.extend_from_slice(data);
            }
        }
        (bytes, body)
    }

    #[tokio::test]
    async fn entry_playlist_counts_one_session_per_viewer_and_segments_require_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 3);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);

        // First viewer: playlist with sealed segment URIs, one start.
        let first = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55101),
            UserConnectionPermission::Allowed,
            true,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers().get("content-type").expect("ct"), "application/vnd.apple.mpegurl");
        assert_eq!(first.headers().get("cache-control").expect("cc"), "private, no-cache");
        let playlist = body_text(first).await;
        assert!(playlist.contains("#EXTINF:4.000,"), "{playlist}");
        assert!(playlist.contains("/hls/tv-alice/tv-secret/1/"), "segment URIs carry route auth: {playlist}");
        assert_eq!(instances.pipeline(0).starts(), 1);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "viewer counts once");

        // Playlist poll of the same session: still one connection.
        let poll = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55101),
            UserConnectionPermission::Allowed,
            true,
        )
        .await;
        assert_eq!(poll.status(), StatusCode::OK);
        let _ = body_text(poll).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "poll reuses the session");
        assert_eq!(instances.pipeline(0).starts(), 1);

        // A segment from the playlist serves only with the session.
        let token = segment_token(&playlist);
        let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &token,
        )
        .expect("segment token decodes");
        assert!(
            decoded.url.starts_with("tvchannel://test-tv::Prime/r") && decoded.url.ends_with("-seg-000000.ts"),
            "segment URL is bound to its encoder run: {}",
            decoded.url
        );
        let fp = fingerprint(55101);
        let segment =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, false).await;
        assert_eq!(segment.status(), StatusCode::OK);
        assert_eq!(segment.headers().get("content-type").expect("ct"), "video/mp2t");
        let bytes = segment.into_body().collect().await.expect("segment collects").to_bytes();
        assert_eq!(bytes.as_ref(), b"segment-bytes");

        // A token sealed for an unknown session is refused.
        let foreign = crate::processing::parser::hls::create_hls_resource_token(
            &state.get_encrypt_secret(),
            Some("fp|tv-alice|42|foreign"),
            "tvchannel://test-tv::Prime/seg-000000.ts",
            Some(crate::processing::parser::hls::HlsResourceKind::Media),
            None,
            None,
        );
        let decoded_foreign = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &foreign,
        )
        .expect("foreign token decodes");
        let refused =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded_foreign, false)
                .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);

        // Traversal and missing segments answer 404 with a live session.
        for sealed_url in ["tvchannel://test-tv::Prime/../seg-000000.ts", "tvchannel://test-tv::Prime/seg-000099.ts"] {
            let sealed = crate::processing::parser::hls::create_hls_resource_token(
                &state.get_encrypt_secret(),
                decoded.session_token.as_deref(),
                sealed_url,
                Some(crate::processing::parser::hls::HlsResourceKind::Media),
                None,
                None,
            );
            let decoded_sealed = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
                &state.get_encrypt_secret(),
                &sealed,
            )
            .expect("sealed token decodes");
            let missing =
                tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded_sealed, false)
                    .await;
            assert_eq!(missing.status(), StatusCode::NOT_FOUND, "{sealed_url}");
        }

        // Ending the HLS session ends segment access.
        let session_token = decoded.session_token.clone().expect("session token");
        assert!(state.active_users.terminate_session(&user.username, &session_token).await);
        let ended =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, false).await;
        assert_eq!(ended.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn ts_stream_counts_once_starts_one_remuxer_and_releases_on_disconnect() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let channel =
            state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);

        let response = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55201),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get("content-type").expect("ct"), "video/mp2t");
        assert_eq!(response.headers().get("cache-control").expect("cc"), "private, no-cache");
        let (prefix, body) = read_prefix(response.into_body(), 752).await;
        assert_eq!(prefix.first(), Some(&0x47), "sync byte first");
        assert_eq!(prefix.get(188), Some(&0x47), "sync byte at packet spacing");
        assert_eq!(prefix.get(376), Some(&0x47), "sync byte at the next chunk");
        // Six seeded chunks with a lead of two open at chunk four.
        assert_eq!(prefix.get(4), Some(&4), "lead starts two chunks before the head");
        assert_eq!(prefix.get(376 + 4), Some(&5));
        assert_eq!(instances.ts_pipeline(0).starts(), 1, "one remuxer start");
        assert_eq!(instances.pipeline(0).starts(), 1, "one encoder start");
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "TS viewer counts once");

        drop(body);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && instances.supervisor(0).subscriber_count().await == 0
                && channel.viewer_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0, "disconnect releases the remuxer");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "disconnect releases the encoder viewer");
        assert_eq!(channel.viewer_count().await, 0);
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "disconnect releases user slot");
        assert_eq!(instances.ts_pipeline(0).starts(), 1, "no extra remuxer start");
    }

    #[tokio::test]
    async fn two_ts_viewers_share_one_remuxer_and_disconnect_leaves_the_other() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let channel =
            state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);

        let first = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55211),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let (prefix_first, body_first) = read_prefix(first.into_body(), 376).await;
        assert_eq!(prefix_first.first(), Some(&0x47));
        assert_eq!(prefix_first.get(4), Some(&4));

        let second = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("fp-other-device", 55212),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(second.status(), StatusCode::OK);
        let (prefix_second, body_second) = read_prefix(second.into_body(), 376).await;
        assert_eq!(prefix_second.first(), Some(&0x47));
        assert_eq!(prefix_second.get(4), Some(&4));

        assert_eq!(instances.ts_pipeline(0).starts(), 1, "one remuxer for both viewers");
        assert_eq!(instances.pipeline(0).starts(), 1, "one encoder for both viewers");
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 2);
        assert_eq!(channel.viewer_count().await, 2);
        assert_eq!(state.active_users.user_connections(&user.username).await, 2);

        drop(body_first);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 1
                && instances.supervisor(0).subscriber_count().await == 1
                && channel.viewer_count().await == 1
                && state.active_users.user_connections(&user.username).await == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1, "the other viewer keeps the remuxer");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1, "the other viewer keeps the encoder");
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        assert_eq!(instances.ts_pipeline(0).starts(), 1, "still one remuxer start");

        drop(body_second);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && instances.supervisor(0).subscriber_count().await == 0
                && channel.viewer_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
        assert_eq!(channel.viewer_count().await, 0);
        assert_eq!(state.active_users.user_connections(&user.username).await, 0);
    }

    #[tokio::test]
    async fn two_ts_streams_on_one_session_count_one_viewer_and_release_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let channel =
            state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55261);

        let first =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, false).await;
        assert_eq!(first.status(), StatusCode::OK);
        let (_prefix, body_first) = read_prefix(first.into_body(), 376).await;
        let second =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, false).await;
        assert_eq!(second.status(), StatusCode::OK);
        let (_prefix, body_second) = read_prefix(second.into_body(), 376).await;

        assert_eq!(instances.ts_pipeline(0).starts(), 1, "one remuxer for both streams");
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 2, "both streams subscribe");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1, "one encoder viewer for the session");
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "one counted session");

        drop(body_first);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);
        assert_eq!(
            instances.supervisor(0).subscriber_count().await,
            1,
            "the session viewer stays for the second stream"
        );
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        drop(body_second);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && instances.supervisor(0).subscriber_count().await == 0
                && channel.viewer_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "last stream releases the session viewer");
        assert_eq!(channel.viewer_count().await, 0);
        assert_eq!(state.active_users.user_connections(&user.username).await, 0);
    }

    #[tokio::test]
    async fn ts_disconnect_frees_connection_slot_for_next_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);

        let first = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55271),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let (_prefix, body_first) = read_prefix(first.into_body(), 376).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        // Concurrent second device is rejected (Exhausted at endpoint or activation).
        let rejected = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("fp-second", 55272),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        drop(body_first);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 0);

        let next = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("fp-second", 55272),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(next.status(), StatusCode::OK);
        let (_prefix, body_next) = read_prefix(next.into_body(), 376).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        drop(body_next);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn ts_then_hls_on_same_session_keeps_viewer_when_ts_disconnects() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let channel =
            state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);
        let fp = fingerprint(55281);

        let ts_resp =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, false).await;
        assert_eq!(ts_resp.status(), StatusCode::OK);
        let (_prefix, body_ts) = read_prefix(ts_resp.into_body(), 376).await;

        let hls_resp =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, true).await;
        assert_eq!(hls_resp.status(), StatusCode::OK);
        let _ = body_text(hls_resp).await;

        drop(body_ts);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::task::yield_now().await;
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0, "remuxer unsubscribes");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1, "HLS viewer keeps encoder");
        assert_eq!(channel.viewer_count().await, 1, "HLS viewer remains in channel");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "HLS session stays counted");
    }

    #[tokio::test]
    async fn ts_long_play_keeps_session_alive_past_hls_ttl() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            ..Config::default()
        };
        config.reverse_proxy = Some(crate::model::ReverseProxyConfig {
            resource_rewrite_disabled: false,
            rewrite_secret: [0; 16],
            resource_retry: crate::model::ResourceRetryConfig::default(),
            disabled_header: None,
            stream: Some(crate::model::StreamConfig { hls_session_ttl_secs: 3, ..Default::default() }),
            cache: None,
            rate_limit: None,
            geoip: None,
            stream_history: None,
            qos_aggregation: None,
            hls_cache: None,
            hls_origin_telemetry: None,
        });
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let target = Arc::new(test_target("test"));
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let channel =
            state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);

        let response = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55291),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let (_prefix, mut body) = read_prefix(response.into_body(), 376).await;

        let fanout = instances.ts_pipeline(0).fanout();
        for marker in 10u8..14 {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let mut pkt = vec![0xFFu8; 188];
            pkt[0] = 0x47;
            pkt[1] = 0x40;
            pkt[3] = 0x10;
            pkt[4] = marker;
            fanout.write(bytes::Bytes::from([pkt.clone(), pkt].concat()), None);
            let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
                .await
                .expect("frame")
                .expect("some")
                .expect("ok");
            assert!(!frame.data_ref().expect("bytes").is_empty());
        }
        // Past the 3 s hls_session_ttl_secs, the viewer and user slot stay alive.
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        drop(body);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 0);
    }

    #[tokio::test]
    async fn ts_body_deadline_ends_delivery_at_the_grant_expiry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config { storage_dir: temp.path().to_string_lossy().into_owned(), ..Config::default() };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let _channel =
            state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;

        let listener = state
            .tv
            .watch_ts(&state, "test-tv::Prime", "viewer-deadline", Duration::from_secs(60))
            .await
            .expect("ts listener joins");
        let body = tv_ts_body_stream_until(listener, Some(tokio::time::Instant::now()));
        let collected =
            tokio::time::timeout(Duration::from_secs(2), body.collect::<Vec<_>>()).await.expect("body ends at once");
        assert!(collected.is_empty(), "no chunk may be delivered after the grant deadline");
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0, "ending the body releases the remuxer");
    }

    #[tokio::test]
    async fn ts_saturated_answers_503_and_starts_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            library: Some(crate::model::LibraryConfig {
                enabled: false,
                scan_directories: Vec::new(),
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: true,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: "Local Movies".intern(),
                    series_category: "Local Series".intern(),
                    music_category: "Music".intern(),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 0,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        state.tv.sync(&state).await;
        let target = test_target("test");
        let user = test_user(2);
        let response = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55221),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get("retry-after").expect("retry-after"), "5");
        assert_eq!(instances.ts_pipeline(0).starts(), 0, "saturated TS starts no remuxer");
        assert_eq!(instances.pipeline(0).starts(), 0, "saturated TS starts no encoder");
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "saturated TS takes no session");
    }

    #[tokio::test]
    async fn ts_exhausted_answers_503_and_takes_no_extra_slot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);

        let first = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55231),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        assert_eq!(instances.ts_pipeline(0).starts(), 1);

        let second = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("fp-other-device", 55232),
            UserConnectionPermission::Exhausted,
            false,
        )
        .await;
        assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(second.headers().get("retry-after").expect("retry-after"), "5");
        assert_eq!(
            second.headers().get(shared::model::HEADER_TULIPROX_REJECTION).expect("admission rejection marker"),
            "admission_rejected"
        );
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "still one counted session");
        assert_eq!(instances.ts_pipeline(0).starts(), 1, "exhausted viewer starts no remuxer");
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);

        drop(first);
        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0
                && instances.supervisor(0).subscriber_count().await == 0
                && state.active_users.user_connections(&user.username).await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
        assert_eq!(state.active_users.user_connections(&user.username).await, 0);
    }

    #[tokio::test]
    async fn ts_late_admission_rejection_carries_the_marker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);

        let first = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55251),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        assert_eq!(instances.ts_pipeline(0).starts(), 1);

        // The slot is taken after admission already answered Allowed for
        // this request shape: activation rejects late and the TS answer
        // must carry the admission marker, not a plain watch failure.
        let second = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("fp-late-device", 55252),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(second.headers().get("retry-after").expect("retry-after"), "5");
        assert_eq!(
            second.headers().get(shared::model::HEADER_TULIPROX_REJECTION).expect("admission rejection marker"),
            "admission_rejected"
        );
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "still one counted session");
        assert_eq!(instances.ts_pipeline(0).starts(), 1, "late rejection starts no remuxer");
    }

    #[tokio::test]
    async fn non_tv_input_is_404_for_ts_and_hls() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let live_input =
            ConfigInput { name: Arc::from("test-tv"), input_type: InputType::M3u, ..ConfigInput::default() };
        for is_hls in [false, true] {
            let fp = fingerprint(55241);
            let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
            let refused = tv_stream_response_guarded(
                &fp,
                &state,
                stream_channel(),
                "test-tv::Prime",
                &HeaderMap::default(),
                &live_input,
                &target,
                &user,
                UserConnectionPermission::Allowed,
                crate::api::model::ConnectionKind::Normal,
                Some(token.as_str()),
                None,
                None,
                None,
                is_hls,
                false,
            )
            .await
            .into_response();
            assert_eq!(refused.status(), StatusCode::NOT_FOUND, "is_hls={is_hls}");
        }
        assert_eq!(instances.count(), 0, "non-TV input starts no channel");
        let _ = tv_input;
    }

    #[tokio::test]
    async fn saturated_transcodes_answer_503_with_retry_after() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            library: Some(crate::model::LibraryConfig {
                enabled: false,
                scan_directories: Vec::new(),
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: true,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: "Local Movies".intern(),
                    series_category: "Local Series".intern(),
                    music_category: "Music".intern(),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 0,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        // The sync applies the zero transcode permits from config.
        state.tv.sync(&state).await;
        let target = test_target("test");
        let user = test_user(2);
        let response = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55103),
            UserConnectionPermission::Allowed,
            true,
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get("retry-after").expect("retry-after"), "5");
        assert_eq!(instances.pipeline(0).starts(), 0, "saturated channel starts nothing");
    }

    #[tokio::test]
    async fn exhausted_viewer_gets_no_playlist_and_no_extra_connection() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);

        let first = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55111),
            UserConnectionPermission::Allowed,
            true,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let _ = body_text(first).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        // A second device past max_connections=1 resolves to
        // Exhausted at the endpoint; the handler answers the
        // admission failure manifest without starting a session.
        let second = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("fp-other-device", 55112),
            UserConnectionPermission::Exhausted,
            true,
        )
        .await;
        let body = body_text(second).await;
        assert!(!body.contains("#EXTINF:4.000,"), "exhausted viewer gets no channel playlist: {body}");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "still one counted session");
        assert_eq!(instances.pipeline(0).starts(), 1);
    }

    #[tokio::test]
    async fn hls_watch_failure_terminates_newly_created_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            library: Some(crate::model::LibraryConfig {
                enabled: false,
                scan_directories: Vec::new(),
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: true,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: "Local Movies".intern(),
                    series_category: "Local Series".intern(),
                    music_category: "Music".intern(),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 0,
            }),
            ..Config::default()
        };
        config.reverse_proxy = None;
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        state.tv.sync(&state).await;
        let target = test_target("test");
        let user = test_user(1);

        let response = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55120),
            UserConnectionPermission::Allowed,
            true,
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            state.active_users.user_connections(&user.username).await,
            0,
            "failed HLS watch must release the newly created user session"
        );
    }

    #[tokio::test]
    async fn ts_exhausted_user_is_rejected_before_starting_cold_encoder_and_remuxer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);

        // User already holds their single connection slot on another stream.
        let other_fp = fingerprint_key("other-stream", 55301);
        let other_token = crate::api::api_utils::create_session_fingerprint(&other_fp, &user.username, 99, false);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &other_token,
                virtual_id: 99,
                provider: "other",
                stream_url: "http://example.invalid/99.ts",
                addr: &other_fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, &other_token).await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, &other_token).await {
            state.active_users.activate_grace_active(&user.username, &other_token, version).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        let rejected = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint_key("tv-device", 55302),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(instances.count(), 0, "exhausted TS user must not build or start a cold encoder/remuxer");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    }

    #[tokio::test]
    async fn ts_watch_failure_terminates_newly_created_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        // Channel is not registered in state.tv, so watch_ts returns UnknownChannel (404).
        let user = test_user(1);
        let response = entry_response(
            &state,
            &target,
            &tv_input,
            &user,
            &fingerprint(55310),
            UserConnectionPermission::Allowed,
            false,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            state.active_users.user_connections(&user.username).await,
            0,
            "failed TS watch must release the newly created user session"
        );
    }

    fn grace_test_state(temp: &Path) -> (Arc<AppState>, Arc<ConfigTarget>, Arc<ConfigInput>) {
        let config = Config {
            storage_dir: temp.to_string_lossy().into_owned(),
            backup_dir: Some(temp.join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            reverse_proxy: Some(crate::model::ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: [0; 16],
                resource_retry: crate::model::ResourceRetryConfig::default(),
                disabled_header: None,
                stream: Some(crate::model::StreamConfig { grace_period_millis: 2000, ..Default::default() }),
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        (state, Arc::new(test_target("test")), tv_input)
    }

    async fn counted_other_session(state: &Arc<AppState>, user: &ProxyUserCredentials, port: u16, virtual_id: u32) {
        let fp = fingerprint_key("other-stream", port);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, virtual_id, false);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user,
                session_token: &token,
                virtual_id,
                provider: "other",
                stream_url: "http://example.invalid/other.ts",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, &token).await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, &token).await {
            state.active_users.activate_grace_active(&user.username, &token, version).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn grace_period_viewer_is_not_promoted_before_the_grace_window_resolves() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = grace_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;

        // Over the limit: the grace viewer must expire when the window closes.
        let user = test_user(1);
        counted_other_session(&state, &user, 55401, 99).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        let fp = fingerprint_key("tv-device", 55402);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_text(response).await;
        let session =
            state.active_users.get_user_session(&user.username, &token).await.expect("the grace viewer session exists");
        assert!(
            matches!(
                session.lifecycle,
                crate::api::model::PlaybackLifecycle::PendingProvider { .. }
                    | crate::api::model::PlaybackLifecycle::GraceActive
            ),
            "the grace viewer stays provisional until the window resolves, got {:?}",
            session.lifecycle
        );

        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..200 {
            match state.active_users.get_user_session(&user.username, &token).await {
                None => break,
                Some(session) if session.permission == UserConnectionPermission::Exhausted => break,
                Some(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        if let Some(session) = state.active_users.get_user_session(&user.username, &token).await {
            assert_eq!(
                session.permission,
                UserConnectionPermission::Exhausted,
                "over-limit grace expires at the deadline"
            );
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "only the first viewer counts");

        // Within the limit: the grace viewer activates when the window resolves.
        let mut user2 = test_user(2);
        user2.username = "tv-bob".to_string();
        counted_other_session(&state, &user2, 55403, 99).await;
        let fp2 = fingerprint_key("tv-device-2", 55404);
        let token2 = crate::api::api_utils::create_session_fingerprint(&fp2, &user2.username, 42, false);
        let response =
            entry_response(&state, &target, &tv_input, &user2, &fp2, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_text(response).await;
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..400 {
            tokio::task::yield_now().await;
            let active = state
                .active_users
                .get_user_session(&user2.username, &token2)
                .await
                .is_some_and(|session| session.lifecycle == crate::api::model::PlaybackLifecycle::Active);
            if active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let session = state.active_users.get_user_session(&user2.username, &token2).await.expect("session exists");
        assert_eq!(
            session.lifecycle,
            crate::api::model::PlaybackLifecycle::Active,
            "within-limit grace activates at the deadline"
        );
        assert_eq!(state.active_users.user_connections(&user2.username).await, 2);
    }

    #[tokio::test]
    async fn sealed_token_from_a_foreign_provider_session_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55501);
        let response =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let playlist = body_text(response).await;
        let token = segment_token(&playlist);
        let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &token,
        )
        .expect("segment token decodes");
        let session_token = decoded.session_token.clone().expect("session token sealed");
        assert!(state.active_users.terminate_session(&user.username, &session_token).await);

        // A session of a different provider replays the sealed token.
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &session_token,
                virtual_id: 42,
                provider: "evil-input",
                stream_url: "http://example.invalid/live.ts",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        let replayed =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, false).await;
        assert_eq!(replayed.status(), StatusCode::FORBIDDEN, "a foreign provider session must not reach the channel");
    }

    #[tokio::test]
    async fn playback_id_header_is_stored_on_the_tv_viewer_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let web_ui = shared::model::WebUiConfigDto {
            enabled: true,
            player_api_enabled: Some(true),
            auth: Some(shared::model::WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "test-secret".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            web_ui: Some((&web_ui).into()),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let target = test_target("test");
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let mut user = test_user(2);
        user.ui_enabled = true;
        let fp = fingerprint(55601);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let mut headers = HeaderMap::new();
        headers.insert("X-Playback-Session-Id", axum::http::HeaderValue::from_static("apple-tv-1"));
        let response = tv_stream_response_guarded(
            &fp,
            &state,
            stream_channel(),
            "test-tv::Prime",
            &headers,
            &tv_input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            true,
            false,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_text(response).await;
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("viewer session exists");
        assert_eq!(session.playback_id.as_deref(), Some("apple-tv-1"), "the header playback id reaches the session");
    }

    #[tokio::test(start_paused = true)]
    async fn evicted_ts_stream_ends_when_the_user_session_disappears() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55701);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, false).await;
        assert_eq!(response.status(), StatusCode::OK);
        let (_prefix, mut body) = read_prefix(response.into_body(), 376).await;

        assert!(state.active_users.terminate_session(&user.username, &token).await, "the kick removes the session");
        let fanout = instances.ts_pipeline(0).fanout();
        let mut packet = vec![0xFFu8; 188];
        packet[0] = 0x47;
        packet[4] = 9;
        fanout.write(bytes::Bytes::from([packet.clone(), packet].concat()), None);

        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame()).await.expect("frame arrives in time");
        assert!(frame.is_none(), "the evicted TS body ends instead of streaming on");
    }

    #[tokio::test]
    async fn ts_drop_does_not_terminate_a_reconnected_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55801);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, false).await;
        assert_eq!(response.status(), StatusCode::OK);
        let (_prefix, body) = read_prefix(response.into_body(), 376).await;

        assert!(state.active_users.terminate_session(&user.username, &token).await);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, &token).await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, &token).await {
            state.active_users.activate_grace_active(&user.username, &token, version).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        drop(body);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            state.active_users.user_connections(&user.username).await,
            1,
            "the old stream drop must not terminate the reconnected session"
        );
        assert!(state.active_users.get_user_session(&user.username, &token).await.is_some());
    }

    #[tokio::test]
    async fn cancelled_viewer_guard_before_activation_keeps_retry_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let token = "fp|tv-alice|42|retry";
        let guard = TvViewerSessionGuard::new(&state, &user.username, token, None);
        // A retry creates its session while the first request is cancelled
        // before its activation ran.
        let fp = fingerprint(55911);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        assert!(state.active_users.get_user_session(&user.username, token).await.is_some(), "retry session exists");
        drop(guard);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            state.active_users.get_user_session(&user.username, token).await.is_some(),
            "the cancelled guard must not terminate the retry session"
        );
    }

    #[tokio::test]
    async fn segment_token_from_retired_encoder_run_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 3);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55921);

        let first =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, true).await;
        assert_eq!(first.status(), StatusCode::OK);
        let playlist = body_text(first).await;
        let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &segment_token(&playlist),
        )
        .expect("segment token decodes");
        let segment_name = decoded.url.rsplit('/').next().expect("segment name in sealed url");
        assert!(
            segment_name.starts_with('r') && segment_name.ends_with("-seg-000000.ts"),
            "segment URL is bound to its encoder run: {segment_name}"
        );
        let current =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, false).await;
        assert_eq!(current.status(), StatusCode::OK);

        // A restart reuses the segment names from zero under a new run.
        state.tv.restart_channel(&state, "test-tv::Prime").await.expect("restart");
        let retired =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, false).await;
        assert_eq!(
            retired.status(),
            StatusCode::NOT_FOUND,
            "a segment URL of the retired run must not serve the new run file"
        );

        // A fresh playlist poll mints URLs of the current run again.
        let poll =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, true).await;
        assert_eq!(poll.status(), StatusCode::OK);
        let playlist = body_text(poll).await;
        let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &segment_token(&playlist),
        )
        .expect("fresh segment token decodes");
        let current =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, false).await;
        assert_eq!(current.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn head_entry_starts_no_encoder_and_counts_no_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55901);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response = tv_stream_response_guarded(
            &fp,
            &state,
            stream_channel(),
            "test-tv::Prime",
            &HeaderMap::default(),
            &tv_input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            true,
            true,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(instances.count(), 0, "HEAD builds no runtime");
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "HEAD counts no session");
    }

    #[tokio::test(start_paused = true)]
    async fn stale_grace_timer_does_not_resolve_replacement_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = grace_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);
        counted_other_session(&state, &user, 55801, 99).await;
        let fp = fingerprint_key("tv-device", 55802);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);

        let first =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(first.status(), StatusCode::OK);
        let _ = body_text(first).await;
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(state.active_users.terminate_session(&user.username, &token).await, "first viewer ends");

        let second =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(second.status(), StatusCode::OK);
        let _ = body_text(second).await;

        tokio::time::advance(Duration::from_millis(1900)).await;
        // Zero sleeps let the first timer run without letting the
        // paused clock jump to the replacement's own deadline.
        for _ in 0..50 {
            tokio::time::sleep(Duration::ZERO).await;
        }
        let session = state
            .active_users
            .get_and_update_user_session(&user.username, &token)
            .await
            .expect("replacement session exists");
        assert_ne!(
            session.permission,
            UserConnectionPermission::Exhausted,
            "stale timer of the first viewer must not expire the replacement early"
        );
        assert!(
            matches!(
                session.lifecycle,
                crate::api::model::PlaybackLifecycle::PendingProvider { .. }
                    | crate::api::model::PlaybackLifecycle::GraceActive
            ),
            "replacement stays provisional until its own window closes, got {:?}",
            session.lifecycle
        );

        tokio::time::advance(Duration::from_millis(200)).await;
        for _ in 0..400 {
            tokio::task::yield_now().await;
            let done = state
                .active_users
                .get_and_update_user_session(&user.username, &token)
                .await
                .is_some_and(|session| session.permission == UserConnectionPermission::Exhausted);
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let session = state
            .active_users
            .get_and_update_user_session(&user.username, &token)
            .await
            .expect("replacement session exists");
        assert_eq!(
            session.permission,
            UserConnectionPermission::Exhausted,
            "replacement expires when its own grace window closes over the limit"
        );
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn grace_resolution_activates_into_free_soft_slot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = grace_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let mut user = test_user(1);
        user.soft_connections = 1;
        counted_other_session(&state, &user, 55811, 99).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        let fp = fingerprint_key("tv-device", 55812);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_text(response).await;

        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..400 {
            tokio::task::yield_now().await;
            let active = state
                .active_users
                .get_user_session(&user.username, &token)
                .await
                .is_some_and(|session| session.lifecycle == crate::api::model::PlaybackLifecycle::Active);
            if active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("session exists");
        assert_eq!(
            session.lifecycle,
            crate::api::model::PlaybackLifecycle::Active,
            "a free soft slot activates the grace viewer"
        );
        assert_eq!(state.active_users.user_connections(&user.username).await, 2);
    }

    #[tokio::test]
    async fn entry_head_for_unknown_channel_is_not_found() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let fp = fingerprint(55821);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response = tv_stream_response_guarded(
            &fp,
            &state,
            stream_channel(),
            "test-tv::Prime",
            &HeaderMap::default(),
            &tv_input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            true,
            true,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "HEAD on a removed channel must not answer 200");
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "HEAD counts no session");
    }

    #[tokio::test]
    async fn token_head_validates_session_and_segment_without_touching() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(2);
        let fp = fingerprint(55911);
        let entry =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, true).await;
        assert_eq!(entry.status(), StatusCode::OK);
        let playlist = body_text(entry).await;
        let token = segment_token(&playlist);
        let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &token,
        )
        .expect("segment token decodes");
        let session_token = decoded.session_token.clone().expect("session token sealed");
        let before =
            state.active_users.get_user_session(&user.username, &session_token).await.expect("viewer session exists");

        let head =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded, true).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers().get("content-type").expect("ct"), "video/mp2t");

        let after =
            state.active_users.get_user_session(&user.username, &session_token).await.expect("viewer session exists");
        assert_eq!(after.ts, before.ts, "HEAD must not touch the viewer session");

        let bad_name = crate::processing::parser::hls::create_hls_resource_token(
            &state.get_encrypt_secret(),
            decoded.session_token.as_deref(),
            "tvchannel://test-tv::Prime/../seg-000000.ts",
            Some(crate::processing::parser::hls::HlsResourceKind::Media),
            None,
            None,
        );
        let decoded_bad = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &bad_name,
        )
        .expect("bad token decodes");
        let refused =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded_bad, true).await;
        assert_eq!(refused.status(), StatusCode::NOT_FOUND, "HEAD with an invalid segment name answers 404");

        let foreign = crate::processing::parser::hls::create_hls_resource_token(
            &state.get_encrypt_secret(),
            Some("fp|tv-alice|42|foreign"),
            "tvchannel://test-tv::Prime/seg-000000.ts",
            Some(crate::processing::parser::hls::HlsResourceKind::Media),
            None,
            None,
        );
        let decoded_foreign = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
            &state.get_encrypt_secret(),
            &foreign,
        )
        .expect("foreign token decodes");
        let refused =
            tv_token_response(&fp, &state, &Arc::new(user.clone()), &target, &tv_input, 42, &decoded_foreign, true)
                .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "HEAD with a foreign session answers 403");
    }

    #[tokio::test(start_paused = true)]
    async fn grace_instant_viewer_expires_at_original_deadline_despite_polls() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = grace_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);
        counted_other_session(&state, &user, 55921, 99).await;
        let fp = fingerprint_key("tv-device", 55922);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);

        let first = entry_response_with_grace(
            &state,
            &target,
            &tv_input,
            &user,
            &fp,
            UserConnectionPermission::GracePeriod,
            Some(crate::api::model::GraceMode::Instant),
            true,
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        let _ = body_text(first).await;
        let session =
            state.active_users.get_user_session(&user.username, &token).await.expect("the grace viewer session exists");
        assert_eq!(
            session.lifecycle,
            crate::api::model::PlaybackLifecycle::GraceActive,
            "an instant grace admission materializes as GraceActive, got {:?}",
            session.lifecycle
        );

        tokio::time::advance(Duration::from_millis(1500)).await;
        let poll =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(poll.status(), StatusCode::OK);
        let _ = body_text(poll).await;

        tokio::time::advance(Duration::from_millis(600)).await;
        for _ in 0..400 {
            tokio::task::yield_now().await;
            let done = state
                .active_users
                .get_user_session(&user.username, &token)
                .await
                .is_some_and(|session| session.permission == UserConnectionPermission::Exhausted);
            if done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let expired = match state.active_users.get_user_session(&user.username, &token).await {
            None => true,
            Some(session) => session.permission == UserConnectionPermission::Exhausted,
        };
        assert!(expired, "the poll must not re-arm the grace window past the original deadline");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "only the first viewer counts");
    }

    #[tokio::test(start_paused = true)]
    async fn pending_provider_poll_mid_grace_still_serves_playlist() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = grace_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);
        counted_other_session(&state, &user, 55931, 99).await;
        let fp = fingerprint_key("tv-device", 55932);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);

        let first =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(first.status(), StatusCode::OK);
        let _ = body_text(first).await;
        let session =
            state.active_users.get_user_session(&user.username, &token).await.expect("the grace viewer session exists");
        assert!(
            matches!(session.lifecycle, crate::api::model::PlaybackLifecycle::PendingProvider { .. }),
            "the grace viewer waits as PendingProvider, got {:?}",
            session.lifecycle
        );

        tokio::time::advance(Duration::from_millis(1000)).await;
        let poll =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Exhausted, true).await;
        assert_eq!(poll.status(), StatusCode::OK);
        let playlist = body_text(poll).await;
        assert!(playlist.contains("#EXTINF:4.000,"), "mid-grace poll serves the real playlist: {playlist}");
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("session exists");
        assert!(
            matches!(session.lifecycle, crate::api::model::PlaybackLifecycle::PendingProvider { .. }),
            "the poll keeps the provisional session until its window closes, got {:?}",
            session.lifecycle
        );
    }

    #[tokio::test]
    async fn cancelled_entry_watch_releases_created_viewer_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = tv_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        instances.set_pipeline_start_gate(crate::api::model::TestGate::new());
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);
        let fp = fingerprint_key("tv-device", 55941);

        let task = {
            let state = Arc::clone(&state);
            let target = Arc::clone(&target);
            let tv_input = Arc::clone(&tv_input);
            let user = user.clone();
            let fp = fp.clone();
            tokio::spawn(async move {
                entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, true).await
            })
        };
        for _ in 0..1000 {
            if state.active_users.user_connections(&user.username).await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "viewer counted before the wait");

        task.abort();
        let _ = task.await;
        for _ in 0..1000 {
            if state.active_users.user_connections(&user.username).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            state.active_users.user_connections(&user.username).await,
            0,
            "cancelling the entry request releases the counted viewer session"
        );
    }

    #[tokio::test]
    async fn segment_and_unavailable_responses_carry_private_cache_directive() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("seg-000000.ts");
        std::fs::write(&path, b"segment-bytes").expect("segment fixture");
        let segment = serve_segment_handle(tokio::fs::File::open(&path).await.expect("segment opens"));
        assert_eq!(segment.status(), StatusCode::OK);
        assert_eq!(segment.headers().get("cache-control").expect("cc").to_str().expect("cc text"), "private, no-store");

        let unavailable = unavailable_response(30);
        assert_eq!(
            unavailable.headers().get("cache-control").expect("cc").to_str().expect("cc text"),
            "private, no-store"
        );
    }

    #[tokio::test]
    async fn allowed_poll_on_active_session_does_not_transition_twice() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        counted_other_session(&state, &user, 55951, 42).await;
        let token = crate::api::api_utils::create_session_fingerprint(
            &fingerprint_key("other-stream", 55951),
            &user.username,
            42,
            false,
        );
        let before = state.active_users.get_user_session(&user.username, &token).await.expect("session exists");
        assert_eq!(before.lifecycle, crate::api::model::PlaybackLifecycle::Active);
        assert_eq!(before.permission, UserConnectionPermission::Allowed);

        apply_admission_activation(&state, &user, &token, Some(before.identity()), UserConnectionPermission::Allowed)
            .await;

        let after = state.active_users.get_user_session(&user.username, &token).await.expect("session exists");
        assert_eq!(after.lifecycle, crate::api::model::PlaybackLifecycle::Active);
        assert_eq!(after.permission, UserConnectionPermission::Allowed);
        assert_eq!(
            after.transition_version, before.transition_version,
            "an Allowed poll on an Active session must not flicker through GraceActive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_activation_identity_cannot_promote_replacement_session() {
        async fn grace_active_session(
            state: &Arc<AppState>,
            user: &ProxyUserCredentials,
            token: &str,
            fp: &Fingerprint,
        ) -> tuliprox_session::SessionIdentity {
            state
                .active_users
                .create_user_session(crate::api::model::CreateUserSessionParams {
                    user,
                    session_token: token,
                    virtual_id: 42,
                    provider: "test-tv",
                    stream_url: "tvchannel://test-tv::Prime",
                    addr: &fp.addr,
                    client_ip: &fp.client_ip,
                    connection_permission: UserConnectionPermission::GracePeriod,
                    connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                    socket_bound: false,
                    tp_session_id: None,
                    classic_fallback_token: None,
                })
                .await;
            state.active_users.mark_grace_active(&user.username, token).await;
            state.active_users.session_identity(&user.username, token).await.expect("grace session identity")
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(1);

        // The Allowed arm must not promote the GraceActive replacement
        // that now owns the token when this request created an older
        // incarnation of the same token.
        let fp = fingerprint_key("tv-device", 55991);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let original_identity = grace_active_session(&state, &user, &token, &fp).await;
        assert!(state.active_users.terminate_session_if_identity(&user.username, &token, original_identity).await);
        state.active_users.clear_ended_session_for_activation(&token).await;
        let replacement = grace_active_session(&state, &user, &token, &fp).await;
        assert_ne!(original_identity, replacement);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        assert!(
            !apply_admission_activation(
                &state,
                &user,
                &token,
                Some(original_identity),
                UserConnectionPermission::Allowed
            )
            .await,
            "a stale Allowed activation must fail without promoting the replacement session"
        );
        let current = state.active_users.get_user_session(&user.username, &token).await.expect("replacement session");
        assert_eq!(current.identity(), replacement);
        assert_eq!(current.lifecycle, crate::api::model::PlaybackLifecycle::GraceActive);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        // The GracePeriod arm must fail the same way instead of arming
        // a grace timer for the replacement incarnation.
        let fp2 = fingerprint_key("tv-device-2", 55992);
        let token2 = crate::api::api_utils::create_session_fingerprint(&fp2, &user.username, 42, false);
        let original_identity2 = grace_active_session(&state, &user, &token2, &fp2).await;
        assert!(state.active_users.terminate_session_if_identity(&user.username, &token2, original_identity2).await);
        state.active_users.clear_ended_session_for_activation(&token2).await;
        let replacement2 = grace_active_session(&state, &user, &token2, &fp2).await;
        assert!(
            !apply_admission_activation(
                &state,
                &user,
                &token2,
                Some(original_identity2),
                UserConnectionPermission::GracePeriod
            )
            .await,
            "a stale GracePeriod activation must fail without arming the replacement session"
        );
        let current2 =
            state.active_users.get_user_session(&user.username, &token2).await.expect("replacement2 session");
        assert_eq!(current2.identity(), replacement2);
        assert_eq!(current2.lifecycle, crate::api::model::PlaybackLifecycle::GraceActive);
    }

    #[tokio::test(start_paused = true)]
    async fn provisional_shortcut_does_not_reuse_a_session_of_another_input() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, target, tv_input) = grace_test_state(temp.path());
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        state.tv.register_fake_channel_for_test("other-tv::Prime", "other-tv", tv_channel_config(), &instances).await;
        let other_input = Arc::new(ConfigInput {
            id: 2,
            name: Arc::from("other-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input), Arc::clone(&other_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));

        let user = test_user(1);
        counted_other_session(&state, &user, 55961, 99).await;
        let fp = fingerprint_key("tv-device", 55962);
        let first =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::GracePeriod, true).await;
        assert_eq!(first.status(), StatusCode::OK);
        let _ = body_text(first).await;
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let provisional = state.active_users.get_user_session(&user.username, &token).await.expect("session exists");
        assert_eq!(provisional.provider.as_ref(), "test-tv");
        assert_eq!(provisional.virtual_id, 42);

        // The same device now asks for virtual 42 on another input while over
        // the limit: the provisional session of the first input must not
        // shortcut this admission.
        let other_channel = StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("other-tv"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("other-tv"),
            title: Arc::from("Prime"),
            url: Arc::from("tvchannel://other-tv::Prime"),
            ..StreamChannel::default()
        };
        let second = tv_stream_response_guarded(
            &fp,
            &state,
            other_channel,
            "other-tv::Prime",
            &HeaderMap::default(),
            &other_input,
            &target,
            &user,
            UserConnectionPermission::Exhausted,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            true,
            false,
        )
        .await
        .into_response();
        assert_eq!(
            second.status(),
            StatusCode::FORBIDDEN,
            "the second input gets the admission failure, not the first input's provisional shortcut"
        );
        let _ = body_text(second).await;
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("session exists");
        assert_eq!(session.provider.as_ref(), "test-tv", "the provisional session still belongs to the first input");
    }

    #[tokio::test]
    async fn viewer_guard_dropped_after_publishing_created_identity_ends_that_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let fp = fingerprint(55971);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let mut guard = TvViewerSessionGuard::new(&state, &user.username, &token, None);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        let identity = state.active_users.session_identity(&user.username, &token).await.expect("session identity");
        guard.note_created(Some(identity));
        drop(guard);
        let mut gone = false;
        for _ in 0..200 {
            if state.active_users.get_user_session(&user.username, &token).await.is_none() {
                gone = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(gone, "dropping the guard ends the session its activation published");
    }

    #[tokio::test]
    async fn viewer_guard_dropped_before_activation_keeps_the_preexisting_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let fp = fingerprint(55981);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        let identity = state.active_users.session_identity(&user.username, &token).await.expect("session identity");
        let guard = TvViewerSessionGuard::new(&state, &user.username, &token, None);
        drop(guard);
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("session stays");
        assert_eq!(session.identity(), identity, "a follow-up poll that is cancelled must not end the shared session");
    }

    #[tokio::test]
    async fn viewer_guard_task_holds_the_transition_until_the_session_ends() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let fp = fingerprint(55991);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let transition = state.active_users.acquire_playback_transition(&user.username, &token).await;
        let mut guard = TvViewerSessionGuard::new(&state, &user.username, &token, Some(transition));
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        let identity = state.active_users.session_identity(&user.username, &token).await.expect("session identity");
        guard.note_created(Some(identity));
        drop(guard);
        // The retry admission waits on the same transition: it
        // may only proceed once the guard task ended the first
        // session, so the session it creates cannot be the one
        // the delayed task terminates.
        let retry_transition = tokio::time::timeout(
            Duration::from_secs(5),
            state.active_users.acquire_playback_transition(&user.username, &token),
        )
        .await
        .expect("the guard task releases the transition");
        assert!(
            state.active_users.session_identity(&user.username, &token).await.is_none(),
            "the first session ends before the transition frees"
        );
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        let retry_identity = state.active_users.session_identity(&user.username, &token).await.expect("retry session");
        drop(retry_transition);
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("retry session stays");
        assert_eq!(session.identity(), retry_identity, "the delayed guard task must not end the retry session");
    }

    #[tokio::test]
    async fn viewer_guard_disarmed_after_activation_error_keeps_a_later_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, _tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let fp = fingerprint(56001);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let mut guard = TvViewerSessionGuard::new(&state, &user.username, &token, None);
        guard.disarm();
        drop(guard);
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        let identity = state.active_users.session_identity(&user.username, &token).await.expect("session identity");
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let session = state.active_users.get_user_session(&user.username, &token).await.expect("session stays");
        assert_eq!(session.identity(), identity, "a disarmed guard must not end a later session");
    }

    #[tokio::test(start_paused = true)]
    async fn reused_placeholder_activation_never_arms_the_viewer_guard() {
        use crate::api::api_utils::{activate_session_before_stream_open_with_playback_id, SessionActivationRequest};
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _target, tv_input) = tv_test_state(temp.path());
        let user = test_user(2);
        let fp = fingerprint(56011);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let pli = stream_channel();
        // A fresh token inserts its placeholder in this activation.
        let fresh = activate_session_before_stream_open_with_playback_id(
            &state,
            SessionActivationRequest {
                fingerprint: &fp,
                input: &tv_input,
                user: &user,
                session_token: "fp|tv-alice|42|fresh41",
                request_class: None,
                virtual_id: shared::model::VirtualId::new(42),
                item_type: pli.item_type,
                stream_url: &pli.url,
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: crate::api::model::ConnectionKind::Normal,
                granted_grace_mode: None,
                socket_bound: true,
            },
            None,
        )
        .await;
        assert!(fresh.placeholder_created, "the inserting activation owns its placeholder");
        assert!(fresh.placeholder_identity.is_some());
        state.active_users.terminate_session(&user.username, "fp|tv-alice|42|fresh41").await;
        // The live shared session of the first viewer: a follow-up
        // activation reuses its placeholder and must stay unowned.
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: &token,
                virtual_id: 42,
                provider: "test-tv",
                stream_url: "tvchannel://test-tv::Prime",
                addr: &fp.addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, &token).await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, &token).await {
            state.active_users.activate_grace_active(&user.username, &token, version).await;
        }
        let identity = state.active_users.session_identity(&user.username, &token).await.expect("session identity");
        let activation = activate_session_before_stream_open_with_playback_id(
            &state,
            SessionActivationRequest {
                fingerprint: &fp,
                input: &tv_input,
                user: &user,
                session_token: &token,
                request_class: None,
                virtual_id: shared::model::VirtualId::new(42),
                item_type: pli.item_type,
                stream_url: &pli.url,
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: crate::api::model::ConnectionKind::Normal,
                granted_grace_mode: None,
                socket_bound: true,
            },
            None,
        )
        .await;
        assert!(!activation.placeholder_created, "a reused placeholder stays unowned");
        assert_eq!(activation.placeholder_identity, Some(identity));
        // The activation path arms the guard only for a created
        // placeholder; dropping the guard then ends nothing.
        let mut guard = TvViewerSessionGuard::new(&state, &user.username, &token, None);
        if activation.placeholder_created {
            guard.note_created(activation.placeholder_identity);
        }
        drop(guard);
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let session = state
            .active_users
            .get_user_session(&user.username, &token)
            .await
            .expect("cancel during the fenced registration must not end the shared live session");
        assert_eq!(session.identity(), identity);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    }

    #[tokio::test]
    async fn evict_user_oldest_replaces_a_counted_tv_viewer() {
        use crate::api::api_utils::{resolve_admission_with_strategies, AdmissionRequest, EvictionReentryGuard};
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            reverse_proxy: Some(crate::model::ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: [0; 16],
                resource_retry: crate::model::ResourceRetryConfig::default(),
                disabled_header: None,
                stream: Some(crate::model::StreamConfig {
                    admission_strategies: Some(vec![shared::model::AdmissionStrategy::EvictUserOldest]),
                    grace_period_millis: 0,
                    ..Default::default()
                }),
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let tv_input = Arc::new(ConfigInput {
            name: Arc::from("test-tv"),
            input_type: InputType::TvChannel,
            enabled: true,
            channels: Some(crate::model::TvInputConfig { channels: vec![tv_channel_config()] }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&tv_input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let target = Arc::new(test_target("test"));
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        state.tv.register_fake_channel_for_test("test-tv::Prime", "test-tv", tv_channel_config(), &instances).await;
        let user = test_user(1);
        let fp = fingerprint(56021);
        let token = crate::api::api_utils::create_session_fingerprint(&fp, &user.username, 42, false);
        let response =
            entry_response(&state, &target, &tv_input, &user, &fp, UserConnectionPermission::Allowed, false).await;
        assert_eq!(response.status(), StatusCode::OK);
        let (_prefix, mut body) = read_prefix(response.into_body(), 376).await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "the TV viewer holds the only slot");
        assert!(state.active_users.get_user_session(&user.username, &token).await.is_some());
        // A second device at the limit evicts the TV viewer instead
        // of being denied.
        let second_fp = fingerprint(56031);
        let resolution = resolve_admission_with_strategies(
            &state.admission_ctx(),
            AdmissionRequest {
                username: &user.username,
                max_connections: 1,
                soft_connections: 0,
                client_ip: &second_fp.client_ip,
                request_addr: &second_fp.addr,
                use_session_admission: false,
                session_token: None,
                activate_unbound_session: false,
                eviction_reentry_guard: EvictionReentryGuard::Session("second-device"),
            },
        )
        .await;
        assert_eq!(resolution.admission.permission(), UserConnectionPermission::Allowed);
        assert!(state.active_users.get_user_session(&user.username, &token).await.is_none(), "viewer session ended");
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "the slot freed exactly once");
        let fanout = instances.ts_pipeline(0).fanout();
        let mut packet = vec![0xFFu8; 188];
        packet[0] = 0x47;
        fanout.write(bytes::Bytes::from([packet.clone(), packet].concat()), None);
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame()).await.expect("frame arrives in time");
        assert!(frame.is_none(), "the evicted TV body ends instead of streaming on");
    }

    #[tokio::test(start_paused = true)]
    async fn touch_suspended_past_deadline_ends_delivery() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let slow_touch = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            true
        };
        let poll = tokio::spawn(touch_before_deadline(Some(deadline), slow_touch));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(10)).await;
        let touched = tokio::time::timeout(Duration::from_secs(2), poll)
            .await
            .expect("the deadline bound ends the touch")
            .expect("touch task joins");
        assert!(!touched, "a touch that ends after the deadline reports no delivery");
        let later = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(touch_before_deadline(Some(later), async { true }).await, "a touch before the deadline passes");
        assert!(touch_before_deadline(None, async { true }).await, "no deadline passes a live touch through");
        assert!(!touch_before_deadline(None, async { false }).await, "no deadline keeps a dead touch dead");
    }
}
