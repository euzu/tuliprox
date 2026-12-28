use super::{ManualUpdateEnqueueError, PLAYLIST_UPDATE_STATUS_READ_CONCURRENCY};
use crate::{
    api::{
        auth_middleware::{
            authenticate, check_permission, effective_permissions, rejection_for, validate_api_user, ApiUserAccess,
            VerifiedClaims,
        },
        model::{AppState, PlaylistUpdateJob, PlaylistUpdateSubmit},
    },
    auth::{AuthBearer, Fingerprint},
    model::{ProcessTargets, SourcesConfig},
};
use axum::{
    extract::{FromRequestParts, Query, Request, State},
    http::{header::IF_MATCH, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use log::{debug, error};
use serde::Deserialize;
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{
        permission::Permission, InputPlaylistUpdateStatusDto, InputType, InputUpdateAction, InputUpdateCapabilities,
        InputUpdateRequest, JobSourceDto, OperationRunAccepted, PersistedPlaylistUpdateClusterState,
        PersistedPlaylistUpdateClusterStatusDto, PersistedPlaylistUpdateInputResult, PlaylistUpdateRequestDto,
        PlaylistUpdateRequestPayload, PlaylistUpdateRunId, PlaylistUpdateScopeDto, PlaylistUpdateState,
        PlaylistUpdateStatusDto, PlaylistUpdateViewSnapshotDto, XtreamCluster,
    },
    utils::sanitize_sensitive_info,
};
use std::sync::Arc;

/// Queues one playlist update and returns its run id.
///
/// When an identical update is already waiting, the request is folded into it
/// and that update's run id is returned instead.
pub(in crate::api) fn enqueue_manual_playlist_update(
    queue: &dyn PlaylistUpdateSubmit,
    source: JobSourceDto,
    targets: Arc<ProcessTargets>,
    resolved_from: &SourcesConfig,
    input_action: Option<InputUpdateRequest>,
    expected_scope: Option<PlaylistUpdateScopeDto>,
    replace_target_contents: bool,
) -> Result<PlaylistUpdateRunId, ManualUpdateEnqueueError> {
    let mut job = PlaylistUpdateJob::new(targets).resolved_against(resolved_from);
    job.input_action = input_action;
    job.expected_scope = expected_scope;
    job.replace_target_contents = replace_target_contents;
    let accepted = queue.submit(source, job)?;
    Ok(PlaylistUpdateRunId::from(accepted.id))
}

pub(super) async fn playlist_update(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    headers: HeaderMap,
    axum::extract::Json(payload): axum::extract::Json<PlaylistUpdateRequestPayload>,
) -> impl axum::response::IntoResponse + Send {
    let request = payload.into_request();
    let input_action = match request.manual_input_update() {
        Ok(action) => action,
        Err(error) => {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": error}))).into_response()
        }
    };
    let sources = app_state.app_config.sources.load_full();
    // The library gate belongs to an actual library scan only: a TV
    // or music-radio rebuild resolves its input type here first and
    // never requires the local library or the library permission.
    let needs_library_scan = input_action.as_ref().is_some_and(|manual| {
        manual.action == InputUpdateAction::Rescan
            && sources.inputs.iter().any(|input| {
                input.id == manual.input_id
                    && matches!(input.playlist_update_input_type(), InputType::Library | InputType::MusicLibrary)
            })
    });
    if needs_library_scan {
        let config = app_state.app_config.config.load();
        if !config.library.as_ref().is_some_and(|library| library.enabled) {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Library is not enabled"})))
                .into_response();
        }
        if config.web_ui.as_ref().and_then(|web| web.auth.as_ref()).is_some() {
            let Some(axum::Extension(VerifiedClaims(claims))) = &claims else {
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            };
            if check_permission::<{ Permission::LibraryWrite as u32 }>(&app_state, claims, None).is_err() {
                return axum::http::StatusCode::FORBIDDEN.into_response();
            }
        }
    }
    let batch_action = input_action.is_some_and(|action| {
        sources.inputs.iter().any(|input| input.id == action.input_id && input.playlist_update_input_type().is_batch())
    });
    let expected_scope = if let Some(revision) = headers.get(IF_MATCH) {
        let scope = sources.playlist_update_scope();
        if revision.to_str().ok() != Some(scope.revision().as_str()) {
            return (StatusCode::PRECONDITION_FAILED, axum::Json(json!({"error": "Playlist update scope changed"})))
                .into_response();
        }
        Some(scope)
    } else if request.replace_target_contents {
        return (
            StatusCode::PRECONDITION_REQUIRED,
            axum::Json(json!({"error": "Replacing target contents requires If-Match"})),
        )
            .into_response();
    } else if batch_action {
        return (
            StatusCode::PRECONDITION_REQUIRED,
            axum::Json(json!({"error": "Manual batch updates require If-Match"})),
        )
            .into_response();
    } else {
        None
    };
    let process_targets = resolve_manual_playlist_update_targets(&sources, &request);
    match process_targets {
        Ok(valid_targets) => {
            let valid_targets = Arc::new(valid_targets);
            match enqueue_manual_playlist_update(
                app_state.playlist_updates.queue.as_ref(),
                crate::api::endpoints::jobs_api::api_job_source(claims.as_ref()),
                valid_targets,
                &sources,
                input_action,
                expected_scope,
                request.replace_target_contents,
            ) {
                Ok(run_id) => {
                    (axum::http::StatusCode::ACCEPTED, axum::Json(OperationRunAccepted::playlist_update(run_id)))
                        .into_response()
                }
                Err(error) => {
                    debug!("Manual playlist update not queued: {error:?}");
                    error.into_response()
                }
            }
        }
        Err(err) => {
            error!("Failed playlist update {}", sanitize_sensitive_info(&err.to_string()));
            (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response()
        }
    }
}

fn target_has_enabled_input(sources: &SourcesConfig, target_id: u16) -> bool {
    sources.sources.iter().any(|source| {
        source.targets.iter().any(|target| target.id == target_id)
            && source
                .inputs
                .iter()
                .any(|input_name| sources.get_input_by_name(input_name).is_some_and(|input| input.enabled))
    })
}

pub(in crate::api) fn resolve_manual_playlist_update_targets(
    sources: &SourcesConfig,
    request: &PlaylistUpdateRequestDto,
) -> Result<ProcessTargets, TuliproxError> {
    let manual_action =
        request.manual_input_update().map_err(|error| TuliproxError::ConfigSource(error.to_string()))?;
    if request.replace_target_contents {
        if request.target_ids.as_ref().is_none_or(Vec::is_empty) {
            return Err(TuliproxError::ConfigSource("Replacing target contents requires explicit target IDs"));
        }
        if manual_action.is_some_and(|manual| !matches!(manual.action, InputUpdateAction::Provider(_))) {
            return Err(TuliproxError::ConfigSource("Replacing target contents requires a provider update policy"));
        }
    }
    let manual_input = if let Some(manual) = manual_action {
        let input = sources
            .inputs
            .iter()
            .find(|input| input.id == manual.input_id)
            .ok_or_else(|| TuliproxError::ConfigSource(format!("No input found for id {}", manual.input_id)))?;
        let input_type = input.playlist_update_input_type();
        if !InputUpdateCapabilities::for_input_type(input_type, input.enabled).supports_action(manual.action) {
            return Err(TuliproxError::ConfigSource("Manual action is not supported for this input".to_string()));
        }
        // Legacy non-batch input_refresh requests retain the existing name resolution.
        if (request.input_action.is_some() || input_type.is_batch()) && request.target_ids.is_none() {
            return Err(TuliproxError::ConfigSource("Manual input actions require explicit target IDs".to_string()));
        }
        Some(input)
    } else {
        None
    };
    let Some(target_ids) = request.target_ids.as_deref() else {
        let targets = (!request.targets.is_empty()).then_some(&request.targets);
        return sources.validate_targets(targets);
    };
    if !request.targets.is_empty() {
        return Err(TuliproxError::ConfigSource(
            "Manual playlist update cannot contain both target names and target IDs".to_string(),
        ));
    }
    if target_ids.is_empty() {
        return Err(TuliproxError::ConfigSource(
            "Manual playlist update target ID selection must not be empty".to_string(),
        ));
    }

    let mut targets = Vec::with_capacity(target_ids.len());
    let mut target_names = Vec::with_capacity(target_ids.len());
    for target_id in target_ids {
        let Some(target) = sources.get_target_by_id(*target_id) else {
            return Err(TuliproxError::ConfigSource(format!("No target found for id {target_id}")));
        };
        if manual_input.is_some_and(|input| {
            !sources.sources.iter().any(|source| {
                source.inputs.contains(&input.name) && source.targets.iter().any(|target| target.id == *target_id)
            })
        }) {
            return Err(TuliproxError::ConfigSource("Target does not belong to the selected input".to_string()));
        }
        if request.replace_target_contents && !target.enabled {
            return Err(TuliproxError::ConfigSource(format!(
                "Target '{}' must be active to replace its contents",
                target.name
            )));
        }
        if request.replace_target_contents && manual_input.is_none() && target_has_enabled_input(sources, *target_id) {
            return Err(TuliproxError::ConfigSource(format!(
                "Target '{}' has an enabled input; replacing target contents requires a provider update policy",
                target.name
            )));
        }
        targets.push(target.id);
        target_names.push(target.name.clone());
    }

    Ok(ProcessTargets {
        enabled: true,
        inputs: sources.inputs.iter().map(|input| input.id).collect(),
        targets,
        target_names,
    })
}

pub(super) async fn read_playlist_update_input_status(
    read: impl FnOnce() -> crate::processing::input_cache::InputStatus + Send + 'static,
) -> Result<crate::processing::input_cache::InputStatus, axum::http::StatusCode> {
    tokio::task::spawn_blocking(read).await.map_err(|error| {
        error!("Playlist update status reader failed: {error}");
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    })
}

pub(super) async fn playlist_update_status(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> Result<axum::Json<PlaylistUpdateStatusDto>, axum::http::StatusCode> {
    let sources = app_state.app_config.sources.load_full();
    let revision = sources.playlist_update_scope().revision();
    playlist_update_status_for_sources(&app_state, &sources, &revision).await.map(axum::Json)
}

#[derive(Deserialize)]
pub(super) struct PlaylistUpdateStatusQuery {
    #[serde(default)]
    include_scope: bool,
}

pub(super) async fn playlist_update_status_response(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<PlaylistUpdateStatusQuery>,
) -> Result<Response, StatusCode> {
    if !query.include_scope {
        return playlist_update_status(State(app_state)).await.map(IntoResponse::into_response);
    }
    playlist_update_view_snapshot(&app_state, true).await
}

pub(super) async fn playlist_update_status_protected(
    State(app_state): State<Arc<AppState>>,
    AuthBearer(token): AuthBearer,
    Query(query): Query<PlaylistUpdateStatusQuery>,
    request: Request,
) -> Response {
    let claims = match authenticate(&app_state, &token).await {
        Ok(claims) => claims,
        Err(error) => return rejection_for(error),
    };
    if claims.subject_id.as_ref().is_some_and(shared::model::UserId::is_api) {
        let (mut parts, _) = request.into_parts();
        let fingerprint = match Fingerprint::from_request_parts(&mut parts, &app_state).await {
            Ok(fp) => fp,
            Err(err) => return err.into_response(),
        };
        if let Err(err) = validate_api_user(&app_state, &claims, ApiUserAccess::Any, &fingerprint) {
            return rejection_for(err);
        }
    }
    if !query.include_scope {
        if let Err(error) = check_permission::<{ Permission::PlaylistRead as u32 }>(&app_state, &claims, None) {
            return rejection_for(error);
        }
        return playlist_update_status(State(app_state)).await.into_response();
    }
    if let Err(error) = check_permission::<{ Permission::SourceRead as u32 }>(&app_state, &claims, None) {
        return rejection_for(error);
    }
    let can_read_status = effective_permissions(&app_state, &claims).contains(Permission::PlaylistRead);
    if !can_read_status {
        if let Err(error) = check_permission::<{ Permission::PlaylistWrite as u32 }>(&app_state, &claims, None) {
            return rejection_for(error);
        }
    }
    playlist_update_view_snapshot(&app_state, can_read_status).await.into_response()
}

async fn playlist_update_view_snapshot(app_state: &AppState, can_read_status: bool) -> Result<Response, StatusCode> {
    let sources = app_state.app_config.sources.load_full();
    let scope = sources.playlist_update_scope();
    let revision = scope.revision();
    let status = if can_read_status {
        playlist_update_status_for_sources(app_state, &sources, &revision).await?
    } else {
        PlaylistUpdateStatusDto::default()
    };
    Ok(axum::Json(PlaylistUpdateViewSnapshotDto { status, scope, revision }).into_response())
}

async fn playlist_update_status_for_sources(
    app_state: &AppState,
    sources: &SourcesConfig,
    scope_revision: &str,
) -> Result<PlaylistUpdateStatusDto, StatusCode> {
    let storage_dir = app_state.app_config.config.load().storage_dir.clone();
    let inputs = sources.inputs.clone();
    let status_reads = futures::stream::iter(inputs.into_iter().map(|input| {
        let storage_dir = storage_dir.clone();
        let input_name = input.name.clone();
        async move {
            let storage_path =
                crate::processing::input_cache::resolve_input_storage_path(&storage_dir, &input_name).await;
            let input_status = read_playlist_update_input_status(move || {
                crate::processing::input_cache::load_input_status(&storage_path)
            })
            .await?;
            Ok::<_, axum::http::StatusCode>((input, input_status))
        }
    }));
    let status_reads = {
        use futures::StreamExt as _;
        status_reads.buffered(PLAYLIST_UPDATE_STATUS_READ_CONCURRENCY)
    };
    let input_statuses: Vec<_> = futures::StreamExt::collect(status_reads).await;
    let input_statuses = input_statuses.into_iter().collect::<Result<Vec<_>, _>>()?;
    let mut statuses = Vec::with_capacity(input_statuses.len());
    for (input, input_status) in input_statuses {
        let cluster_based = input.input_type.is_xtream() || input.input_type.is_stalker();
        let last_update =
            input_status.clusters.values().map(|cluster| cluster.timestamp).filter(|timestamp| *timestamp > 0).max();
        let clusters = if cluster_based || input.input_type == InputType::M3u {
            [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series]
                .into_iter()
                .filter_map(|cluster| {
                    input_status.clusters.get(cluster.as_ref()).map(|persisted| {
                        PersistedPlaylistUpdateClusterStatusDto {
                            cluster,
                            status: match &persisted.status {
                                crate::processing::input_cache::ClusterState::Ok => {
                                    PersistedPlaylistUpdateClusterState::Ok
                                }
                                crate::processing::input_cache::ClusterState::Failed => {
                                    PersistedPlaylistUpdateClusterState::Failed
                                }
                            },
                            timestamp: persisted.timestamp,
                            last_update: persisted.last_update,
                        }
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let last_input_update = input_status.last_input_update.or_else(|| {
            // Legacy cluster-free inputs already persisted a general default status.
            // Do not infer an aggregate input/target or Quality result from clusters.
            if cluster_based {
                return None;
            }
            input_status.clusters.get("default").filter(|status| status.timestamp > 0).map(|status| {
                PersistedPlaylistUpdateInputResult {
                    state: match status.status {
                        crate::processing::input_cache::ClusterState::Ok => PlaylistUpdateState::Success,
                        crate::processing::input_cache::ClusterState::Failed => PlaylistUpdateState::Failure,
                    },
                    timestamp: status.timestamp,
                }
            })
        });
        statuses.push(InputPlaylistUpdateStatusDto { input_id: input.id, last_update, last_input_update, clusters });
    }
    let active_updates = app_state
        .event_manager
        .playlist_update_snapshot()
        .into_iter()
        .filter(|event| event.scope_revision.as_deref().is_none_or(|revision| revision == scope_revision))
        .filter(|event| event.input_id.is_some_and(|id| statuses.iter().any(|status| status.input_id == id)))
        .collect();
    Ok(PlaylistUpdateStatusDto { inputs: statuses, active_updates })
}

pub(in crate::api) fn imdb_update_result_to_response(
    result: Result<usize, crate::processing::imdb::ImdbUpdateError>,
) -> Response {
    match result {
        Ok(rows) => (StatusCode::OK, axum::Json(shared::model::ImdbUpdateResponseDto { rows })).into_response(),
        Err(crate::processing::imdb::ImdbUpdateError::Disabled) => StatusCode::BAD_REQUEST.into_response(),
        Err(crate::processing::imdb::ImdbUpdateError::AlreadyRunning) => StatusCode::CONFLICT.into_response(),
        Err(crate::processing::imdb::ImdbUpdateError::Cancelled) => (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "error": "IMDb ratings update was cancelled",
                "reason": "cancelled"
            })),
        )
            .into_response(),
        Err(crate::processing::imdb::ImdbUpdateError::Expired) => (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "error": "IMDb ratings update expired while waiting",
                "reason": "expired"
            })),
        )
            .into_response(),
        Err(crate::processing::imdb::ImdbUpdateError::DownloadFailed(_)) => StatusCode::BAD_GATEWAY.into_response(),
        Err(err) => {
            error!("IMDb ratings update failed: {err}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Queues an `IMDb` ratings update and answers once it finished, as before the queue.
pub(super) async fn imdb_update(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
) -> Response {
    use shared::model::JOB_LANE_IMDB_RATINGS_UPDATE;
    if !app_state.app_config.config.load().is_imdb_enabled() {
        return imdb_update_result_to_response(Err(crate::processing::imdb::ImdbUpdateError::Disabled));
    }
    let source = crate::api::endpoints::jobs_api::api_job_source(claims.as_ref());
    let (_, completion) = match app_state.system_jobs.submit_imdb_update_and_wait(source) {
        Ok(submitted) => submitted,
        Err(rejection) => {
            return crate::api::endpoints::jobs_api::job_rejection_response(JOB_LANE_IMDB_RATINGS_UPDATE, &rejection)
        }
    };
    let job = completion.await;
    imdb_update_result_to_response(crate::api::model::imdb_job_result(job.as_ref()))
}
