//! `/api/v1/jobs`: every background job lane, its queue, running jobs, history and metrics.
//!
//! * `GET    /jobs`                     every lane the caller may read
//! * `GET    /jobs/metrics`             just their metrics
//! * `GET    /jobs/{lane}`              one lane
//! * `GET    /jobs/{lane}/{id}`         one job
//! * `DELETE /jobs/{lane}/{id}`         cancel a waiting job, or ask a running one to stop
//! * `POST   /jobs/{lane}/{id}/promote` move a waiting job to the front
//!
//! Reading a lane takes [`job_lane_read_permission`], changing it
//! [`job_lane_write_permission`]. With web auth on, the routes also sit behind
//! the playlist permission layers, the permissions of the only lane today.

use crate::api::{
    auth_middleware::{effective_permissions, permission_layer, VerifiedClaims},
    model::AppState,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde_json::json;
use shared::model::{job_lane_read_permission, job_lane_write_permission, permission::Permission};
use std::sync::Arc;
use tuliprox_jobs::{JobActionError, LaneHandle};

type Claims = Option<Extension<VerifiedClaims>>;

/// Whether the caller holds `permission`. Without web auth there are no claims and every caller may.
fn allowed(app_state: &Arc<AppState>, claims: &Claims, permission: Permission) -> bool {
    match claims {
        Some(Extension(VerifiedClaims(claims))) => effective_permissions(app_state, claims).contains(permission),
        None => !web_auth_enabled(app_state),
    }
}

fn web_auth_enabled(app_state: &AppState) -> bool {
    let config = app_state.app_config.config.load();
    let web_ui_enabled = config.web_ui.as_ref().is_some_and(|web_ui| web_ui.enabled);
    crate::api::main_api::is_web_auth_enabled(&config, web_ui_enabled)
}

fn not_found(lane: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": format!("No job lane `{lane}`")}))).into_response()
}

/// The lane, if it exists and the caller may read it. An unreadable lane answers like a missing one.
fn readable_lane(app_state: &Arc<AppState>, claims: &Claims, lane: &str) -> Result<Arc<dyn LaneHandle>, Box<Response>> {
    match app_state.jobs.lane(lane) {
        Some(handle) if allowed(app_state, claims, job_lane_read_permission(lane)) => Ok(handle),
        _ => Err(Box::new(not_found(lane))),
    }
}

fn writable_lane(app_state: &Arc<AppState>, claims: &Claims, lane: &str) -> Result<Arc<dyn LaneHandle>, Box<Response>> {
    let handle = readable_lane(app_state, claims, lane)?;
    if allowed(app_state, claims, job_lane_write_permission(lane)) {
        Ok(handle)
    } else {
        Err(Box::new(StatusCode::FORBIDDEN.into_response()))
    }
}

fn action_error(error: JobActionError, what: &str) -> Response {
    match error {
        JobActionError::NotFound => (StatusCode::NOT_FOUND, Json(json!({"error": "No such job"}))).into_response(),
        JobActionError::AlreadyFinished(job) => (
            StatusCode::CONFLICT,
            Json(json!({"error": format!("The job already finished; it cannot be {what}"), "job": job})),
        )
            .into_response(),
        JobActionError::NotQueued(job) => {
            (StatusCode::CONFLICT, Json(json!({"error": format!("Only a waiting job can be {what}"), "job": job})))
                .into_response()
        }
    }
}

async fn list_jobs(State(app_state): State<Arc<AppState>>, claims: Claims) -> Response {
    let snapshot = app_state.jobs.snapshot(|lane| allowed(&app_state, &claims, job_lane_read_permission(lane)));
    Json(snapshot).into_response()
}

async fn jobs_metrics(State(app_state): State<Arc<AppState>>, claims: Claims) -> Response {
    let metrics = app_state.jobs.metrics(|lane| allowed(&app_state, &claims, job_lane_read_permission(lane)));
    Json(metrics).into_response()
}

async fn get_lane(State(app_state): State<Arc<AppState>>, claims: Claims, Path(lane): Path<String>) -> Response {
    match readable_lane(&app_state, &claims, &lane) {
        Ok(handle) => Json(handle.snapshot()).into_response(),
        Err(response) => *response,
    }
}

async fn get_job(
    State(app_state): State<Arc<AppState>>,
    claims: Claims,
    Path((lane, id)): Path<(String, String)>,
) -> Response {
    match readable_lane(&app_state, &claims, &lane) {
        Ok(handle) => handle
            .job(&id)
            .map_or_else(|| action_error(JobActionError::NotFound, "read"), |job| Json(job).into_response()),
        Err(response) => *response,
    }
}

async fn cancel_job(
    State(app_state): State<Arc<AppState>>,
    claims: Claims,
    Path((lane, id)): Path<(String, String)>,
) -> Response {
    match writable_lane(&app_state, &claims, &lane) {
        Ok(handle) => match handle.cancel(&id) {
            Ok(job) => Json(job).into_response(),
            Err(error) => action_error(error, "cancelled"),
        },
        Err(response) => *response,
    }
}

async fn promote_job(
    State(app_state): State<Arc<AppState>>,
    claims: Claims,
    Path((lane, id)): Path<(String, String)>,
) -> Response {
    match writable_lane(&app_state, &claims, &lane) {
        Ok(handle) => match handle.promote(&id) {
            Ok(job) => Json(job).into_response(),
            Err(error) => action_error(error, "moved to the front"),
        },
        Err(response) => *response,
    }
}

fn read_routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/jobs", axum::routing::get(list_jobs))
        .route("/jobs/metrics", axum::routing::get(jobs_metrics))
        .route("/jobs/{lane}", axum::routing::get(get_lane))
        .route("/jobs/{lane}/{id}", axum::routing::get(get_job))
}

fn write_routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/jobs/{lane}/{id}", axum::routing::delete(cancel_job))
        .route("/jobs/{lane}/{id}/promote", axum::routing::post(promote_job))
}

pub(in crate::api::endpoints) fn jobs_api_register_with_permissions(
    app_state: &Arc<AppState>,
) -> axum::Router<Arc<AppState>> {
    read_routes()
        .layer(permission_layer!(app_state, Permission::PlaylistRead))
        .merge(write_routes().layer(permission_layer!(app_state, Permission::PlaylistWrite)))
}

pub(in crate::api::endpoints) fn jobs_api_register_unprotected() -> axum::Router<Arc<AppState>> {
    read_routes().merge(write_routes())
}
