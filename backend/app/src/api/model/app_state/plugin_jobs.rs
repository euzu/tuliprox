//! The app side of `host-v1-3`: what plugins may queue on the job lanes.
//!
//! The plugin host already checked the plugin's capabilities and hooks
//! (`tuliprox_plugins::jobs::admit`). This resolves the work against the
//! current sources and config and keeps each plugin to its own jobs. How many
//! jobs one plugin may have waiting is each lane's `per_plugin_limit`.

use super::{AppState, AppStateBinding, LibraryScanJob, PluginTaskJob, PluginTaskTrigger};
use shared::model::{
    JobDto, JobRejectReason, JobSourceDto, JobSourceKind, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
};
use std::sync::Arc;
use tuliprox_jobs::{JobActionError, JobRejection, JobSubmitOutcome};
use tuliprox_plugins::{jobs::playlist_targets, PluginJobError, PluginJobRequest, PluginJobs};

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
        JobRejectReason::Closed | JobRejectReason::Paused => PluginJobError::Unavailable,
    }
}

/// The job, if this plugin asked for it: queued it, or had its request folded into it.
fn own_job(app_state: &AppState, plugin_id: &str, lane: &str, id: &str) -> Option<JobDto> {
    let job = app_state.jobs.lane(lane)?.job(id)?;
    let source = plugin_source(plugin_id);
    (job.source == source || job.requested_by.contains(&source)).then_some(job)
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
            let stored_inputs = bool_arg(&request.args, "stored_inputs")?;
            let request = tuliprox_plugins::PlaylistUpdateRequest {
                plugin_id: Arc::clone(&request.plugin_id),
                targets,
                stored_inputs,
            };
            let sources = app_state.app_config.sources.load_full();
            return super::submit_plugin_playlist_update(&sources, app_state.playlist_updates.queue.as_ref(), &request)
                .map_err(|error| match error {
                    super::PluginPlaylistUpdateError::Queue(refused) => rejection(&refused),
                    super::PluginPlaylistUpdateError::Resolve(error) => match error {
                        tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget(name) => {
                            PluginJobError::UnknownTarget(name)
                        }
                        tuliprox_plugins::PlaylistUpdateRequestError::Unavailable => PluginJobError::Unavailable,
                        tuliprox_plugins::PlaylistUpdateRequestError::Busy => PluginJobError::QueueFull,
                        tuliprox_plugins::PlaylistUpdateRequestError::Forbidden
                        | tuliprox_plugins::PlaylistUpdateRequestError::RateLimited => PluginJobError::Forbidden,
                    },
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
            // A `skip` task that already waits or runs returns the covering run's id and attaches
            // this plugin as a requester under the same lane lock.
            return match app_state.system_jobs.submit_plugin_task(source, job, queue_fires, true) {
                Ok(JobSubmitOutcome::Accepted(accepted)) => Ok(accepted.id),
                Ok(JobSubmitOutcome::CoveredBy { id }) => Ok(id),
                Err(error) => Err(rejection(&error)),
            };
        }
        other => return Err(PluginJobError::UnknownLane(other.to_string())),
    };
    submitted.map(|accepted| accepted.id).map_err(|error| rejection(&error))
}

impl PluginJobs for AppPluginJobs {
    fn enqueue(&self, request: PluginJobRequest) -> Result<String, PluginJobError> {
        // Each lane's `per_plugin_limit` caps how many jobs this plugin may have waiting.
        let app_state = self.app_state()?;
        enqueue_in(&app_state, &request)
    }

    fn status(&self, plugin_id: &str, lane: &str, id: &str) -> Option<JobDto> {
        let app_state = self.app_state().ok()?;
        own_job(&app_state, plugin_id, lane, id)
    }

    fn cancel(&self, plugin_id: &str, lane: &str, id: &str) -> Result<(), PluginJobError> {
        let app_state = self.app_state()?;
        let handle = app_state.jobs.lane(lane).ok_or(PluginJobError::NotFound)?;
        let source = plugin_source(plugin_id);
        handle.cancel_for_source(id, &source).map(|_| ()).map_err(|error| match error {
            JobActionError::NotFound => PluginJobError::NotFound,
            JobActionError::AlreadyFinished(_) => PluginJobError::Finished,
            JobActionError::NotQueued(_)
            | JobActionError::NotCancellable(_)
            | JobActionError::NotRetryable(_)
            | JobActionError::Rejected(_) => PluginJobError::NotCancellable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::model::create_test_app_state_with_unbound_system_jobs, model::Config};
    use tempfile::TempDir;

    #[tokio::test]
    async fn skip_plugin_task_admission_returns_covering_run_id_and_records_requester() {
        let dir = TempDir::new().unwrap();
        let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        let (app_state, binding) = create_test_app_state_with_unbound_system_jobs(config).await;

        let schedule = JobSourceDto::with_id(JobSourceKind::Schedule, "nightly");
        let plugin = plugin_source("demo");
        let first_job = PluginTaskJob {
            plugin: "demo".to_string(),
            task: "sync".to_string(),
            trigger: PluginTaskTrigger::Scheduled { at: 1, schedule: "0 * * * *".to_string() },
        };
        let second_job = PluginTaskJob {
            plugin: "demo".to_string(),
            task: "sync".to_string(),
            trigger: PluginTaskTrigger::Requested,
        };

        // Hold `first_job` on the unbound `AppStateBinding` so it stays active in the lane
        // while the `skip` request is admitted, then bind so the active run finishes right away.
        let first = match app_state.system_jobs.submit_plugin_task(schedule, first_job, false, false).unwrap() {
            JobSubmitOutcome::Accepted(accepted) => accepted,
            other @ JobSubmitOutcome::CoveredBy { .. } => panic!("expected accepted, got {other:?}"),
        };
        let covered = match app_state.system_jobs.submit_plugin_task(plugin.clone(), second_job, false, true).unwrap() {
            JobSubmitOutcome::CoveredBy { id } => id,
            other @ JobSubmitOutcome::Accepted(_) => panic!("expected covered outcome, got {other:?}"),
        };
        assert_eq!(covered, first.id);

        let dto = own_job(&app_state, "demo", JOB_LANE_PLUGIN_TASK, &covered).expect("plugin recorded as requester");
        assert!(dto.requested_by.contains(&plugin));

        binding.bind(&app_state);
        let finished = app_state.system_jobs.completion(JOB_LANE_PLUGIN_TASK, &covered).await.expect("finishes");
        assert!(finished.requested_by.contains(&plugin));
    }

    #[tokio::test]
    async fn cancel_refuses_job_after_another_plugin_merges_into_it() {
        let dir = TempDir::new().unwrap();
        let mut config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        config.metadata_update = Some(crate::model::MetadataUpdateConfig {
            imdb: crate::model::ImdbConfig { enabled: true, ..Default::default() },
            ..Default::default()
        });
        let (app_state, binding) = create_test_app_state_with_unbound_system_jobs(config).await;
        let jobs = AppPluginJobs::new(binding.clone());
        binding.bind(&app_state);

        let first = app_state.system_jobs.submit_imdb_update(plugin_source("alpha")).unwrap();
        let merged = app_state.system_jobs.submit_imdb_update(plugin_source("beta")).unwrap();
        assert_eq!(merged.id, first.id);
        assert!(merged.merged);

        assert_eq!(jobs.cancel("alpha", JOB_LANE_IMDB_RATINGS_UPDATE, &first.id), Err(PluginJobError::NotCancellable));
        assert_eq!(jobs.cancel("beta", JOB_LANE_IMDB_RATINGS_UPDATE, &first.id), Err(PluginJobError::NotCancellable));
    }
}
