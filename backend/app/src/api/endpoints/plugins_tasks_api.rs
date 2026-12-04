//! `POST /api/v1/plugins/{id}/tasks/{task}/run`, under `SystemWrite`: run a task now and answer its
//! `PluginTaskRunDto`. Never exposed through MCP.
//!
//! The run is a `plugin_task` job: it waits for a run of the same task that is
//! already going, then runs ahead of any waiting scheduled fire.
//!
//! `200` carries the run, including a run that failed (`error` set). `404` is
//! an unknown plugin or task, and plugins off. `409` is a run that did not
//! start (the plugin is not runnable, or the job was cancelled) or a full
//! queue; the body says why.

use crate::api::{
    auth_middleware::VerifiedClaims,
    endpoints::jobs_api::{api_job_source, job_rejection_response},
    model::{job_error_kind, AppState, PluginTaskJob, PluginTaskTrigger},
    tasks::plugin_task_exists,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use shared::model::{JobState, PluginTaskRunDto, JOB_LANE_PLUGIN_TASK};
use std::sync::Arc;

/// Queues the run as a `plugin_task` job, ahead of scheduled fires, and answers
/// once it ended. A run of the same task already going finishes first.
pub(super) async fn post_plugin_task_run(
    State(app_state): State<Arc<AppState>>,
    claims: Option<Extension<VerifiedClaims>>,
    Path((id, task)): Path<(String, String)>,
) -> Response {
    if !plugin_task_exists(&app_state, &id, &task) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let job = PluginTaskJob { plugin: id, task, trigger: PluginTaskTrigger::Manual };
    let accepted = match app_state.system_jobs.submit_plugin_task(api_job_source(claims.as_ref()), job, true) {
        Ok(Some(accepted)) => accepted,
        Ok(None) => return StatusCode::CONFLICT.into_response(),
        Err(rejection) => return job_rejection_response(JOB_LANE_PLUGIN_TASK, &rejection),
    };
    let Some(job) = app_state.system_jobs.completion(JOB_LANE_PLUGIN_TASK, &accepted.id).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let run: Option<PluginTaskRunDto> = job.result.clone().and_then(|result| serde_json::from_value(result).ok());
    match (run, job_error_kind(&job)) {
        (Some(run), _) => Json(run).into_response(),
        (None, Some("unknown")) => StatusCode::NOT_FOUND.into_response(),
        (None, _) if job.state == JobState::Cancelled => {
            (StatusCode::CONFLICT, job.error.unwrap_or_else(|| "The run was cancelled".to_string())).into_response()
        }
        (None, _) => (StatusCode::INTERNAL_SERVER_ERROR, job.error.unwrap_or_else(|| "The run failed".to_string()))
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::{super::plugins_api::plugins_api_register_unprotected, *};
    use crate::{api::model::create_test_app_state, model::Config};
    use axum::{body::Body, http::Request};
    use tempfile::TempDir;
    use tower::ServiceExt;

    #[tokio::test]
    async fn plugins_off_answers_a_manual_run_with_404() {
        let dir = TempDir::new().unwrap();
        let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        let router = plugins_api_register_unprotected().with_state(create_test_app_state(config));
        let request = Request::builder().method("POST").uri("/plugins/demo/tasks/nightly/run").body(Body::empty());
        let response = router.oneshot(request.unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
