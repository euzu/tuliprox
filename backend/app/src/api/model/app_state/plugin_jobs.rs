//! The app side of `host-v1-3`: what plugins may queue on the job lanes.
//!
//! The plugin host already checked the plugin's capabilities and hooks
//! (`tuliprox_plugins::jobs::admit`). This resolves the work against the
//! current sources and config, keeps each plugin to its own jobs, and caps how
//! many jobs one plugin may have waiting in a lane.

use super::{AppState, AppStateBinding, LibraryScanJob, PluginTaskJob, PluginTaskTrigger};
use shared::model::{
    JobDto, JobRejectReason, JobSourceDto, JobSourceKind, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
};
use std::sync::Arc;
use tuliprox_jobs::{JobActionError, JobRejection};
use tuliprox_plugins::{
    jobs::{playlist_targets, MAX_WAITING_JOBS_PER_PLUGIN},
    PluginJobError, PluginJobRequest, PluginJobs,
};

/// The job queue as `host-v1-3` sees it; answers `unavailable` until the server state is bound.
pub struct AppPluginJobs {
    app: AppStateBinding,
}

impl AppPluginJobs {
    pub fn new(app: AppStateBinding) -> Self { Self { app } }

    fn app_state(&self) -> Result<Arc<AppState>, PluginJobError> {
        self.app.current().ok_or(PluginJobError::Unavailable)
    }
}

fn plugin_source(plugin_id: &str) -> JobSourceDto { JobSourceDto::with_id(JobSourceKind::Plugin, plugin_id) }

fn rejection(rejection: &JobRejection) -> PluginJobError {
    match rejection.reason {
        JobRejectReason::QueueFull => PluginJobError::QueueFull,
        JobRejectReason::SourceLimit => PluginJobError::SourceLimit,
        JobRejectReason::Closed => PluginJobError::Unavailable,
    }
}

/// The job, if this plugin queued it.
fn own_job(app_state: &AppState, plugin_id: &str, lane: &str, id: &str) -> Option<JobDto> {
    let job = app_state.jobs.lane(lane)?.job(id)?;
    (job.source == plugin_source(plugin_id)).then_some(job)
}

fn bool_arg(args: &serde_json::Map<String, serde_json::Value>, name: &str) -> Result<bool, PluginJobError> {
    match args.get(name) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(_) => Err(PluginJobError::InvalidArgs(format!("{name} must be true or false"))),
    }
}

/// Queues one admitted plugin request in its lane.
fn enqueue_in(app_state: &Arc<AppState>, request: &PluginJobRequest) -> Result<String, PluginJobError> {
    let source = plugin_source(&request.plugin_id);
    let submitted = match request.lane.as_str() {
        JOB_LANE_PLAYLIST_UPDATE => {
            let targets = playlist_targets(&request.args)?;
            let request =
                tuliprox_plugins::PlaylistUpdateRequest { plugin_id: Arc::clone(&request.plugin_id), targets };
            let sources = app_state.app_config.sources.load_full();
            return super::enqueue_plugin_playlist_update(
                &sources,
                app_state.playlist_updates.queue.as_ref(),
                &request,
            )
            .map_err(|error| match error {
                tuliprox_plugins::PlaylistUpdateRequestError::Busy => PluginJobError::QueueFull,
                tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget(name) => {
                    PluginJobError::UnknownTarget(name)
                }
                tuliprox_plugins::PlaylistUpdateRequestError::Unavailable => PluginJobError::Unavailable,
                tuliprox_plugins::PlaylistUpdateRequestError::Forbidden
                | tuliprox_plugins::PlaylistUpdateRequestError::RateLimited => PluginJobError::Forbidden,
            });
        }
        JOB_LANE_LIBRARY_SCAN => {
            if !app_state.app_config.config.load().library.as_ref().is_some_and(|library| library.enabled) {
                return Err(PluginJobError::InvalidArgs("the local library is not enabled".to_string()));
            }
            let job = LibraryScanJob {
                force_rescan: bool_arg(&request.args, "force_rescan")?,
                message_prefix: format!("[plugin:{}] ", request.plugin_id),
            };
            app_state.system_jobs.submit_library_scan(source, job)
        }
        JOB_LANE_GEOIP_UPDATE => {
            if !app_state.app_config.config.load().is_geoip_enabled() {
                return Err(PluginJobError::InvalidArgs("GeoIP is not enabled".to_string()));
            }
            app_state.system_jobs.submit_geoip_update(source)
        }
        JOB_LANE_IMDB_RATINGS_UPDATE => {
            if !app_state.app_config.config.load().is_imdb_enabled() {
                return Err(PluginJobError::InvalidArgs("IMDb ratings are not enabled".to_string()));
            }
            app_state.system_jobs.submit_imdb_update(source)
        }
        JOB_LANE_PLUGIN_TASK => {
            let task =
                request.args.get("task").and_then(serde_json::Value::as_str).ok_or_else(|| {
                    PluginJobError::InvalidArgs("task must name one of the plugin's tasks".to_string())
                })?;
            if !crate::api::tasks::plugin_task_exists(app_state, &request.plugin_id, task) {
                return Err(PluginJobError::UnknownTask(task.to_string()));
            }
            let queue_fires = crate::api::tasks::plugin_task_queues_fires(app_state, &request.plugin_id, task);
            let job = PluginTaskJob {
                plugin: request.plugin_id.to_string(),
                task: task.to_string(),
                trigger: PluginTaskTrigger::Requested,
            };
            // A `skip` task that already waits or runs: hand back the run that covers this request.
            return match app_state.system_jobs.submit_plugin_task(source, job, queue_fires) {
                Ok(Some(accepted)) => Ok(accepted.id),
                Ok(None) => active_task_job(app_state, &request.plugin_id, task).ok_or(PluginJobError::QueueFull),
                Err(error) => Err(rejection(&error)),
            };
        }
        other => return Err(PluginJobError::UnknownLane(other.to_string())),
    };
    submitted.map(|accepted| accepted.id).map_err(|error| rejection(&error))
}

/// The waiting or running job of this task, for a `skip` task whose fire was dropped.
fn active_task_job(app_state: &AppState, plugin: &str, task: &str) -> Option<String> {
    let resource = format!("plugin_task:{plugin}/{task}");
    let snapshot = app_state.jobs.lane(JOB_LANE_PLUGIN_TASK)?.snapshot();
    snapshot
        .running
        .iter()
        .chain(&snapshot.queued)
        .find(|job| job.resources.contains(&resource))
        .map(|job| job.id.clone())
}

impl PluginJobs for AppPluginJobs {
    fn enqueue(&self, request: PluginJobRequest) -> Result<String, PluginJobError> {
        let app_state = self.app_state()?;
        if let Some(lane) = app_state.jobs.lane(&request.lane) {
            let source = plugin_source(&request.plugin_id);
            let waiting = lane.snapshot().queued.iter().filter(|job| job.source == source).count();
            if waiting >= MAX_WAITING_JOBS_PER_PLUGIN {
                return Err(PluginJobError::SourceLimit);
            }
        }
        enqueue_in(&app_state, &request)
    }

    fn status(&self, plugin_id: &str, lane: &str, id: &str) -> Option<JobDto> {
        let app_state = self.app_state().ok()?;
        own_job(&app_state, plugin_id, lane, id)
    }

    fn cancel(&self, plugin_id: &str, lane: &str, id: &str) -> Result<(), PluginJobError> {
        let app_state = self.app_state()?;
        if own_job(&app_state, plugin_id, lane, id).is_none() {
            return Err(PluginJobError::NotFound);
        }
        let handle = app_state.jobs.lane(lane).ok_or(PluginJobError::NotFound)?;
        handle.cancel(id).map(|_| ()).map_err(|error| match error {
            JobActionError::NotFound => PluginJobError::NotFound,
            JobActionError::AlreadyFinished(_) => PluginJobError::Finished,
            JobActionError::NotQueued(_) | JobActionError::NotCancellable(_) => PluginJobError::NotCancellable,
        })
    }
}
