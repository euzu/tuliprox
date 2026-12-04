//! The playlist update lane: what one update job carries, how it runs, and the
//! port every caller submits through.
//!
//! Manual updates, schedules, the boot update, metadata-triggered updates,
//! failover, media-server refreshes, MCP and plugins all go through one
//! [`PlaylistUpdateSubmit`]. In the server that is a [`PlaylistUpdateQueue`] -
//! a `tuliprox-jobs` lane - so every update shares one queue size, one
//! parallel limit, one history and one set of metrics.

use crate::{
    api::model::{AppState, UpdateGuard},
    model::{ProcessTargets, SourcesConfig},
};
use arc_swap::ArcSwap;
use shared::model::{
    InputUpdateRequest, JobDto, JobSourceDto, PlaylistUpdateRunId, PlaylistUpdateScopeDto, PlaylistUpdateState,
    JOB_LANE_PLAYLIST_UPDATE,
};
use std::{collections::HashSet, fmt::Write as _, future::Future, pin::Pin, sync::Arc};
use tuliprox_jobs::{
    JobAccepted, JobContext, JobExecutor, JobLane, JobOutcome, JobRejection, JobRequest, JobResources,
};

/// One playlist update, as queued.
#[derive(Clone, Debug)]
pub struct PlaylistUpdateJob {
    pub run_id: PlaylistUpdateRunId,
    pub targets: Arc<ProcessTargets>,
    pub input_action: Option<InputUpdateRequest>,
    pub expected_scope: Option<PlaylistUpdateScopeDto>,
    pub replace_target_contents: bool,
    /// Inputs this run treats as already fetched (metadata-triggered updates).
    pub pre_processed_inputs: Option<HashSet<Arc<str>>>,
    /// Re-resolve `targets` when the job starts, from the then-current sources:
    /// a schedule names targets, and their ids may change while the job waits.
    pub resolve_on_start: Option<ScheduleTargets>,
}

/// The targets a scheduled update names; `None` is every target.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduleTargets(pub Option<Vec<String>>);

impl PlaylistUpdateJob {
    /// An update of `targets` with nothing else set.
    pub fn new(targets: Arc<ProcessTargets>) -> Self {
        Self {
            run_id: PlaylistUpdateRunId::generate(),
            targets,
            input_action: None,
            expected_scope: None,
            replace_target_contents: false,
            pre_processed_inputs: None,
            resolve_on_start: None,
        }
    }
}

/// Waits for a job to finish; `None` when the queue does not know it.
pub type JobCompletion = Pin<Box<dyn Future<Output = Option<JobDto>> + Send>>;

/// Where playlist updates are submitted.
pub trait PlaylistUpdateSubmit: Send + Sync {
    /// Queues the job, folds it into an identical waiting one, or refuses it.
    fn submit(&self, source: JobSourceDto, job: PlaylistUpdateJob) -> Result<JobAccepted, JobRejection>;

    /// Resolves once the job with this id finished.
    fn completion(&self, id: &str) -> JobCompletion;

    /// The sources were reloaded: waiting jobs recompute which targets and inputs they touch.
    fn sources_changed(&self) {}
}

/// What starts, serializes and narrows playlist updates.
pub struct PlaylistUpdateControl {
    /// Targets forced by program arguments.
    pub forced_targets: ArcSwap<ProcessTargets>,
    pub update_guard: UpdateGuard,
    /// Every playlist update is submitted here.
    pub queue: Arc<dyn PlaylistUpdateSubmit>,
}

impl PlaylistUpdateControl {
    pub fn new(forced_targets: Arc<ProcessTargets>, queue: Arc<dyn PlaylistUpdateSubmit>) -> Self {
        Self { forced_targets: ArcSwap::new(forced_targets), update_guard: UpdateGuard::new(), queue }
    }

    /// No forced targets and a queue whose receiver is already dropped.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        let (sender, _) = tokio::sync::mpsc::channel::<PlaylistUpdateJob>(1);
        Self::for_tests_with_sender(sender)
    }

    /// No forced targets; accepted jobs land in `sender`, and a full channel is a full queue.
    #[cfg(test)]
    pub(crate) fn for_tests_with_sender(sender: tokio::sync::mpsc::Sender<PlaylistUpdateJob>) -> Self {
        Self::new(
            Arc::new(ProcessTargets {
                enabled: false,
                inputs: Vec::new(),
                targets: Vec::new(),
                target_names: Vec::new(),
            }),
            Arc::new(ChannelSubmit(sender)),
        )
    }
}

/// A one-slot queue over a channel, for tests that inspect what was submitted.
#[cfg(test)]
pub(crate) struct ChannelSubmit(pub(crate) tokio::sync::mpsc::Sender<PlaylistUpdateJob>);

#[cfg(test)]
impl PlaylistUpdateSubmit for ChannelSubmit {
    fn submit(&self, _source: JobSourceDto, job: PlaylistUpdateJob) -> Result<JobAccepted, JobRejection> {
        use shared::model::JobRejectReason;
        let id = job.run_id.to_string();
        let rejection = |reason| JobRejection { reason, queued: 1, queue_size: 1, retry_after: None };
        match self.0.try_send(job) {
            Ok(()) => Ok(JobAccepted { id, position: 1, merged: false }),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(rejection(JobRejectReason::QueueFull)),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Err(rejection(JobRejectReason::Closed)),
        }
    }

    fn completion(&self, _id: &str) -> JobCompletion { Box::pin(std::future::ready(None)) }
}

// ---------------------------------------------------------------------------
// The lane
// ---------------------------------------------------------------------------

/// The playlist update lane of the server.
pub struct PlaylistUpdateQueue {
    lane: JobLane<PlaylistUpdateExecutor>,
    app_config: Arc<crate::model::AppConfig>,
}

impl PlaylistUpdateQueue {
    pub fn new(lane: JobLane<PlaylistUpdateExecutor>, app_config: Arc<crate::model::AppConfig>) -> Self {
        Self { lane, app_config }
    }

    pub fn lane(&self) -> &JobLane<PlaylistUpdateExecutor> { &self.lane }
}

impl PlaylistUpdateSubmit for PlaylistUpdateQueue {
    fn submit(&self, source: JobSourceDto, job: PlaylistUpdateJob) -> Result<JobAccepted, JobRejection> {
        let sources = self.app_config.sources.load();
        let resources = job_resources(&sources, &job);
        let summary = job_summary(&job);
        let dedupe_key = job_dedupe_key(&job);
        let id = job.run_id.to_string();
        let request =
            JobRequest::new(job, source, summary).with_id(id).with_resources(resources).with_dedupe_key(dedupe_key);
        self.lane.submit(request)
    }

    fn completion(&self, id: &str) -> JobCompletion { Box::pin(self.lane.wait_for(id)) }

    fn sources_changed(&self) {
        let sources = self.app_config.sources.load();
        self.lane.refresh_resources(|job| job_resources(&sources, job));
    }
}

/// What a job touches: its targets, the inputs they read and those inputs'
/// sequential groups, as defined once by the processing crate
/// ([`crate::processing::processor::playlist_update_resources`]).
///
/// Processing's own locks keep concurrent runs safe; these keys only keep the
/// queue from starting a run that would just wait on one of them. A job for
/// every target holds everything, so it runs alone. Computed when the job
/// is queued and again for every waiting job when the sources reload
/// ([`PlaylistUpdateSubmit::sources_changed`]), so a reload while a job waits
/// cannot leave it guarding the wrong targets.
fn job_resources(sources: &SourcesConfig, job: &PlaylistUpdateJob) -> JobResources {
    use crate::processing::processor::{playlist_update_resources, UpdateSelection};
    let selection = match &job.resolve_on_start {
        Some(ScheduleTargets(names)) => UpdateSelection::Named(names.as_deref()),
        None => UpdateSelection::Targets(&job.targets),
    };
    JobResources::Shared(playlist_update_resources(sources, selection))
}

fn job_summary(job: &PlaylistUpdateJob) -> String {
    let names: Vec<&str> = match &job.resolve_on_start {
        Some(ScheduleTargets(Some(names))) => names.iter().map(String::as_str).collect(),
        None if job.targets.enabled => job.targets.target_names.iter().map(String::as_str).collect(),
        Some(ScheduleTargets(None)) | None => Vec::new(),
    };
    let mut summary = if names.is_empty() { "All targets".to_string() } else { names.join(", ") };
    if let Some(action) = job.input_action {
        let _ = write!(summary, " (input {}: {})", action.input_id, input_action_label(action.action));
    }
    if job.replace_target_contents {
        summary.push_str(" (replace contents)");
    }
    summary
}

fn input_action_label(action: shared::model::InputUpdateAction) -> &'static str {
    match action {
        shared::model::InputUpdateAction::Provider(_) => "provider refresh",
        shared::model::InputUpdateAction::Rescan => "library rescan",
    }
}

/// Two jobs with the same key do the same work, so a second one waiting is folded into the first.
fn job_dedupe_key(job: &PlaylistUpdateJob) -> String {
    let mut targets = job.targets.targets.clone();
    targets.sort_unstable();
    let mut inputs = job.targets.inputs.clone();
    inputs.sort_unstable();
    let mut pre_processed: Vec<&str> =
        job.pre_processed_inputs.iter().flatten().map(std::convert::AsRef::as_ref).collect();
    pre_processed.sort_unstable();
    serde_json::json!({
        "enabled": job.targets.enabled,
        "targets": targets,
        "inputs": inputs,
        "input_action": job.input_action,
        "scope": job.expected_scope.as_ref().map(PlaylistUpdateScopeDto::revision),
        "replace": job.replace_target_contents,
        "pre_processed": pre_processed,
        "schedule": job.resolve_on_start,
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Running a job
// ---------------------------------------------------------------------------

/// Runs one playlist update job with the server's state.
pub struct PlaylistUpdateExecutor {
    app: super::AppStateBinding,
    /// The sources revision at startup, which persisted jobs are checked
    /// against before the state is bound.
    startup_revision: String,
}

impl PlaylistUpdateExecutor {
    pub fn new(app: super::AppStateBinding, startup_revision: String) -> Self { Self { app, startup_revision } }

    fn sources_revision(&self) -> String {
        self.app.current().map_or_else(
            || self.startup_revision.clone(),
            |app_state| app_state.app_config.sources.load().playlist_update_scope().revision(),
        )
    }
}

/// What persists of a waiting job. The resolved ids are pinned to the sources
/// revision they were resolved against.
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedPlaylistUpdateJob {
    run_id: String,
    enabled: bool,
    inputs: Vec<u16>,
    targets: Vec<u16>,
    target_names: Vec<String>,
    input_action: Option<InputUpdateRequest>,
    expected_scope: Option<PlaylistUpdateScopeDto>,
    replace_target_contents: bool,
    pre_processed_inputs: Option<Vec<String>>,
    resolve_on_start: Option<ScheduleTargets>,
    revision: String,
}

impl JobExecutor for PlaylistUpdateExecutor {
    type Payload = PlaylistUpdateJob;

    async fn run(&self, job: PlaylistUpdateJob, ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.app.app_state().await else {
            return JobOutcome::failed("The server is shutting down");
        };
        run_playlist_update_job(&app_state, job, ctx).await
    }

    fn encode(&self, job: &PlaylistUpdateJob) -> Option<serde_json::Value> {
        serde_json::to_value(PersistedPlaylistUpdateJob {
            run_id: job.run_id.to_string(),
            enabled: job.targets.enabled,
            inputs: job.targets.inputs.clone(),
            targets: job.targets.targets.clone(),
            target_names: job.targets.target_names.clone(),
            input_action: job.input_action,
            expected_scope: job.expected_scope.clone(),
            replace_target_contents: job.replace_target_contents,
            pre_processed_inputs: job
                .pre_processed_inputs
                .as_ref()
                .map(|inputs| inputs.iter().map(ToString::to_string).collect()),
            resolve_on_start: job.resolve_on_start.clone(),
            revision: self.sources_revision(),
        })
        .ok()
    }

    fn decode(&self, value: serde_json::Value) -> Option<PlaylistUpdateJob> {
        let persisted: PersistedPlaylistUpdateJob = serde_json::from_value(value).ok()?;
        // Ids resolved against other sources would update whatever owns them now.
        // A scheduled job re-resolves by name when it starts, so it survives a change.
        if persisted.resolve_on_start.is_none() && persisted.revision != self.sources_revision() {
            log::warn!(
                "Dropping persisted playlist update {}: the sources changed since it was queued",
                persisted.run_id
            );
            return None;
        }
        Some(PlaylistUpdateJob {
            run_id: PlaylistUpdateRunId::from(persisted.run_id),
            targets: Arc::new(ProcessTargets {
                enabled: persisted.enabled,
                inputs: persisted.inputs,
                targets: persisted.targets,
                target_names: persisted.target_names,
            }),
            input_action: persisted.input_action,
            expected_scope: persisted.expected_scope,
            replace_target_contents: persisted.replace_target_contents,
            pre_processed_inputs: persisted
                .pre_processed_inputs
                .map(|inputs| inputs.into_iter().map(|input| Arc::from(input.as_str())).collect()),
            resolve_on_start: persisted.resolve_on_start,
        })
    }
}

async fn run_playlist_update_job(app_state: &Arc<AppState>, job: PlaylistUpdateJob, ctx: JobContext) -> JobOutcome {
    use crate::processing::processor::{exec_processing, ProcessingRun};

    let targets = match &job.resolve_on_start {
        Some(ScheduleTargets(names)) => crate::api::tasks::get_process_targets(
            &app_state.app_config,
            &app_state.playlist_updates.forced_targets.load(),
            names.as_ref(),
        ),
        None => job.targets,
    };
    let update_guard = app_state.playlist_updates.update_guard.clone();
    let permit = update_guard.acquire_playlist_lock().await;
    let client = app_state.http_clients.default.load().as_ref().clone();
    let outcome = exec_processing(
        ProcessingRun::for_run(
            job.run_id,
            client,
            Arc::clone(&app_state.app_config),
            targets,
            Arc::clone(&app_state.event_manager),
        )
        .with_expected_scope(job.expected_scope)
        .with_replace_target_contents(job.replace_target_contents)
        .with_manual_input_update(job.input_action)
        .with_pre_processed_inputs(job.pre_processed_inputs)
        .with_bootstrap({
            let state = Arc::clone(app_state);
            move || {
                let state = Arc::clone(&state);
                async move { crate::api::sync_panel_api_exp_dates(&state).await }
            }
        })
        .with_playlist_state(Arc::clone(&app_state.playlists))
        .with_update_guard(update_guard)
        .with_disabled_headers(app_state.get_disabled_headers())
        .with_provider_manager(Arc::clone(&app_state.active_provider))
        .with_maintenance(Arc::clone(&app_state.maintenance))
        .with_metadata_manager(Arc::clone(&app_state.metadata_manager))
        .with_plugins(crate::api::model::share_plugins(&app_state.plugins))
        .with_override_status(app_state.override_status_store())
        .with_cancellation(ctx.cancellation().clone())
        .with_acquired_permit(permit),
    )
    .await;
    if outcome.cancelled {
        return JobOutcome { state: tuliprox_jobs::JobOutcomeState::Cancelled, error: outcome.error, result: None };
    }
    match outcome.state {
        PlaylistUpdateState::Success => JobOutcome::succeeded(),
        PlaylistUpdateState::Partial => JobOutcome::partial(outcome.error),
        PlaylistUpdateState::Failure => {
            JobOutcome::failed(outcome.error.unwrap_or_else(|| "The playlist update failed".to_string()))
        }
    }
}

/// Forwards lane changes to the event bus as `job.changed`.
pub struct EventBusJobSink(pub Arc<crate::api::model::EventManager>);

impl tuliprox_jobs::JobEventSink for EventBusJobSink {
    fn job_changed(&self, event: shared::model::JobEventDto) {
        self.0.send_event(shared::model::EventMessage::JobChanged(Arc::new(event)));
    }
}

/// The settings a lane runs with: its `jobs:` block, with one rule on top.
///
/// `process_parallel` is the one switch for update concurrency. While it is off
/// updates are fully sequential, within a run and across runs, so the playlist
/// update lane runs one job at a time whatever its `max_parallel` says.
pub fn effective_lane_settings(
    config: &crate::model::Config,
    lane: &str,
    lane_config: &shared::model::JobLaneConfigDto,
) -> tuliprox_jobs::LaneSettings {
    let mut settings = tuliprox_jobs::LaneSettings::from(lane_config);
    if lane == JOB_LANE_PLAYLIST_UPDATE && !config.process_parallel && settings.max_parallel > 1 {
        log::warn!(
            "jobs.playlist_update.max_parallel is {} but process_parallel is off: playlist updates run one at a time; \
             set process_parallel: true to run them in parallel",
            settings.max_parallel
        );
        settings.max_parallel = 1;
    }
    settings
}

/// Starts the playlist update lane with the configured settings.
///
/// Waiting jobs are kept under `<storage_dir>/jobs` when the lane persists them.
pub async fn start_playlist_update_lane(
    app_config: &Arc<crate::model::AppConfig>,
    event_manager: &Arc<crate::api::model::EventManager>,
    binding: &super::AppStateBinding,
) -> PlaylistUpdateQueue {
    let (settings, store) = {
        let config = app_config.config.load();
        (
            effective_lane_settings(&config, JOB_LANE_PLAYLIST_UPDATE, &config.jobs.playlist_update),
            Arc::new(tuliprox_jobs::FileJobStore::new(std::path::Path::new(&config.storage_dir).join("jobs"))),
        )
    };
    let startup_revision = app_config.sources.load().playlist_update_scope().revision();
    let lane = JobLane::start(
        JOB_LANE_PLAYLIST_UPDATE,
        PlaylistUpdateExecutor::new(binding.clone(), startup_revision),
        settings,
        Arc::new(EventBusJobSink(Arc::clone(event_manager))),
        store,
    )
    .await;
    PlaylistUpdateQueue::new(lane, Arc::clone(app_config))
}

#[cfg(test)]
mod lane_settings_tests {
    use super::effective_lane_settings;
    use shared::model::{JobLaneConfigDto, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK};

    #[test]
    fn process_parallel_is_the_switch_for_parallel_playlist_updates() {
        let lane = JobLaneConfigDto { max_parallel: 3, ..JobLaneConfigDto::default() };
        let sequential = crate::model::Config { process_parallel: false, ..crate::model::Config::default() };
        let parallel = crate::model::Config { process_parallel: true, ..crate::model::Config::default() };
        assert_eq!(effective_lane_settings(&sequential, JOB_LANE_PLAYLIST_UPDATE, &lane).max_parallel, 1);
        assert_eq!(effective_lane_settings(&parallel, JOB_LANE_PLAYLIST_UPDATE, &lane).max_parallel, 3);
        // Other lanes are not playlist updates and keep their own limit.
        assert_eq!(effective_lane_settings(&sequential, JOB_LANE_PLUGIN_TASK, &lane).max_parallel, 3);
    }
}
