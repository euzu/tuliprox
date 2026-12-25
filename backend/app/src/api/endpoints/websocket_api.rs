use crate::{
    api::{
        endpoints::v1_api::create_status_check,
        model::{AppState, EventMessage},
    },
    auth::{validate_token_claims, Fingerprint, TokenVerifier},
};
use axum::{
    extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    response::IntoResponse,
};
use log::{error, trace};
use shared::{
    defaults::default_kick_secs,
    model::{
        permission::source_view_permissions, Claims, ConfigType, Permission, PlaylistUpdateRunStateEvent,
        ProtocolHandler, ProtocolHandlerMemory, ProtocolMessage, RoleSet, UserCommand, UserId, UserRole, WsCloseCode,
        CURRENT_PERMISSION_SCHEMA_VERSION, PERM_ALL, PROTOCOL_VERSION, TOKEN_NO_AUTH,
    },
    utils::concat_path_leading_slash,
};
use std::{fmt, io, sync::Arc};

#[derive(Debug)]
enum WebSocketApiError {
    Transport(axum::Error),
    Protocol(io::Error),
    ProtocolVersionMismatch,
    EventSend { context: &'static str, source: axum::Error },
}

impl fmt::Display for WebSocketApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(err) => write!(f, "{err}"),
            Self::Protocol(err) => write!(f, "{err}"),
            Self::ProtocolVersionMismatch => f.write_str("Protocol version mismatch"),
            Self::EventSend { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for WebSocketApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(err) => Some(err),
            Self::Protocol(err) => Some(err),
            Self::ProtocolVersionMismatch => None,
            Self::EventSend { source, .. } => Some(source),
        }
    }
}

impl From<axum::Error> for WebSocketApiError {
    fn from(value: axum::Error) -> Self { Self::Transport(value) }
}

impl From<io::Error> for WebSocketApiError {
    fn from(value: io::Error) -> Self { Self::Protocol(value) }
}

// WebSocket upgrade handler
async fn websocket_handler(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    fingerprint: Fingerprint,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    trace!("Websocket connected");
    ws.on_upgrade(move |socket| handle_socket(socket, app_state, false, fingerprint))
}

// WebSocket upgrade handler
async fn websocket_handler_auth(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    fingerprint: Fingerprint,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    trace!("Websocket connected");
    ws.on_upgrade(move |socket| handle_socket(socket, app_state, true, fingerprint))
}

pub fn ws_api_register(web_auth_enabled: bool, web_ui_path: &str) -> axum::Router<Arc<AppState>> {
    if web_auth_enabled {
        axum::Router::new()
            .route(&concat_path_leading_slash(web_ui_path, "ws"), axum::routing::get(websocket_handler_auth))
    } else {
        axum::Router::new().route(&concat_path_leading_slash(web_ui_path, "ws"), axum::routing::get(websocket_handler))
    }
}

#[inline]
fn set_websocket_auth(mem: &mut ProtocolHandlerMemory, auth_token: String, claims: &Claims) -> bool {
    if validate_token_claims(claims).is_err() {
        return false;
    }
    mem.permissions = claims.permissions;
    mem.role = if claims.is_admin() { UserRole::Admin } else { UserRole::User };
    mem.subject_id = claims.subject_id.as_ref().map(|u| u.0.clone());
    mem.username = Some(claims.username.clone());
    mem.roles = claims.roles;
    mem.token = Some(auth_token);
    true
}

fn set_no_auth_websocket_identity(mem: &mut ProtocolHandlerMemory, auth_token: Option<String>) {
    mem.permissions = PERM_ALL;
    mem.role = UserRole::Admin;
    mem.subject_id = Some(UserId::BUILTIN_ADMIN_NAMESPACE.to_string());
    mem.username = Some("admin".to_string());
    mem.roles = RoleSet::ADMIN;
    mem.token = auth_token;
}

fn websocket_claims(mem: &ProtocolHandlerMemory) -> Option<Claims> {
    let subject_id = mem.subject_id.as_ref().map(|subject| UserId::from(subject.clone()))?;
    Some(Claims {
        username: mem.username.clone().unwrap_or_else(|| "__ws__".to_string()),
        iss: "tuliprox".to_string(),
        iat: 0,
        exp: i64::MAX,
        roles: mem.roles,
        permissions: mem.permissions,
        pwd_version: 0,
        subject_id: Some(subject_id),
        permission_schema_version: CURRENT_PERMISSION_SCHEMA_VERSION,
        opened_by: None,
    })
}

#[inline]
fn websocket_requires_system_read(auth_required: bool, mem: &ProtocolHandlerMemory) -> bool {
    !auth_required || mem.permissions.contains(Permission::SystemRead)
}

fn websocket_can_receive_runtime_events(mem: &ProtocolHandlerMemory, event: &EventMessage) -> bool {
    if mem.permissions.contains(event.required_permission()) {
        return true;
    }
    // Source changes carry only an invalidation signal. The existing HTTP configuration
    // permissions still control which identities or source settings each consumer sees.
    matches!(event, EventMessage::ConfigChange(ConfigType::Sources))
        && mem.permissions.contains_any(&source_view_permissions())
}

/// The token of an API user names no permissions, so they are looked up in the current config.
fn api_user_can_receive(app_state: &Arc<AppState>, mem: &ProtocolHandlerMemory, event: &EventMessage) -> bool {
    websocket_claims(mem).is_some_and(|claims| {
        claims.subject_id.as_ref().is_some_and(UserId::is_api)
            && crate::api::auth_middleware::effective_permissions(app_state, &claims)
                .contains(event.required_permission())
    })
}

/// The payload itself, cloned only if this session is not the last holder.
///
/// The bus keeps the large payloads behind `Arc` so that subscribers who do
/// not serialize them - the notification bridge, say - pay a refcount bump
/// instead of a deep copy. Only here, at the wire boundary, is the value
/// itself needed.
fn unwrap_or_clone<T: Clone>(value: Arc<T>) -> T { Arc::try_unwrap(value).unwrap_or_else(|shared| (*shared).clone()) }

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum MainEventReceiveErrorAction {
    Continue,
    ResyncStatus,
    Terminate,
}

fn main_event_receive_error_action(
    handler: &ProtocolHandler,
    error: &tokio::sync::broadcast::error::RecvError,
) -> MainEventReceiveErrorAction {
    match error {
        tokio::sync::broadcast::error::RecvError::Lagged(_) if matches!(handler, ProtocolHandler::Default(mem) if mem.permissions.contains(Permission::SystemRead)) => {
            MainEventReceiveErrorAction::ResyncStatus
        }
        tokio::sync::broadcast::error::RecvError::Lagged(_) => MainEventReceiveErrorAction::Continue,
        tokio::sync::broadcast::error::RecvError::Closed => MainEventReceiveErrorAction::Terminate,
    }
}

/// The verifier this socket authenticates against.
///
/// This used to hand a bare `Vec<u8>` secret around, which is precisely why
/// the WebSocket paths could not check the token's issuer.
fn get_token_verifier(app_state: &AppState, auth: bool) -> Option<TokenVerifier> {
    if !auth {
        return None;
    }

    app_state.app_config.config.load().web_ui.as_ref().and_then(|c| c.auth.as_ref()).map(TokenVerifier::from_config)
}

async fn handle_handshake(msg: Message, socket: &mut WebSocket, version: u8) -> Result<(), WebSocketApiError> {
    if let Message::Binary(bytes) = msg {
        if bytes.len() == 1 {
            let client_version = bytes[0];
            if client_version == version {
                socket.send(Message::binary(bytes)).await?;
                return Ok(());
            }
            error!("Protocol Version mismatch: server={version}, client={client_version}");
        }
    }

    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: WsCloseCode::Protocol.code(),
            reason: "Unsupported protocol".into(),
        })))
        .await;

    Err(WebSocketApiError::ProtocolVersionMismatch)
}

async fn handle_protocol_message(
    msg: Message,
    mem: &mut ProtocolHandlerMemory,
    app_state: &Arc<AppState>,
    auth_required: bool,
    verifier: Option<&TokenVerifier>,
    fingerprint: &Fingerprint,
) -> Option<ProtocolMessage> {
    if let Message::Binary(bytes) = msg {
        match ProtocolMessage::from_bytes(bytes) {
            Ok(ProtocolMessage::Auth(auth_token)) => {
                if !auth_required {
                    set_no_auth_websocket_identity(mem, Some(TOKEN_NO_AUTH.to_string()));
                    return Some(ProtocolMessage::Authorized);
                }

                let Some(verifier) = verifier else {
                    return Some(ProtocolMessage::Unauthorized);
                };

                let Some(token_data) = verifier.verify(&auth_token) else {
                    return Some(ProtocolMessage::Unauthorized);
                };

                if set_websocket_auth(mem, auth_token, &token_data.claims) {
                    Some(ProtocolMessage::Authorized)
                } else {
                    Some(ProtocolMessage::Unauthorized)
                }
            }
            Ok(ProtocolMessage::StatusRequest(auth_token)) => {
                if auth_required {
                    let Some(verifier) = verifier else {
                        return Some(ProtocolMessage::Unauthorized);
                    };

                    let Some(token_data) = verifier.verify(&auth_token) else {
                        return Some(ProtocolMessage::Unauthorized);
                    };

                    if !token_data.claims.permissions.contains(Permission::SystemRead) {
                        return Some(ProtocolMessage::Unauthorized);
                    }

                    if !set_websocket_auth(mem, auth_token, &token_data.claims) {
                        return Some(ProtocolMessage::Unauthorized);
                    }
                }

                let status = create_status_check(app_state).await;
                Some(ProtocolMessage::StatusResponse(status))
            }
            Ok(ProtocolMessage::UserAction(cmd)) => {
                if websocket_requires_system_read(auth_required, mem) {
                    if !auth_required || mem.token.is_some() {
                        Some(ProtocolMessage::UserActionResponse(handle_user_action(app_state, cmd).await))
                    } else {
                        Some(ProtocolMessage::UserActionResponse(false))
                    }
                } else {
                    Some(ProtocolMessage::UserActionResponse(false))
                }
            }
            Ok(ProtocolMessage::RecordingSnapshotRequest) => {
                Some(recording_frame_for_session(app_state, mem, fingerprint).await)
            }
            Ok(ProtocolMessage::StreamMeterSubscribe) => {
                handle_stream_meter_subscribe(mem, app_state, auth_required);
                None
            }
            Ok(ProtocolMessage::StreamMeterUnsubscribe) => {
                handle_stream_meter_unsubscribe(mem, app_state);
                None
            }
            Ok(ProtocolMessage::ActiveProviderCountRequest(auth_token)) => {
                Some(handle_active_provider_count_request(auth_token, mem, app_state, auth_required, verifier))
            }
            Ok(_) => {
                trace!("Unexpected protocol message after handshake");
                None
            }
            Err(e) => {
                error!("Invalid websocket message: {e}");
                Some(ProtocolMessage::Error(format!("Invalid websocket message: {e}")))
            }
        }
    } else {
        None
    }
}

fn handle_stream_meter_subscribe(mem: &mut ProtocolHandlerMemory, app_state: &Arc<AppState>, auth_required: bool) {
    if websocket_requires_system_read(auth_required, mem)
        && (!auth_required || mem.token.is_some())
        && !mem.stream_meter_subscribed
    {
        mem.stream_meter_subscribed = true;
        app_state.event_manager.stream_meter_subscriber_connected();
    }
}

fn handle_stream_meter_unsubscribe(mem: &mut ProtocolHandlerMemory, app_state: &Arc<AppState>) {
    if mem.stream_meter_subscribed {
        mem.stream_meter_subscribed = false;
        app_state.event_manager.stream_meter_subscriber_disconnected();
    }
}

fn handle_active_provider_count_request(
    auth_token: String,
    mem: &mut ProtocolHandlerMemory,
    app_state: &Arc<AppState>,
    auth_required: bool,
    verifier: Option<&TokenVerifier>,
) -> ProtocolMessage {
    if auth_required {
        let Some(verifier) = verifier else {
            return ProtocolMessage::Unauthorized;
        };
        let Some(token_data) = verifier.verify(&auth_token) else {
            return ProtocolMessage::Unauthorized;
        };
        if token_data.claims.permissions.contains(Permission::SystemRead)
            && set_websocket_auth(mem, auth_token, &token_data.claims)
        {
            let connections = app_state.active_provider.get_provider_connections_count();
            ProtocolMessage::ActiveProviderCountResponse(connections)
        } else {
            ProtocolMessage::Unauthorized
        }
    } else {
        set_no_auth_websocket_identity(mem, Some(TOKEN_NO_AUTH.to_string()));
        let connections = app_state.active_provider.get_provider_connections_count();
        ProtocolMessage::ActiveProviderCountResponse(connections)
    }
}

async fn handle_incoming_message(
    result: Result<Message, axum::Error>,
    socket: &mut WebSocket,
    handler: &mut ProtocolHandler,
    app_state: &Arc<AppState>,
    auth_required: bool,
    verifier: Option<&TokenVerifier>,
    fingerprint: &Fingerprint,
) -> Result<(), WebSocketApiError> {
    let msg = result?;

    match handler {
        ProtocolHandler::Version(version) => {
            handle_handshake(msg, socket, *version).await?;
            let mut mem = ProtocolHandlerMemory::default();
            if !auth_required {
                set_no_auth_websocket_identity(&mut mem, Some(TOKEN_NO_AUTH.to_string()));
            }
            *handler = ProtocolHandler::Default(mem);
            Ok(())
        }
        ProtocolHandler::Default(mem) => {
            let msg = handle_protocol_message(msg, mem, app_state, auth_required, verifier, fingerprint).await;
            match msg {
                None => Ok(()),
                Some(protocol_msg) => {
                    let bytes = match protocol_msg.to_bytes() {
                        Ok(bytes) => bytes,
                        Err(err) => ProtocolMessage::Error(err.to_string()).to_bytes()?,
                    };
                    Ok(socket.send(Message::Binary(bytes)).await?)
                }
            }
        }
    }
}

/// The frame to send a session that asked for recordings.
///
/// Authentication and live permissions are re-evaluated before every frame
/// so that revoked tokens and withdrawn permissions take effect immediately.
///
/// Possible outcomes:
/// - `Unauthorized`: missing or invalid token, or unauthenticated session.
/// - `RecordingWsError("recording_token_refresh_required")`: token schema is stale and must be refreshed.
/// - `RecordingWsError("recording_disabled")`: recording feature is disabled globally.
/// - `RecordingWsError("recording_forbidden")`: caller is not permitted to view recordings.
/// - `RecordingSnapshotResponse`: snapshot of current recording tasks and quotas for the caller.
async fn recording_frame_for_session(
    app_state: &Arc<AppState>,
    mem: &ProtocolHandlerMemory,
    fingerprint: &Fingerprint,
) -> ProtocolMessage {
    let config = app_state.app_config.config.load();
    let web_auth_enabled = config.web_ui.as_ref().and_then(|w| w.auth.as_ref()).is_some_and(|auth| auth.enabled);

    let claims = if web_auth_enabled {
        let Some(token) = mem.token.as_deref() else {
            return ProtocolMessage::Unauthorized;
        };
        let mut claims = match crate::api::auth_middleware::authenticate(app_state, token).await {
            Ok(claims) => claims,
            Err(crate::auth::AuthError::StaleSchema) => {
                return ProtocolMessage::RecordingWsError { code: "recording_token_refresh_required".to_string() };
            }
            Err(_) => {
                return ProtocolMessage::Unauthorized;
            }
        };
        claims.permissions = crate::api::auth_middleware::effective_permissions(app_state, &claims);
        claims
    } else if mem.token.as_deref() == Some(TOKEN_NO_AUTH)
        || mem.subject_id.as_deref() == Some(UserId::BUILTIN_ADMIN_NAMESPACE)
    {
        let Some(claims) = websocket_claims(mem) else {
            return ProtocolMessage::Unauthorized;
        };
        claims
    } else {
        return ProtocolMessage::Unauthorized;
    };

    if !crate::api::model::recording::recording_supervisor::recording_enabled(&app_state.app_config) {
        return ProtocolMessage::RecordingWsError { code: "recording_disabled".to_string() };
    }
    if let Some(denial) = crate::api::model::recording::recording_ws::recording_view_denial(&claims) {
        return ProtocolMessage::RecordingWsError { code: denial.code().to_string() };
    }
    if claims.subject_id.as_ref().is_some_and(UserId::is_api) {
        match crate::api::auth_middleware::validate_api_user(
            app_state,
            &claims,
            crate::api::auth_middleware::ApiUserAccess::Any,
            fingerprint,
        ) {
            Ok(_) => {}
            Err(crate::auth::AuthError::Forbidden) => {
                return ProtocolMessage::RecordingWsError { code: "recording_forbidden".to_string() };
            }
            Err(_) => {
                return ProtocolMessage::Unauthorized;
            }
        }
    }
    crate::api::endpoints::recording_api::recording_snapshot_response(app_state, &claims).await
}

async fn send_recording_snapshot_event(
    app_state: &Arc<AppState>,
    socket: &mut WebSocket,
    mem: &ProtocolHandlerMemory,
    fingerprint: &Fingerprint,
) -> Result<(), WebSocketApiError> {
    let frame = recording_frame_for_session(app_state, mem, fingerprint).await;
    send_event_response(socket, frame, "Recording snapshot event").await?;
    Ok(())
}

/// The shortest gap between two progress-only recording snapshots on one
/// session.
const RECORDING_PROGRESS_MIN_GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// When this session last sent a progress-only recording snapshot.
///
/// A running capture reports growth many times a second and each report
/// costs a full per-session filtered snapshot. Throttling is safe because
/// the snapshot is rebuilt from current state at send time, so a skipped
/// progress event is superseded rather than lost. State transitions arrive
/// as `RecordingChanged` and are never throttled.
#[derive(Debug, Default)]
struct RecordingProgressThrottle {
    last_sent: Option<std::time::Instant>,
}

impl RecordingProgressThrottle {
    fn should_send(&mut self, now: std::time::Instant) -> bool {
        let due = self.last_sent.is_none_or(|last| now.duration_since(last) >= RECORDING_PROGRESS_MIN_GAP);
        if due {
            self.last_sent = Some(now);
        }
        due
    }

    /// A state change also resets the clock: the client has just been given
    /// current bytes, so the next progress tick can wait its full second.
    fn note_full_snapshot(&mut self, now: std::time::Instant) { self.last_sent = Some(now); }
}

/// The wire frame an event becomes, with the label used if sending it fails.
///
/// A pure function so the whole taxonomy can be checked at once: the test
/// below asserts every `EventKind` either maps here or is on the short list
/// of kinds handled another way. The mapping used to be a hundred lines of
/// `match` nested three deep inside the socket loop, where a kind that
/// reached no arm was indistinguishable from one deliberately ignored.
fn to_protocol_message(event: EventMessage) -> Option<(ProtocolMessage, &'static str)> {
    Some(match event {
        EventMessage::ServerError(error) => (ProtocolMessage::ServerError(error), "Server Error event"),
        EventMessage::ActiveUser(event) => {
            (ProtocolMessage::ActiveUserResponse(event), "Active user connection change event")
        }
        EventMessage::ActiveProvider(provider, connections) => {
            (ProtocolMessage::ActiveProviderResponse(provider, connections), "Provider connection change event")
        }
        EventMessage::ConfigChange(config) => {
            (ProtocolMessage::ConfigChangeResponse(config), "Configuration files change event")
        }
        // The wire carries the correlated outcome only. Statistics stay on
        // the bus for notifications and plugins; the Web UI re-fetches its
        // own view rather than reading statistics off this frame.
        EventMessage::PlaylistUpdate(summary) => {
            (
                ProtocolMessage::PlaylistUpdateResponse(PlaylistUpdateRunStateEvent {
                    targets: summary.processed_targets().map(str::to_string).collect(),
                    run_id: summary.run_id,
                    execution_order: summary.execution_order,
                    scope_revision: summary.scope_revision,
                    state: summary.state,
                }),
                "Playlist update event",
            )
        }
        EventMessage::PlaylistUpdateProgress(progress) => {
            (ProtocolMessage::PlaylistUpdateProgressResponse(progress), "Playlist update progress event")
        }
        EventMessage::SystemInfoUpdate(system_info) => {
            (ProtocolMessage::SystemInfoResponse(unwrap_or_clone(system_info)), "System info event")
        }
        EventMessage::LibraryScanProgress(progress) => {
            (ProtocolMessage::LibraryScanProgressResponse(progress), "Library scan progress event")
        }
        // The rule repository is per-process and `list_recording_rules`
        // enforces the session filter server-side, so this is a bare nudge:
        // the frontend re-fetches.
        EventMessage::RecordingRulesChanged => (ProtocolMessage::RecordingRulesChanged, "Recording rules changed"),
        EventMessage::MaintenanceChanged(entries) => (
            ProtocolMessage::MaintenanceChangedResponse(unwrap_or_clone(entries)),
            "Input maintenance changed",
        ),
        EventMessage::FailoverOverridesChanged { targets } => {
            (ProtocolMessage::FailoverOverridesChanged(targets), "Failover group overrides changed")
        }
        EventMessage::PluginImportProgress(progress) => {
            (ProtocolMessage::PluginImportProgressResponse(progress), "Plugin import progress event")
        }
        EventMessage::JobChanged(event) => (ProtocolMessage::JobChangedResponse(unwrap_or_clone(event)), "Job changed event"),
        EventMessage::MetadataQueueChanged(counts) => {
            (ProtocolMessage::MetadataQueueChangedResponse(counts), "Metadata queue changed event")
        }

        // Handled by `handle_event_message`, not translatable here:
        // `RecordingChanged` needs a per-session snapshot re-fetch, and the
        // metadata events are internal.
        //
        // The lifecycle events are notification-side only: they reach
        // operators through the messaging pipeline and plugins through the
        // bus, and adding them to the wire would need a `ProtocolMessage`
        // variant and frontend handling that nothing asks for yet.
        EventMessage::RecordingChanged
        | EventMessage::RecordingProgress
        | EventMessage::ServerLifecycle(_)
        | EventMessage::InputMetadataUpdatesCompleted(_)
        | EventMessage::InputMetadataUpdatesStarted(_)
        | EventMessage::InputMetadataUpdatesFailed(_)
        | EventMessage::DiskAlert(_)
        | EventMessage::ConfigReloadFailed(_)
        | EventMessage::PlaylistWatchChanged(_)
        | EventMessage::PlaylistWatchDisabled(_)
        | EventMessage::PlaylistWatchUnmatched(_)
        | EventMessage::RecordingLifecycle(_)
        | EventMessage::ProviderAccount(_)
        | EventMessage::ProviderFetchFailed(_)
        | EventMessage::ProviderPoolExhausted(_)
        | EventMessage::ProviderPriorityFallback(_)
        // The panel already knows it just saved a user - it made the
        // request - and nothing in the Web UI subscribes to probe
        // failures yet. Both are on the bus for operators and plugins.
        | EventMessage::UserLifecycle(_)
        | EventMessage::ConnectionDenied(_)
        | EventMessage::StreamProbeFailed(_)
        // A notification that could not be delivered is an operator concern,
        // not a Web UI one, and there is no panel that renders it.
        | EventMessage::NotificationDeadLettered(_)
        | EventMessage::ScheduledTaskFailed(_)
        // Reaches notification channels and plugins; the Jobs page reads `job.changed`.
        | EventMessage::JobAlert(_)
        // The Plugin Manager re-reads its list when it acts; the outcome of a
        // boot update is in the boot report.
        | EventMessage::PluginUpdate(_)
        // Auth decisions reach notification channels and plugins, not the
        // Web UI socket: there is no panel that renders them, and pushing
        // every sign-in to every connected admin is noise.
        | EventMessage::AuthAudit(_)
        | EventMessage::FailoverGroupMemberSelected { .. }
        | EventMessage::FailoverGroupExhausted { .. }
        | EventMessage::FailoverGroupCircuitChanged { .. }
        | EventMessage::FailoverGroupMemberSwitched { .. }
        | EventMessage::StreamEnded { .. }
        | EventMessage::RecordingFinished { .. } => return None,
    })
}

async fn handle_event_message(
    app_state: &Arc<AppState>,
    socket: &mut WebSocket,
    event: EventMessage,
    handler: &ProtocolHandler,
    progress_throttle: &mut RecordingProgressThrottle,
    fingerprint: &Fingerprint,
) -> Result<(), WebSocketApiError> {
    let ProtocolHandler::Default(mem) = handler else {
        return Ok(());
    };
    if !websocket_can_receive_runtime_events(mem, &event) && !api_user_can_receive(app_state, mem, &event) {
        return Ok(());
    }

    // Re-fetch the per-session filtered snapshot so the visibility contract
    // is enforced by `recording_ws` rather than by this socket.
    if matches!(event, EventMessage::RecordingChanged) {
        progress_throttle.note_full_snapshot(std::time::Instant::now());
        return send_recording_snapshot_event(app_state, socket, mem, fingerprint).await;
    }

    // Progress-only snapshots are throttled; a skipped tick is
    // superseded, never lost, because the snapshot is rebuilt from
    // current state at send time. A state transition is never throttled.
    if matches!(event, EventMessage::RecordingProgress) {
        if progress_throttle.should_send(std::time::Instant::now()) {
            return send_recording_snapshot_event(app_state, socket, mem, fingerprint).await;
        }
        return Ok(());
    }

    if let Some((message, context)) = to_protocol_message(event) {
        send_event_response(socket, message, context).await?;
    }
    Ok(())
}

async fn send_event_response(
    socket: &mut WebSocket,
    message: ProtocolMessage,
    context: &'static str,
) -> Result<(), WebSocketApiError> {
    let msg = message.to_bytes()?;
    socket.send(Message::Binary(msg)).await.map_err(|source| WebSocketApiError::EventSend { context, source })
}

// WebSocket communication logic
async fn handle_socket(mut socket: WebSocket, app_state: Arc<AppState>, auth_required: bool, fingerprint: Fingerprint) {
    let verifier = get_token_verifier(&app_state, auth_required);

    let mut event_rx = app_state.event_manager.get_event_channel();
    let mut meter_event_rx = app_state.event_manager.get_meter_channel();
    let mut handler = ProtocolHandler::Version(PROTOCOL_VERSION);
    let mut progress_throttle = RecordingProgressThrottle::default();

    loop {
        tokio::select! {
            maybe_msg = socket.recv() => {
                if let Some(msg) = maybe_msg {
                    if let Err(e) = handle_incoming_message(msg, &mut socket, &mut handler, &app_state, auth_required, verifier.as_ref(), &fingerprint).await {
                        trace!("WebSocket message handling error: {e}");
                        break;
                    }
                } else {
                    break;
                }
            }

            event_result = event_rx.recv() => {
                match event_result {
                    Ok(event) => {
                        if let Err(e) = handle_event_message(&app_state, &mut socket, event, &handler, &mut progress_throttle, &fingerprint).await {
                            trace!("Failed to send ws event: {e}");
                            break;
                        }
                    }
                    Err(error) => {
                        if let tokio::sync::broadcast::error::RecvError::Lagged(skipped) = &error {
                            app_state.event_manager.stats().record_lag(*skipped);
                            trace!("Main websocket event receiver lagged by {skipped} messages");
                        }
                        match main_event_receive_error_action(&handler, &error) {
                            MainEventReceiveErrorAction::Continue => {}
                            MainEventReceiveErrorAction::ResyncStatus => {
                                // Drop retained pre-snapshot deltas so they cannot be replayed after the authoritative state.
                                event_rx = app_state.event_manager.get_event_channel();
                                let status = create_status_check(&app_state).await;
                                if let Err(e) = send_event_response(
                                    &mut socket,
                                    ProtocolMessage::StatusResponse(status),
                                    "Status resync after lagged main websocket event receiver",
                                )
                                .await
                                {
                                    trace!("Failed to send ws status resync: {e}");
                                    break;
                                }
                            }
                            MainEventReceiveErrorAction::Terminate => break,
                        }
                    }
                }
            }

            meter_result = meter_event_rx.recv() => {
                match meter_result {
                    Ok(entries) => {
                        if let ProtocolHandler::Default(mem) = &handler {
                            if mem.stream_meter_subscribed {
                                let msg = ProtocolMessage::StreamMeterBatchResponse(entries).to_bytes();
                                match msg {
                                    Ok(msg) => {
                                        if let Err(e) = socket.send(Message::Binary(msg)).await {
                                            trace!("Failed to send ws meter event: {e}");
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        trace!("Failed to encode ws meter event: {e}");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        trace!("Meter websocket event receiver lagged by {skipped} messages");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    if let ProtocolHandler::Default(mem) = &handler {
        if mem.stream_meter_subscribed {
            app_state.event_manager.stream_meter_subscriber_disconnected();
        }
    }
}

async fn handle_user_action(app_state: &Arc<AppState>, cmd: UserCommand) -> bool {
    match cmd {
        UserCommand::Kick(addr, virtual_id, _secs) => {
            let kick_secs =
                app_state.app_config.config.load().web_ui.as_ref().map_or_else(default_kick_secs, |wc| wc.kick_secs);
            let maybe_stream =
                app_state.active_users.find_panel_stream_by_addr_and_virtual_id(&addr, virtual_id.get()).await;
            if let Some(stream) = maybe_stream {
                crate::api::api_utils::kick_stream(
                    app_state,
                    &stream,
                    kick_secs,
                    shared::model::StreamEndedReason::Kicked,
                )
                .await
            } else {
                app_state.connection_manager.kick_connection(&addr, virtual_id, kick_secs).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        handle_protocol_message, main_event_receive_error_action, set_no_auth_websocket_identity, set_websocket_auth,
        to_protocol_message, websocket_can_receive_runtime_events, websocket_claims, Fingerprint,
        MainEventReceiveErrorAction, RecordingProgressThrottle, RECORDING_PROGRESS_MIN_GAP,
    };
    use crate::{api::model::EventMessage, auth::TokenVerifier};
    use axum::extract::ws::Message;
    use shared::model::{
        AuthAuditEvent, AuthAuditOutcome, Claims, ConfigReloadFailure, DiskAlert, DiskAlertLevel,
        LibraryScanProgressEvent, LibraryScanSummary, LibraryScanSummaryStatus, MetadataUpdateFailure, MsgKind,
        Permission, PlaylistUpdateProgressEvent, PlaylistUpdateRunId, PlaylistUpdateRunOrder, PlaylistUpdateState,
        PlaylistUpdateSummary, ProtocolHandler, ProtocolHandlerMemory, ProtocolMessage, ProviderAccountEvent,
        ProviderAccountState, ProviderFailureKind, ProviderFetchFailure, ProviderPoolExhausted,
        ProviderPriorityFallback, RecordingLifecycleMessage, RoleSet, UserId, UserRole, WatchChanges, WatchDisabled,
        WatchDisabledReason, WatchUnmatched, CURRENT_PERMISSION_SCHEMA_VERSION, PERM_ALL, PROTOCOL_VERSION,
        TOKEN_NO_AUTH,
    };
    use std::sync::Arc;
    use tokio::sync::broadcast::error::RecvError;

    /// Every kind either becomes a wire frame or is on the short list of
    /// kinds handled another way. Without this, a variant added later
    /// silently reaches no arm - which is exactly what the old nested match
    /// could not distinguish from a deliberate omission.
    #[test]
    fn every_event_kind_is_either_wire_mapped_or_deliberately_not() {
        use shared::model::EventKind;

        // Two reasons a kind produces no frame, kept apart because they are
        // not the same fact - the same distinction `to_notification` draws
        // between its own two `None` arms.

        // Reachable over the wire, just not through this pure function:
        // `RecordingChanged` needs a per-session snapshot re-fetch, and the
        // metadata events are internal.
        const HANDLED_ELSEWHERE: [EventKind; 4] = [
            EventKind::RecordingChanged,
            EventKind::RecordingProgress,
            EventKind::InputMetadataUpdatesCompleted,
            EventKind::InputMetadataUpdatesStarted,
        ];

        // Never on the wire: these reach operators through the messaging
        // pipeline and plugins through the bus. Putting one on the wire
        // would need a `ProtocolMessage` variant and frontend handling that
        // nothing asks for.
        //
        // This list did not exist until now, so the assert below compared
        // every notification-only kind against `expected = true` and the
        // test failed on `DiskAlert` - it has been red since the lifecycle
        // events joined the bus.
        const NOT_ON_THE_WIRE: [EventKind; 37] = [
            EventKind::ConnectionDenied,
            EventKind::PluginUpdateAvailable,
            EventKind::PluginUpdateApplied,
            EventKind::PluginUpdateFailed,
            EventKind::ScheduledTaskFailed,
            EventKind::JobAlert,
            EventKind::ProviderFetchFailed,
            EventKind::ProviderPoolExhausted,
            EventKind::ProviderPriorityFallback,
            EventKind::PlaylistWatchDisabled,
            EventKind::PlaylistWatchUnmatched,
            EventKind::NotificationDeadLettered,
            EventKind::ServerStarted,
            EventKind::ServerShutdown,
            EventKind::InputMetadataUpdatesFailed,
            EventKind::DiskAlert,
            EventKind::ConfigReloadFailed,
            EventKind::PlaylistWatchChanged,
            EventKind::RecordingStarted,
            EventKind::RecordingCompleted,
            EventKind::RecordingFailed,
            EventKind::ProviderAccountStatus,
            EventKind::ProviderAccountExpiring,
            EventKind::ProviderAccountExpired,
            EventKind::UserCreated,
            EventKind::UserUpdated,
            EventKind::UserDeleted,
            EventKind::StreamProbeFailed,
            EventKind::AuthSignInSucceeded,
            EventKind::AuthSignInFailed,
            EventKind::AuthSignInThrottled,
            EventKind::AuthPermissionDenied,
            EventKind::FailoverGroupMemberSelected,
            EventKind::FailoverGroupExhausted,
            EventKind::FailoverGroupCircuitChanged,
            EventKind::FailoverGroupMemberSwitched,
            EventKind::StreamEnded,
        ];

        for (event, kind) in sample_event_of_every_kind() {
            let mapped = to_protocol_message(event).is_some();
            let expected = !HANDLED_ELSEWHERE.contains(&kind) && !NOT_ON_THE_WIRE.contains(&kind);
            assert_eq!(mapped, expected, "{kind:?}: wire-mapped={mapped}, expected={expected}");
        }
    }

    #[test]
    fn playlist_update_run_websocket_terminal_keeps_the_processing_identity() {
        let run_id = PlaylistUpdateRunId::from("websocket-run");
        let execution_order = PlaylistUpdateRunOrder::from(29);
        let mapped = to_protocol_message(EventMessage::PlaylistUpdate(PlaylistUpdateSummary::for_run(
            run_id.clone(),
            execution_order,
            PlaylistUpdateState::Partial,
        )))
        .expect("playlist update event is wire mapped");

        let ProtocolMessage::PlaylistUpdateResponse(terminal) = mapped.0 else {
            panic!("expected playlist update terminal response");
        };
        assert_eq!(terminal.run_id, Some(run_id));
        assert_eq!(terminal.execution_order, Some(execution_order));
        assert_eq!(terminal.state, PlaylistUpdateState::Partial);
    }

    #[test]
    fn playlist_update_run_websocket_terminal_names_the_processed_targets() {
        use shared::model::{SourceStats, TargetStats};
        let mut summary = PlaylistUpdateSummary::for_run(
            PlaylistUpdateRunId::from("websocket-run"),
            PlaylistUpdateRunOrder::from(30),
            PlaylistUpdateState::Partial,
        );
        summary.stats = vec![
            SourceStats {
                inputs: Vec::new(),
                targets: vec![TargetStats::success("Main TV"), TargetStats::failure("Kids")],
            },
            SourceStats { inputs: Vec::new(), targets: vec![TargetStats::success("Sport")] },
        ];
        let mapped = to_protocol_message(EventMessage::PlaylistUpdate(summary)).expect("wire mapped");
        let ProtocolMessage::PlaylistUpdateResponse(terminal) = mapped.0 else {
            panic!("expected playlist update terminal response");
        };
        assert_eq!(terminal.targets, ["Main TV", "Sport"]);

        let bare = to_protocol_message(EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(
            PlaylistUpdateState::Success,
        )))
        .expect("wire mapped");
        let ProtocolMessage::PlaylistUpdateResponse(terminal) = bare.0 else {
            panic!("expected playlist update terminal response");
        };
        assert_eq!(terminal.targets.len(), 0);
    }

    fn provider_fetch_failure() -> ProviderFetchFailure {
        ProviderFetchFailure {
            input: "i".into(),
            provider: "m3u".into(),
            kind: ProviderFailureKind::Transient,
            error_count: 1,
            message: None,
            retryable: true,
            needs_operator: false,
            partial: false,
        }
    }

    fn auth_audit(outcome: AuthAuditOutcome) -> EventMessage {
        EventMessage::AuthAudit(AuthAuditEvent {
            username: "u".into(),
            client_ip: "127.0.0.1".into(),
            outcome,
            permission: None,
        })
    }

    /// One `EventMessage` per `EventKind`; the length assert means a new
    /// variant cannot slip past the test above.
    ///
    /// Long by construction, and it has to stay one list for that assert to
    /// mean anything.
    #[allow(clippy::too_many_lines)]
    fn plugin_update(outcome: shared::model::PluginUpdateOutcome) -> EventMessage {
        EventMessage::PluginUpdate(shared::model::PluginUpdateEvent {
            outcome,
            plugin: "p".into(),
            from: "1.0.0".into(),
            to: "1.1.0".into(),
            source: "s".into(),
            reason: None,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn sample_event_of_every_kind() -> Vec<(EventMessage, shared::model::EventKind)> {
        use shared::model::{
            ActiveUserConnectionChange, ConfigType, ConnectionDenied, EventKind, NotificationDeadLetter,
            PlaylistUpdateState, PlaylistUpdateSummary, ScheduledTaskFailure, ServerLifecycleEvent, StreamProbeFailure,
            StreamProbeFailureReason, SystemInfo, UserLifecycleEvent, UserLifecycleState,
        };

        fn user_lifecycle(state: UserLifecycleState) -> EventMessage {
            EventMessage::UserLifecycle(UserLifecycleEvent::new("u".into(), "t".into(), state))
        }

        let samples = vec![
            EventMessage::ServerError("x".to_string()),
            EventMessage::ServerLifecycle(ServerLifecycleEvent::started("1".into(), "h:1".into())),
            EventMessage::ServerLifecycle(ServerLifecycleEvent::shutting_down("1".into(), "SIGTERM".into())),
            EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(0, 0)),
            EventMessage::ActiveProvider("p".into(), 1),
            EventMessage::ConfigChange(ConfigType::Config),
            EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(PlaylistUpdateState::Success)),
            EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::global("", "")),
            EventMessage::SystemInfoUpdate(Arc::new(SystemInfo {
                cpu_usage: 0.0,
                memory_usage: 0,
                memory_total: 0,
                net_rx_bytes_per_sec: 0.0,
                net_tx_bytes_per_sec: 0.0,
                net_rx_bytes_total: 0,
                net_tx_bytes_total: 0,
                disk_total_bytes: 0,
                disk_free_bytes: 0,
            })),
            EventMessage::LibraryScanProgress(LibraryScanProgressEvent {
                summary: LibraryScanSummary {
                    status: LibraryScanSummaryStatus::Success,
                    message: String::new(),
                    result: None,
                },
            }),
            EventMessage::LibraryScanProgress(LibraryScanProgressEvent {
                summary: LibraryScanSummary {
                    status: LibraryScanSummaryStatus::Error,
                    message: String::new(),
                    result: None,
                },
            }),
            EventMessage::RecordingChanged,
            EventMessage::RecordingProgress,
            EventMessage::RecordingRulesChanged,
            EventMessage::InputMetadataUpdatesCompleted("a".into()),
            EventMessage::InputMetadataUpdatesStarted("a".into()),
            EventMessage::InputMetadataUpdatesFailed(MetadataUpdateFailure::new("a".into(), 1, false, None)),
            EventMessage::DiskAlert(DiskAlert {
                level: DiskAlertLevel::Warn,
                total_bytes: 100,
                free_bytes: 5,
                used_bytes: 95,
                percent: 95.0,
            }),
            EventMessage::ConfigReloadFailed(ConfigReloadFailure {
                paths: "config.yml".to_string(),
                error: "boom".to_string(),
            }),
            EventMessage::PlaylistWatchChanged(WatchChanges::new("t".to_string(), Vec::new())),
            EventMessage::PlaylistWatchDisabled(WatchDisabled::new(
                "t".to_string(),
                WatchDisabledReason::InvalidPatterns,
            )),
            EventMessage::PlaylistWatchUnmatched(WatchUnmatched::new("t".to_string(), vec!["x".to_string()], 0)),
            recording_lifecycle(MsgKind::RecordingStarted),
            recording_lifecycle(MsgKind::RecordingCompleted),
            recording_lifecycle(MsgKind::RecordingFailed),
            EventMessage::ProviderFetchFailed(provider_fetch_failure()),
            EventMessage::ProviderPoolExhausted(ProviderPoolExhausted::new("i".into(), Vec::new())),
            EventMessage::ProviderPriorityFallback(ProviderPriorityFallback::new(
                "i".into(),
                "p".into(),
                1,
                2,
                Some(0),
            )),
            provider_account(ProviderAccountState::StatusChanged),
            provider_account(ProviderAccountState::Expiring),
            provider_account(ProviderAccountState::Expired),
            user_lifecycle(UserLifecycleState::Created),
            user_lifecycle(UserLifecycleState::Updated),
            user_lifecycle(UserLifecycleState::Deleted),
            EventMessage::ScheduledTaskFailed(ScheduledTaskFailure::new(
                shared::model::ScheduleTaskType::GeoIpUpdate,
                "boom".to_string(),
            )),
            EventMessage::NotificationDeadLettered(NotificationDeadLetter::new(
                shared::model::notification::registry::SYSTEM_ERROR,
                3,
                vec!["telegram".to_string()],
                0,
            )),
            EventMessage::ConnectionDenied(ConnectionDenied::new("u".into(), "1.2.3.4".into(), 1, 0)),
            EventMessage::StreamProbeFailed(StreamProbeFailure::new(
                "input".into(),
                "1".into(),
                "http://example.test/s".into(),
                StreamProbeFailureReason::Unreachable,
            )),
            auth_audit(AuthAuditOutcome::SignInSucceeded),
            auth_audit(AuthAuditOutcome::SignInFailed),
            auth_audit(AuthAuditOutcome::SignInThrottled),
            auth_audit(AuthAuditOutcome::PermissionDenied),
            EventMessage::MaintenanceChanged(Arc::default()),
            EventMessage::FailoverGroupMemberSelected {
                target_id: 1,
                group_vid: 10,
                member_vid: 11,
                tier: shared::model::failover_group::CapacityTier::Free,
            },
            EventMessage::FailoverGroupExhausted { target_id: 1, group_vid: 10 },
            EventMessage::FailoverGroupMemberSwitched {
                target_id: 1,
                group_vid: 10,
                from_member_vid: 11,
                to_member_vid: 12,
                reason: shared::model::failover_group::SwitchReason::UpstreamEof,
            },
            EventMessage::FailoverGroupCircuitChanged {
                input_name: "test".into(),
                input_stream_id: "1".into(),
                state: shared::model::failover_group::CircuitState::Closed,
            },
            EventMessage::FailoverOverridesChanged { targets: vec!["main".to_string()] },
            plugin_update(shared::model::PluginUpdateOutcome::Available),
            plugin_update(shared::model::PluginUpdateOutcome::Applied),
            plugin_update(shared::model::PluginUpdateOutcome::Failed),
            EventMessage::StreamEnded {
                username: "u".into(),
                uid: 1,
                virtual_id: 1,
                reason: shared::model::StreamEndedReason::Kicked,
            },
            EventMessage::PluginImportProgress(shared::model::PluginImportProgressEvent::new(
                Some("op-1".into()),
                Some("matchday".into()),
                shared::model::PluginImportPhase::Compiling,
                None,
                None,
            )),
            crate::api::model::sample_job_changed_event(),
            EventMessage::JobAlert(crate::api::model::sample_job_alert()),
            EventMessage::MetadataQueueChanged(shared::model::MetadataQueueCountsDto {
                pending_total: 2,
                pending_by_kind: vec![shared::model::MetadataQueueKindCountDto {
                    entry_type: shared::model::MetadataQueueKindDto::ResolveVod,
                    count: 2,
                }],
            }),
        ];
        assert_eq!(samples.len(), EventKind::ALL.len(), "add the new variant to this list");
        samples
            .into_iter()
            .map(|event| {
                let kind = event.kind();
                (event, kind)
            })
            .collect()
    }

    #[test]
    fn no_auth_websocket_identity_is_builtin_admin() {
        let mut mem = ProtocolHandlerMemory::default();

        set_no_auth_websocket_identity(&mut mem, Some(TOKEN_NO_AUTH.to_string()));
        let claims = websocket_claims(&mem).expect("claims");

        assert_eq!(mem.subject_id.as_deref(), Some("builtin:admin"));
        assert_eq!(mem.role, UserRole::Admin);
        assert_eq!(mem.permissions, PERM_ALL);
        assert_eq!(claims.subject_id, Some(UserId::builtin_admin()));
        assert_eq!(claims.roles, RoleSet::ADMIN);
        assert_eq!(claims.permission_schema_version, CURRENT_PERMISSION_SCHEMA_VERSION);
    }

    fn recording_claims(subject_id: Option<UserId>, permission_schema_version: u16) -> Claims {
        Claims {
            username: "alice".to_string(),
            iss: "test".to_string(),
            iat: 1,
            exp: i64::MAX,
            roles: RoleSet::ADMIN,
            permissions: Permission::RecordingRead.into(),
            pwd_version: 0,
            subject_id,
            permission_schema_version,
            opened_by: None,
        }
    }

    #[test]
    fn websocket_auth_rejects_stale_permission_schema() {
        let mut mem = ProtocolHandlerMemory::default();
        let claims = recording_claims(Some(UserId::from("web:alice")), CURRENT_PERMISSION_SCHEMA_VERSION - 1);

        assert!(!set_websocket_auth(&mut mem, "token".to_string(), &claims));
        assert!(mem.token.is_none());
        assert!(mem.subject_id.is_none());
    }

    #[test]
    fn websocket_auth_rejects_missing_subject() {
        let mut mem = ProtocolHandlerMemory::default();
        let claims = recording_claims(None, CURRENT_PERMISSION_SCHEMA_VERSION);

        assert!(!set_websocket_auth(&mut mem, "token".to_string(), &claims));
        assert!(mem.token.is_none());
        assert!(mem.subject_id.is_none());
    }

    #[test]
    fn current_websocket_auth_preserves_recording_authorization_context() {
        let mut mem = ProtocolHandlerMemory::default();
        let subject_id = UserId::from("web:alice");
        let claims = recording_claims(Some(subject_id.clone()), CURRENT_PERMISSION_SCHEMA_VERSION);

        assert!(set_websocket_auth(&mut mem, "token".to_string(), &claims));
        let Some(snapshot_claims) = websocket_claims(&mem) else {
            unreachable!("authenticated websocket must expose recording claims");
        };

        assert_eq!(snapshot_claims.subject_id, Some(subject_id));
        assert_eq!(snapshot_claims.permissions, claims.permissions);
        assert_eq!(snapshot_claims.roles, claims.roles);
        assert_eq!(snapshot_claims.permission_schema_version, CURRENT_PERMISSION_SCHEMA_VERSION);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn websocket_recording_snapshot_authentication_and_live_permissions() -> Result<(), Box<dyn std::error::Error>>
    {
        let recording_dto = shared::model::RecordingConfigDto { enabled: true, ..Default::default() };
        let recording_runtime = crate::model::RecordingConfig::from(&recording_dto);
        let alice_pwd_version = crate::model::WebAuthConfig::pwd_version_from_hash("alice-secret");
        let admin_pwd_version = crate::model::WebAuthConfig::pwd_version_from_hash("admin-secret");
        let web_ui_dto = shared::model::WebUiConfigDto {
            auth: Some(shared::model::WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..shared::model::WebAuthConfigDto::default()
            }),
            user_ui_enabled: true,
            ..shared::model::WebUiConfigDto::default()
        };
        let mut web_ui = crate::model::WebUiConfig::from(&web_ui_dto);
        if let Some(auth) = web_ui.auth.as_mut() {
            auth.t_users = Some(vec![
                crate::model::WebUiUser {
                    username: "alice".to_string(),
                    password_hash: "alice-secret".to_string(),
                    groups: vec!["admin".to_string()],
                },
                crate::model::WebUiUser {
                    username: "admin_valid".to_string(),
                    password_hash: "admin-secret".to_string(),
                    groups: vec!["admin".to_string()],
                },
            ]);
        }
        let config = crate::model::Config {
            video: Some(crate::model::VideoConfig {
                extensions: Vec::new(),
                web_search: None,
                recording: Some(recording_runtime),
            }),
            web_ui: Some(web_ui),
            ..crate::model::Config::default()
        };
        let state = Arc::new(crate::api::model::create_test_app_state(config));
        let web_auth = state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let verifier = TokenVerifier::from_config(&web_auth);

        let make_api_proxy = |level: shared::model::PlayerRecordingLevel| {
            let api_proxy_dto = shared::model::ApiProxyConfigDto {
                user: vec![shared::model::TargetUserDto {
                    target: "main".to_string(),
                    credentials: vec![shared::model::ProxyUserCredentialsDto {
                        username: "api_player".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: true,
                        player_features: Some(shared::model::PlayerFeaturesDto {
                            recording: Some(level),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                }],
                ..Default::default()
            };
            let mut api_proxy = crate::model::ApiProxyConfig::from(&api_proxy_dto);
            for tu in &mut api_proxy.user {
                for cred in &mut tu.credentials {
                    Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
                }
            }
            api_proxy
        };
        state.app_config.set_api_proxy(make_api_proxy(shared::model::PlayerRecordingLevel::Private)).unwrap();

        // 1. Authenticate, revoke subject, send RecordingSnapshotRequest -> no task data, error frame (fails before fix)
        let fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:12345".parse()?);
        let alice_token =
            crate::auth::create_jwt_web_user(&web_auth, "alice", PERM_ALL, alice_pwd_version, UserId::web("alice"))?;
        let mut mem_alice = ProtocolHandlerMemory::default();
        let auth_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::Auth(alice_token.clone()).to_bytes()?),
            &mut mem_alice,
            &state,
            true,
            Some(&verifier),
            &fp,
        )
        .await;
        assert!(matches!(auth_res, Some(ProtocolMessage::Authorized)));

        // Revoke alice's subject
        state.auth.token_revocations.revoke_subject(&UserId::web("alice"), i64::MAX).await?;

        let snapshot_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::RecordingSnapshotRequest.to_bytes()?),
            &mut mem_alice,
            &state,
            true,
            Some(&verifier),
            &fp,
        )
        .await;
        // Fails before fix: returns Some(RecordingSnapshotResponse { .. }) instead of error frame
        assert!(
            !matches!(snapshot_res, Some(ProtocolMessage::RecordingSnapshotResponse { .. })),
            "revoked subject must not receive task data"
        );
        assert!(
            matches!(snapshot_res, Some(ProtocolMessage::Unauthorized | ProtocolMessage::RecordingWsError { .. })),
            "revoked subject must receive an error frame, got: {snapshot_res:?}"
        );

        // 2. Withdraw recording for an API user in live config -> next snapshot is recording_forbidden
        let api_token = crate::auth::create_jwt_api_user(&web_auth, "api_player", UserId::api("api_player"))?;
        let mut mem_api = ProtocolHandlerMemory::default();
        let auth_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::Auth(api_token).to_bytes()?),
            &mut mem_api,
            &state,
            true,
            Some(&verifier),
            &fp,
        )
        .await;
        assert!(matches!(auth_res, Some(ProtocolMessage::Authorized)));

        assert!(super::api_user_can_receive(&state, &mem_api, &EventMessage::RecordingChanged));
        assert!(!super::api_user_can_receive(&state, &mem_alice, &EventMessage::RecordingChanged), "not an API user");

        // Withdraw recording permission in live config
        state.app_config.set_api_proxy(make_api_proxy(shared::model::PlayerRecordingLevel::None)).unwrap();
        assert!(!super::api_user_can_receive(&state, &mem_api, &EventMessage::RecordingChanged));

        let snapshot_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::RecordingSnapshotRequest.to_bytes()?),
            &mut mem_api,
            &state,
            true,
            Some(&verifier),
            &fp,
        )
        .await;
        assert!(
            matches!(
                snapshot_res,
                Some(ProtocolMessage::RecordingWsError { ref code }) if code == "recording_forbidden"
            ),
            "expected recording_forbidden error frame, got: {snapshot_res:?}"
        );

        // 3. Unchanged case: valid web admin still gets the snapshot
        let admin_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "admin_valid",
            PERM_ALL,
            admin_pwd_version,
            UserId::web("admin_valid"),
        )?;
        let mut mem_admin = ProtocolHandlerMemory::default();
        let auth_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::Auth(admin_token).to_bytes()?),
            &mut mem_admin,
            &state,
            true,
            Some(&verifier),
            &fp,
        )
        .await;
        assert!(matches!(auth_res, Some(ProtocolMessage::Authorized)));

        let snapshot_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::RecordingSnapshotRequest.to_bytes()?),
            &mut mem_admin,
            &state,
            true,
            Some(&verifier),
            &fp,
        )
        .await;
        assert!(
            matches!(snapshot_res, Some(ProtocolMessage::RecordingSnapshotResponse { .. })),
            "valid web admin must get snapshot, got: {snapshot_res:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_websocket_recording_snapshot_enforces_api_user_network_access(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use shared::model::NetworkAccessDto;

        let recording_dto = shared::model::RecordingConfigDto { enabled: true, ..Default::default() };
        let recording_runtime = crate::model::RecordingConfig::from(&recording_dto);
        let web_ui_dto = shared::model::WebUiConfigDto {
            auth: Some(shared::model::WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..shared::model::WebAuthConfigDto::default()
            }),
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            ..shared::model::WebUiConfigDto::default()
        };
        let web_ui = crate::model::WebUiConfig::from(&web_ui_dto);
        let config = crate::model::Config {
            video: Some(crate::model::VideoConfig {
                extensions: Vec::new(),
                web_search: None,
                recording: Some(recording_runtime),
            }),
            web_ui: Some(web_ui),
            ..crate::model::Config::default()
        };
        let state = Arc::new(crate::api::model::create_test_app_state(config));
        let web_auth = state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let verifier = TokenVerifier::from_config(&web_auth);

        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "api_player".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    player_features: Some(shared::model::PlayerFeaturesDto {
                        recording: Some(shared::model::PlayerRecordingLevel::Private),
                        ..Default::default()
                    }),
                    network_access: Some(NetworkAccessDto {
                        allowed_countries: None,
                        allowed_networks: Some(vec!["10.0.0.0/8".to_string()]),
                    }),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let mut api_proxy = crate::model::ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        state.app_config.set_api_proxy(api_proxy)?;

        let api_token = crate::auth::create_jwt_api_user(&web_auth, "api_player", UserId::api("api_player"))?;

        // 1. Authenticate with in-band Auth frame
        let mut mem = ProtocolHandlerMemory::default();
        let denied_fp = Fingerprint::new("denied".into(), "192.168.1.1".into(), "192.168.1.1:55000".parse()?);
        let auth_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::Auth(api_token.clone()).to_bytes()?),
            &mut mem,
            &state,
            true,
            Some(&verifier),
            &denied_fp,
        )
        .await;
        assert!(matches!(auth_res, Some(ProtocolMessage::Authorized)));

        // 2. Denied peer address gets no snapshot (forbidden frame)
        let denied_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::RecordingSnapshotRequest.to_bytes()?),
            &mut mem,
            &state,
            true,
            Some(&verifier),
            &denied_fp,
        )
        .await;
        assert!(
            matches!(
                denied_res,
                Some(ProtocolMessage::RecordingWsError { ref code }) if code == "recording_forbidden"
            ),
            "denied address must get recording_forbidden, got: {denied_res:?}"
        );

        // 3. Allowed peer address gets snapshot
        let allowed_fp = Fingerprint::new("allowed".into(), "10.0.0.1".into(), "10.0.0.1:55000".parse()?);
        let allowed_res = handle_protocol_message(
            Message::Binary(ProtocolMessage::RecordingSnapshotRequest.to_bytes()?),
            &mut mem,
            &state,
            true,
            Some(&verifier),
            &allowed_fp,
        )
        .await;
        assert!(
            matches!(allowed_res, Some(ProtocolMessage::RecordingSnapshotResponse { .. })),
            "allowed address must get snapshot, got: {allowed_res:?}"
        );

        Ok(())
    }

    #[test]
    fn lagged_main_event_receiver_resyncs_authorized_system_reader() {
        let handler = ProtocolHandler::Default(ProtocolHandlerMemory {
            token: Some("token".to_string()),
            permissions: Permission::SystemRead.into(),
            role: UserRole::User,
            ..ProtocolHandlerMemory::default()
        });

        assert_eq!(
            main_event_receive_error_action(&handler, &RecvError::Lagged(3)),
            MainEventReceiveErrorAction::ResyncStatus
        );
    }

    #[test]
    fn closed_main_event_receiver_terminates() {
        let handler = ProtocolHandler::Default(ProtocolHandlerMemory {
            permissions: Permission::SystemRead.into(),
            ..ProtocolHandlerMemory::default()
        });

        assert_eq!(
            main_event_receive_error_action(&handler, &RecvError::Closed),
            MainEventReceiveErrorAction::Terminate
        );
    }

    #[test]
    fn lagged_main_event_receiver_does_not_resync_before_handshake_or_authorization() {
        let version_handler = ProtocolHandler::Version(PROTOCOL_VERSION);
        let unauthorized_handler = ProtocolHandler::Default(ProtocolHandlerMemory::default());

        assert_eq!(
            main_event_receive_error_action(&version_handler, &RecvError::Lagged(1)),
            MainEventReceiveErrorAction::Continue
        );
        assert_eq!(
            main_event_receive_error_action(&unauthorized_handler, &RecvError::Lagged(1)),
            MainEventReceiveErrorAction::Continue
        );
    }

    #[test]
    fn test_websocket_runtime_events_allowed_for_admin() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::SystemRead.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::Admin;

        assert!(websocket_can_receive_runtime_events(&mem, &EventMessage::ServerError("err".to_string())));
    }

    #[test]
    fn test_websocket_runtime_events_allowed_for_system_read_user() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::SystemRead.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;

        assert!(websocket_can_receive_runtime_events(&mem, &EventMessage::ServerError("err".to_string())));
    }

    #[test]
    fn test_websocket_runtime_events_denied_without_system_read() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::ConfigRead.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;

        assert!(!websocket_can_receive_runtime_events(&mem, &EventMessage::ServerError("err".to_string())));
    }

    #[test]
    fn test_websocket_runtime_events_denied_for_default_permissions() {
        let mem = ProtocolHandlerMemory { role: UserRole::User, ..ProtocolHandlerMemory::default() };

        assert!(!websocket_can_receive_runtime_events(&mem, &EventMessage::ServerError("err".to_string())));
    }

    #[test]
    fn source_invalidation_reaches_playlist_reader_without_system_access() {
        use shared::model::ConfigType;
        let mem =
            ProtocolHandlerMemory { permissions: Permission::PlaylistRead.into(), ..ProtocolHandlerMemory::default() };
        assert!(websocket_can_receive_runtime_events(&mem, &EventMessage::ConfigChange(ConfigType::Sources)));
        assert!(!websocket_can_receive_runtime_events(&mem, &EventMessage::ConfigChange(ConfigType::Config)));
        assert!(!websocket_can_receive_runtime_events(
            &ProtocolHandlerMemory::default(),
            &EventMessage::ConfigChange(ConfigType::Sources)
        ));
    }

    #[test]
    fn test_websocket_playlist_progress_allowed_for_playlist_write_without_system_read() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::PlaylistWrite.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;

        assert!(websocket_can_receive_runtime_events(
            &mem,
            &EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::global("target", "step"))
        ));
    }

    #[test]
    fn test_websocket_library_progress_allowed_for_library_write_without_system_read() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::LibraryWrite.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;

        assert!(websocket_can_receive_runtime_events(
            &mem,
            &EventMessage::LibraryScanProgress(LibraryScanProgressEvent {
                summary: LibraryScanSummary {
                    status: LibraryScanSummaryStatus::Success,
                    message: "done".to_string(),
                    result: None,
                },
            })
        ));
    }

    #[test]
    fn test_websocket_recording_events_allowed_for_recording_read_user() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::RecordingRead.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;

        assert!(websocket_can_receive_runtime_events(&mem, &EventMessage::RecordingChanged));
        assert!(websocket_can_receive_runtime_events(&mem, &EventMessage::RecordingProgress));
        assert!(websocket_can_receive_runtime_events(&mem, &EventMessage::RecordingRulesChanged));
    }

    #[test]
    fn maintenance_event_needs_maintenance_read() {
        let event = EventMessage::MaintenanceChanged(Arc::default());
        let mut mem = ProtocolHandlerMemory {
            permissions: Permission::MaintenanceRead.into(),
            ..ProtocolHandlerMemory::default()
        };
        mem.role = UserRole::User;
        assert!(websocket_can_receive_runtime_events(&mem, &event));

        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::SystemRead.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;
        assert!(!websocket_can_receive_runtime_events(&mem, &event));
    }

    #[test]
    fn websocket_metadata_queue_event_needs_playlist_read_and_maps_counts() {
        use shared::model::{EventKind, MetadataQueueCountsDto, MetadataQueueKindCountDto, MetadataQueueKindDto};
        let counts = MetadataQueueCountsDto {
            pending_total: 3,
            pending_by_kind: vec![MetadataQueueKindCountDto { entry_type: MetadataQueueKindDto::ProbeLive, count: 3 }],
        };
        let event = EventMessage::MetadataQueueChanged(counts.clone());
        assert_eq!(event.kind(), EventKind::MetadataQueueChanged);
        assert_eq!(event.required_permission(), Permission::PlaylistRead);
        assert_eq!(EventKind::from_wire_name("metadata.queue.changed"), Some(EventKind::MetadataQueueChanged));

        let reader = ProtocolHandlerMemory {
            permissions: Permission::PlaylistRead.into(),
            role: UserRole::User,
            ..ProtocolHandlerMemory::default()
        };
        assert!(websocket_can_receive_runtime_events(&reader, &event));
        let system_only = ProtocolHandlerMemory {
            permissions: Permission::SystemRead.into(),
            role: UserRole::User,
            ..ProtocolHandlerMemory::default()
        };
        assert!(!websocket_can_receive_runtime_events(&system_only, &event));
        let write_only = ProtocolHandlerMemory {
            permissions: Permission::PlaylistWrite.into(),
            role: UserRole::User,
            ..ProtocolHandlerMemory::default()
        };
        assert!(!websocket_can_receive_runtime_events(&write_only, &event));

        let mapped = to_protocol_message(event).expect("metadata queue event is wire mapped");
        assert_eq!(mapped.1, "Metadata queue changed event");
        let ProtocolMessage::MetadataQueueChangedResponse(wire_counts) = mapped.0 else {
            panic!("expected metadata queue counts frame");
        };
        assert_eq!(wire_counts, counts);
    }

    #[test]
    fn a_second_of_progress_reports_produces_one_snapshot() {
        // A running capture reports growth many times a second and each
        // report costs a full per-session filtered snapshot. Throttling is
        // safe because the snapshot is rebuilt at send time, so a skipped
        // report is superseded rather than lost.
        let mut throttle = RecordingProgressThrottle::default();
        let start = std::time::Instant::now();

        let sent = (0..100)
            .filter(|tick| {
                // 100 reports spread across a single second.
                throttle.should_send(start + std::time::Duration::from_millis(tick * 10))
            })
            .count();

        assert_eq!(sent, 1, "a hundred progress reports in one second are worth one snapshot");
    }

    #[test]
    fn progress_resumes_once_the_second_has_passed() {
        // Throttling must not silence progress altogether.
        let mut throttle = RecordingProgressThrottle::default();
        let start = std::time::Instant::now();

        assert!(throttle.should_send(start), "the first report is always worth sending");
        assert!(!throttle.should_send(start + std::time::Duration::from_millis(999)));
        assert!(throttle.should_send(start + RECORDING_PROGRESS_MIN_GAP));
    }

    #[test]
    fn a_state_change_is_never_held_back_by_the_progress_timer() {
        // Terminal states, command results and quota changes arrive as
        // `RecordingChanged`; delaying one by up to a second would make a
        // finished recording look like it was still running.
        let mut throttle = RecordingProgressThrottle::default();
        let start = std::time::Instant::now();
        assert!(throttle.should_send(start), "consume the progress allowance");

        // `RecordingChanged` does not consult the throttle at all; it only
        // reports that a full snapshot just went out.
        throttle.note_full_snapshot(start + std::time::Duration::from_millis(10));

        assert!(
            !throttle.should_send(start + std::time::Duration::from_millis(500)),
            "and the next progress tick waits a full second from that snapshot"
        );
        assert!(throttle.should_send(start + std::time::Duration::from_millis(10) + RECORDING_PROGRESS_MIN_GAP));
    }

    #[test]
    fn test_websocket_recording_events_denied_without_recording_read() {
        let mut mem =
            ProtocolHandlerMemory { permissions: Permission::SystemRead.into(), ..ProtocolHandlerMemory::default() };
        mem.role = UserRole::User;

        assert!(!websocket_can_receive_runtime_events(&mem, &EventMessage::RecordingChanged));
    }

    fn recording_lifecycle(event: MsgKind) -> EventMessage {
        EventMessage::RecordingLifecycle(RecordingLifecycleMessage {
            event,
            programme_title: None,
            channel: None,
            effective_start: None,
            effective_end: None,
            visibility: None,
            output_filename: None,
            failure_reason: None,
        })
    }

    fn provider_account(state: ProviderAccountState) -> EventMessage {
        EventMessage::ProviderAccount(ProviderAccountEvent {
            state,
            username: "u".to_string(),
            provider: "p".to_string(),
            status: None,
            expires_at: None,
            message: "m".to_string(),
        })
    }
}
