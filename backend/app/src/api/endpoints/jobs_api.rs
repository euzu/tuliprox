//! `/api/v1/jobs`: every background job lane, its queue, running jobs, history and metrics.
//!
//! * `GET    /jobs`                     every lane the caller may read
//! * `GET    /jobs/metrics`             just their metrics
//! * `GET    /jobs/{lane}`              one lane
//! * `GET    /jobs/{lane}/{id}`         one job
//! * `DELETE /jobs/{lane}/{id}`         cancel a waiting job, or ask a running one to stop
//! * `POST   /jobs/{lane}/{id}/promote` move a waiting job to the front
//! * `POST   /jobs/{lane}/{id}/retry`   queue a failed, partial, expired or cancelled job again
//! * `DELETE /jobs/{lane}/history`      forget the lane's finished jobs
//! * `POST   /jobs/{lane}/pause`        start no further job until resumed, also across a restart
//! * `POST   /jobs/{lane}/resume`       start the waiting jobs again
//!
//! Reading a lane takes [`job_lane_read_permission`], changing it
//! [`job_lane_write_permission`]. With web auth on, the routes require a login
//! and each handler checks the lane's permission; an unreadable lane answers 404.

use crate::api::{
    auth_middleware::{effective_permissions, VerifiedClaims},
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

/// The job source of a REST request: the API, by user name when web auth is on.
pub(in crate::api) fn api_job_source(claims: Option<&Extension<VerifiedClaims>>) -> shared::model::JobSourceDto {
    use shared::model::{JobSourceDto, JobSourceKind};
    claims.map_or_else(
        || JobSourceDto::new(JobSourceKind::Api),
        |Extension(VerifiedClaims(claims))| JobSourceDto::with_id(JobSourceKind::Api, claims.username.clone()),
    )
}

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

fn action_error(lane: &str, error: JobActionError, what: &str) -> Response {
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
        JobActionError::NotRetryable(job) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "Only a failed, partial, expired or cancelled job can be queued again, and not after a restart",
                "job": job,
            })),
        )
            .into_response(),
        JobActionError::Rejected(rejection) => job_rejection_response(lane, &rejection),
        JobActionError::NotCancellable(job) => (
            StatusCode::CONFLICT,
            Json(json!({"error": "This job cannot be stopped while it runs; wait for it to finish", "job": job})),
        )
            .into_response(),
    }
}

/// `409` for a full queue or a paused lane, `429` for a used-up source share, `503` while the lane shuts down.
///
/// The body is a `JobRejectedDto`, whose `error` field keeps clients that only
/// read that working; `Retry-After` carries the retry hint.
pub(in crate::api) fn job_rejection_response(lane: &str, rejection: &tuliprox_jobs::JobRejection) -> Response {
    use shared::model::JobRejectReason;
    let status = match rejection.reason {
        JobRejectReason::QueueFull | JobRejectReason::Paused => StatusCode::CONFLICT,
        JobRejectReason::SourceLimit => StatusCode::TOO_MANY_REQUESTS,
        JobRejectReason::Closed => StatusCode::SERVICE_UNAVAILABLE,
    };
    let dto = rejection.to_dto(lane);
    let mut response = (status, Json(&dto)).into_response();
    if let Some(value) = dto.retry_after_secs.and_then(|secs| axum::http::HeaderValue::from_str(&secs.to_string()).ok())
    {
        response.headers_mut().insert(axum::http::header::RETRY_AFTER, value);
    }
    response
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
            .map_or_else(|| action_error(&lane, JobActionError::NotFound, "read"), |job| Json(job).into_response()),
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
            Err(error) => action_error(&lane, error, "cancelled"),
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
            Err(error) => action_error(&lane, error, "moved to the front"),
        },
        Err(response) => *response,
    }
}

async fn retry_job(
    State(app_state): State<Arc<AppState>>,
    claims: Claims,
    Path((lane, id)): Path<(String, String)>,
) -> Response {
    match writable_lane(&app_state, &claims, &lane) {
        Ok(handle) => match handle.retry(&id, api_job_source(claims.as_ref())) {
            Ok(accepted) => (
                StatusCode::ACCEPTED,
                Json(json!({"id": accepted.id, "position": accepted.position, "merged": accepted.merged})),
            )
                .into_response(),
            Err(error) => action_error(&lane, error, "queued again"),
        },
        Err(response) => *response,
    }
}

async fn clear_history(State(app_state): State<Arc<AppState>>, claims: Claims, Path(lane): Path<String>) -> Response {
    match writable_lane(&app_state, &claims, &lane) {
        Ok(handle) => Json(json!({"cleared": handle.clear_history()})).into_response(),
        Err(response) => *response,
    }
}

/// Answers after the change was written, so a confirmed pause is still there after a restart. A
/// failed write answers 500; the write stays due and is retried in the background.
async fn set_lane_paused(app_state: &Arc<AppState>, claims: &Claims, lane: &str, paused: bool) -> Response {
    match writable_lane(app_state, claims, lane) {
        Ok(handle) => {
            handle.set_paused(paused);
            match handle.pending_written().await {
                Ok(()) => Json(json!({"lane": lane, "paused": handle.is_paused()})).into_response(),
                Err(error) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": error, "lane": lane, "paused": handle.is_paused()})),
                )
                    .into_response(),
            }
        }
        Err(response) => *response,
    }
}

async fn pause_lane(State(app_state): State<Arc<AppState>>, claims: Claims, Path(lane): Path<String>) -> Response {
    set_lane_paused(&app_state, &claims, &lane, true).await
}

async fn resume_lane(State(app_state): State<Arc<AppState>>, claims: Claims, Path(lane): Path<String>) -> Response {
    set_lane_paused(&app_state, &claims, &lane, false).await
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
        .route("/jobs/{lane}/{id}/retry", axum::routing::post(retry_job))
        .route("/jobs/{lane}/history", axum::routing::delete(clear_history))
        .route("/jobs/{lane}/pause", axum::routing::post(pause_lane))
        .route("/jobs/{lane}/resume", axum::routing::post(resume_lane))
}

pub(in crate::api::endpoints) fn jobs_api_register_with_permissions(
    app_state: &Arc<AppState>,
) -> axum::Router<Arc<AppState>> {
    // Only the login is checked here: which lanes a caller may read or change
    // depends on the lane, so each handler checks the lane's own permission.
    read_routes().merge(write_routes()).layer(axum::middleware::from_fn_with_state(
        Arc::clone(app_state),
        crate::api::auth_middleware::validator_authenticated,
    ))
}

pub(in crate::api::endpoints) fn jobs_api_register_unprotected() -> axum::Router<Arc<AppState>> {
    read_routes().merge(write_routes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::model::create_test_app_state_with_system_jobs, model::Config};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn post(app_state: &Arc<AppState>, path: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder().method("POST").uri(path).body(Body::empty()).expect("request");
        let response =
            jobs_api_register_unprotected().with_state(Arc::clone(app_state)).oneshot(request).await.expect("response");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    #[tokio::test]
    async fn pausing_a_lane_is_confirmed_on_disk_and_ends_with_resume() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config { storage_dir: dir.path().to_string_lossy().into_owned(), ..Config::default() };
        let app_state = create_test_app_state_with_system_jobs(config).await;
        let mark = dir.path().join("jobs/geoip_update.paused");

        let paused = post(&app_state, "/jobs/geoip_update/pause").await;
        assert_eq!(paused, (StatusCode::OK, json!({"lane": "geoip_update", "paused": true})));
        assert!(mark.exists());

        let source = shared::model::JobSourceDto::new(shared::model::JobSourceKind::Api);
        let rejection = app_state.system_jobs.submit_geoip_update_and_wait(source).err().expect("refused while paused");
        let response = job_rejection_response("geoip_update", &rejection);
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(!response.headers().contains_key(axum::http::header::RETRY_AFTER));

        let resumed = post(&app_state, "/jobs/geoip_update/resume").await;
        assert_eq!(resumed, (StatusCode::OK, json!({"lane": "geoip_update", "paused": false})));
        assert!(!mark.exists());
        assert_eq!(post(&app_state, "/jobs/unknown/pause").await.0, StatusCode::NOT_FOUND);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_pause_write_is_reported_to_the_caller() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let jobs_dir = dir.path().join("jobs");
        std::fs::create_dir_all(&jobs_dir).expect("jobs dir");
        std::fs::set_permissions(&jobs_dir, std::fs::Permissions::from_mode(0o555)).expect("read-only jobs dir");
        if std::fs::write(jobs_dir.join("probe"), b"x").is_ok() {
            // Root writes anywhere, so nothing can fail here.
            return;
        }
        let config = Config { storage_dir: dir.path().to_string_lossy().into_owned(), ..Config::default() };
        let app_state = create_test_app_state_with_system_jobs(config).await;

        let (status, body) = post(&app_state, "/jobs/geoip_update/pause").await;
        std::fs::set_permissions(&jobs_dir, std::fs::Permissions::from_mode(0o755)).expect("writable jobs dir");
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body["error"].as_str().is_some_and(|error| !error.is_empty()));
    }
}
