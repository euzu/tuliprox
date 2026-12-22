//! Write routes of the failover group editor: save, reset and reassign a target's override section,
//! and start a playlist update for one target.

use super::{
    enabled_target, error_response, json_error, load_stored, path_string, respond, respond_with, ApiError, ApiResult,
    TargetQuery,
};
use crate::api::{
    api_utils::failover_group_hot_apply::try_hot_apply,
    endpoints::v1_api_playlist::{
        enqueue_manual_playlist_update, resolve_manual_playlist_update_targets, ManualUpdateEnqueueError,
    },
    model::{AppState, EventMessage},
};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{post, put},
    Json, Router,
};
use log::error;
use shared::model::{
    FailoverGroupConflictDto, FailoverGroupSaveResultDto, OperationRunAccepted, PlaylistUpdateRequestDto,
    ReassignOverridesRequestDto, ResetMemberCircuitRequestDto, SaveOverridesRequestDto,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::oneshot;
use tuliprox_core::model::TargetOverridesEntry;
use tuliprox_repository::{reassign_failover_section, write_failover_section, FailoverWriteError};
use tuliprox_session::failover_group::member_key;

/// How long a save waits for its changes to reach running groups. A playlist update of the target can hold
/// them back for much longer; the changes then follow in the background.
const HOT_APPLY_WAIT: Duration = Duration::from_secs(1);

pub(super) fn write_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/failover/overrides", put(put_overrides).delete(delete_overrides))
        .route("/failover/overrides/reassign", post(post_reassign))
        .route("/failover/apply", post(post_apply))
        .route("/failover/member-circuit/reset", post(post_reset_circuit))
}

#[derive(serde::Deserialize)]
struct DeleteQuery {
    target: String,
    expected_etag: String,
}

impl From<FailoverWriteError> for ApiError {
    fn from(err: FailoverWriteError) -> Self {
        match err {
            FailoverWriteError::Conflict { current_etag } => {
                json_error(StatusCode::CONFLICT, &FailoverGroupConflictDto { current_etag })
            }
            FailoverWriteError::Invalid(findings) => json_error(StatusCode::UNPROCESSABLE_ENTITY, &findings),
            FailoverWriteError::Locked(message) => error_response(StatusCode::LOCKED, message),
            FailoverWriteError::Io(err) => {
                error!("Failed to write failover overrides: {err}");
                error_response(StatusCode::INTERNAL_SERVER_ERROR, err)
            }
        }
    }
}

fn notify_changed(state: &AppState, targets: Vec<String>) {
    state.event_manager.send_event(EventMessage::FailoverOverridesChanged { targets });
}

fn save_result(entry: Option<&TargetOverridesEntry>, hot_applied: bool) -> FailoverGroupSaveResultDto {
    FailoverGroupSaveResultDto {
        etag: entry.map(|entry| entry.etag.to_string()),
        file: entry.map(|entry| path_string(&entry.file)),
        hot_applied,
    }
}

async fn put_overrides(
    State(state): State<Arc<AppState>>,
    Query(query): Query<TargetQuery>,
    Json(request): Json<SaveOverridesRequestDto>,
) -> Response {
    respond(save_overrides(&state, &query.target, request).await)
}

/// Writes the section (an empty one removes it) and hot applies it when only order or policy changed.
async fn save_overrides(
    state: &Arc<AppState>,
    target_name: &str,
    request: SaveOverridesRequestDto,
) -> ApiResult<FailoverGroupSaveResultDto> {
    let (target, _) = enabled_target(state, target_name)?;
    let SaveOverridesRequestDto { expected_etag, overrides } = request;
    let entry =
        write_failover_section(&state.app_config, &target.name, expected_etag.as_deref(), Some(overrides)).await?;
    let hot_applied = match &entry {
        Some(entry) => hot_apply_saved(state, &target.name, entry).await,
        None => false,
    };
    notify_changed(state, vec![target.name.clone()]);
    Ok(save_result(entry.as_deref(), hot_applied))
}

/// Hot applies a saved section and answers whether that happened within [`HOT_APPLY_WAIT`]. Later success is
/// announced like any other change.
async fn hot_apply_saved(state: &Arc<AppState>, target: &str, entry: &Arc<TargetOverridesEntry>) -> bool {
    let (done, outcome) = oneshot::channel();
    let (state, target, entry) = (Arc::clone(state), target.to_string(), Arc::clone(entry));
    tokio::spawn(async move {
        let applied = try_hot_apply(&state, &target, &entry).await;
        if done.send(applied).is_err() && applied {
            notify_changed(&state, vec![target]);
        }
    });
    matches!(tokio::time::timeout(HOT_APPLY_WAIT, outcome).await, Ok(Ok(true)))
}

async fn delete_overrides(State(state): State<Arc<AppState>>, Query(query): Query<DeleteQuery>) -> Response {
    respond(reset_overrides(&state, query).await)
}

/// Removes the whole section of a target, also one whose target no longer exists.
async fn reset_overrides(state: &AppState, query: DeleteQuery) -> ApiResult<FailoverGroupSaveResultDto> {
    write_failover_section(&state.app_config, &query.target, Some(&query.expected_etag), None).await?;
    notify_changed(state, vec![query.target]);
    Ok(save_result(None, false))
}

async fn post_reassign(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ReassignOverridesRequestDto>,
) -> Response {
    respond(reassign_overrides(&state, request).await)
}

/// Moves the section of `from` (typically an orphan) to the target `to`, which must have failover groups enabled.
async fn reassign_overrides(
    state: &AppState,
    request: ReassignOverridesRequestDto,
) -> ApiResult<FailoverGroupSaveResultDto> {
    let ReassignOverridesRequestDto { from, to, expected_etag } = request;
    enabled_target(state, &to)?;
    let entry = reassign_failover_section(&state.app_config, &from, &to, &expected_etag).await?;
    notify_changed(state, vec![from, to]);
    Ok(save_result(Some(&entry), false))
}

async fn post_apply(State(state): State<Arc<AppState>>, Query(query): Query<TargetQuery>) -> Response {
    respond_with(StatusCode::ACCEPTED, apply_response(&state, &query.target))
}

/// Queues a manual playlist update (default policy) for exactly this target.
fn apply_response(state: &AppState, target_name: &str) -> ApiResult<OperationRunAccepted> {
    let (target, _) = enabled_target(state, target_name)?;
    let request = PlaylistUpdateRequestDto { targets: vec![target.name.clone()], ..Default::default() };
    let sources = state.app_config.sources.load_full();
    let targets = resolve_manual_playlist_update_targets(&sources, &request)
        .map_err(|err| error_response(StatusCode::BAD_REQUEST, err))?;
    match enqueue_manual_playlist_update(
        state.playlist_updates.queue.as_ref(),
        shared::model::JobSourceDto::with_id(shared::model::JobSourceKind::Failover, target_name),
        Arc::new(targets),
        &sources,
        None,
        None,
        false,
    ) {
        Ok(run_id) => Ok(OperationRunAccepted::playlist_update(run_id)),
        // Same answer as the REST playlist endpoints: a `JobRejectedDto` body and `Retry-After`.
        Err(rejected @ ManualUpdateEnqueueError::Rejected(_)) => Err(ApiError(Box::new(rejected.into_response()))),
    }
}

async fn post_reset_circuit(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ResetMemberCircuitRequestDto>,
) -> Response {
    match reset_member_circuit(&state, request).await {
        Ok(()) => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            response
                .headers_mut()
                .insert(axum::http::header::CACHE_CONTROL, axum::http::header::HeaderValue::from_static("no-store"));
            response
        }
        Err(ApiError(response)) => *response,
    }
}

/// Re-enables one paused member of the stored group; its paused input circuit closes with it.
async fn reset_member_circuit(state: &AppState, request: ResetMemberCircuitRequestDto) -> ApiResult<()> {
    let (target, _) = enabled_target(state, &request.target)?;
    let stored = load_stored(state, &target).await;
    let Some(group) = stored.groups.get(&request.group) else {
        return Err(error_response(StatusCode::NOT_FOUND, format!("Failover group {} not found", request.group.get())));
    };
    let Some(member) = group.members.iter().find(|member| {
        member.input_name.as_ref() == request.member.input
            && member.input_stream_id.as_ref() == request.member.stream_id
    }) else {
        return Err(error_response(
            StatusCode::NOT_FOUND,
            format!(
                "Member {}/{} not found in failover group {}",
                request.member.input,
                request.member.stream_id,
                request.group.get()
            ),
        ));
    };
    let key = member_key(member);
    state.member_health.reset_circuit(&key);
    Ok(())
}
