//! Maintenance check: a new playback request for an input in maintenance gets the
//! maintenance clip instead of a provider connection.
//!
//! Requests that continue something already admitted pass: the DVR's internal
//! proxy user (the DVR gate decided before it reserved the slot) and requests
//! carrying a slot reserved for them.

use super::{record_connect_failed_attempt, ConnectFailedAttempt};
use crate::{
    api::{
        endpoints::hls_api::hls_custom_video_manifest_response,
        model::{create_custom_video_stream_response, AppState, CustomVideoStreamType, UserSession},
    },
    auth::Fingerprint,
    model::{ConfigInput, ProxyUserCredentials},
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use log::info;
use shared::{
    model::{ConnectFailureReason, FailureStage, StreamChannel},
    utils::sanitize_sensitive_info,
};
use std::sync::Arc;

/// A session that is counted against the user's connections is a running playback; a request
/// for it continues that playback. A known but uncounted session (prepared, preserved, expired)
/// would be admitted anew.
pub(crate) fn is_running_playback(user_session: Option<&UserSession>) -> bool {
    user_session.is_some_and(|session| session.lifecycle.is_counted())
}

/// The maintenance answer for a new playback, given before admission so it neither counts
/// against the user's connections nor evicts anything. A HEAD probe serves no stream, so it
/// leaves no trace in the history or the log.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn maintenance_rejection_response(
    app_state: &Arc<AppState>,
    fingerprint: &Fingerprint,
    user: &ProxyUserCredentials,
    stream_channel: StreamChannel,
    input: &ConfigInput,
    req_headers: &HeaderMap,
    is_hls: bool,
    is_head: bool,
) -> axum::response::Response {
    if !is_head {
        record_connect_failed_attempt(ConnectFailedAttempt {
            app_state,
            fingerprint,
            user,
            stream_channel,
            provider_name: Arc::clone(&input.name),
            req_headers,
            reason: ConnectFailureReason::Maintenance,
            failure_stage: FailureStage::Admission,
        });
    }
    if is_hls {
        return hls_custom_video_manifest_response(
            app_state,
            user,
            CustomVideoStreamType::Maintenance,
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    create_custom_video_stream_response(
        &app_state.provider_stream_ctx(),
        &fingerprint.addr,
        CustomVideoStreamType::Maintenance,
    )
    .into_response()
}

/// The info line for one served maintenance stream. The channel title goes
/// through the log sanitizer; no URL is logged.
pub(super) fn maintenance_served_log_line(username: &str, title: &str, virtual_id: u32) -> String {
    format!(
        "Maintenance mode: serving maintenance stream to user {username} for channel '{}' (virtual_id {virtual_id})",
        sanitize_sensitive_info(title)
    )
}

pub(super) fn log_maintenance_stream_served(username: &str, title: &str, virtual_id: u32) {
    info!("{}", maintenance_served_log_line(username, title, virtual_id));
}

pub(crate) fn blocks_new_playback(
    app_state: &AppState,
    input: &ConfigInput,
    user: &ProxyUserCredentials,
    has_preacquired_handle: bool,
) -> bool {
    !has_preacquired_handle && !user.is_recording_proxy_user() && app_state.maintenance.is_in_maintenance(&input.name)
}
