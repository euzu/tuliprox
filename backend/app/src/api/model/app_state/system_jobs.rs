//! The maintenance lanes - local library scans, `GeoIp` database updates and
//! `IMDb` ratings updates - and the plugin task lane.
//!
//! The plugin task lane is the exception to what follows: different tasks run
//! side by side, and a running task can be cancelled (its guest call is
//! dropped, as a registry reload does).
//!
//! Each lane's jobs all touch one database, so a lane runs one job at a time
//! whatever its `max_parallel`, and an identical waiting request is folded into
//! the waiting job. None of these jobs can be stopped once it runs: a scan or a
//! download stopped midway would leave its store half written. A waiting job
//! can still be cancelled.

use super::{EventBusJobSink, JobCompletion};
use crate::{
    api::model::{AppState, EventManager},
    model::AppConfig,
    processing::{geoip::GeoIpUpdateError, imdb::ImdbUpdateError},
};
use shared::model::{
    JobDto, JobSourceDto, JobState, JOB_LANE_ALIAS_ACCOUNT_CHECK, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLUGIN_TASK,
};
use std::sync::{Arc, Weak};
use tokio::sync::watch;
use tuliprox_jobs::{
    JobAccepted, JobContext, JobExecutor, JobLane, JobOutcome, JobRegistry, JobRejection, JobRequest, JobResources,
    JobSubmitOutcome,
};

/// The server state a job runs against, handed over once it exists.
///
/// Lanes start before the state that owns them, so their executors wait for
/// this to be bound; a job restored from disk that starts first waits too.
#[derive(Clone)]
pub struct AppStateBinding {
    sender: Arc<watch::Sender<Option<Weak<AppState>>>>,
    receiver: watch::Receiver<Option<Weak<AppState>>>,
}

impl Default for AppStateBinding {
    fn default() -> Self {
        let (sender, receiver) = watch::channel(None);
        Self { sender: Arc::new(sender), receiver }
    }
}

impl AppStateBinding {
    pub fn bind(&self, app_state: &Arc<AppState>) { self.sender.send_replace(Some(Arc::downgrade(app_state))); }

    /// The state if it is bound and still alive.
    pub fn current(&self) -> Option<Arc<AppState>> { self.receiver.borrow().as_ref().and_then(Weak::upgrade) }

    /// Waits until the state is bound; `None` once it is gone.
    pub async fn app_state(&self) -> Option<Arc<AppState>> {
        let mut receiver = self.receiver.clone();
        let bound = receiver.wait_for(Option::is_some).await.ok()?;
        bound.as_ref().and_then(Weak::upgrade)
    }
}

/// Why a maintenance job failed, recorded as `{"error_kind": ...}` in its result
/// so callers that answer synchronously can keep their status codes.
const ERROR_KIND: &str = "error_kind";

fn failed(message: &str, kind: &str) -> JobOutcome {
    JobOutcome::failed(message).with_result(serde_json::json!({ ERROR_KIND: kind }))
}

/// Maps a `GeoIp` failure to a safe job outcome without raw download URLs or credentials.
pub(crate) fn geoip_failure_outcome(error: &GeoIpUpdateError) -> JobOutcome {
    match error {
        GeoIpUpdateError::Disabled => failed("GeoIp update is disabled", "disabled"),
        // Detailed diagnostics are already logged in `update_geoip_db`.
        GeoIpUpdateError::DownloadFailed(_) => failed("Failed to download GeoIP database", "download_failed"),
        GeoIpUpdateError::ProcessFailed(_) => failed("Failed to process GeoIP database", "failed"),
        GeoIpUpdateError::UnknownProcessing => {
            log::error!("GeoIp update failed: {error}");
            failed("Unknown GeoIp processing error", "failed")
        }
    }
}

/// Maps an `IMDb` failure to a safe job outcome while logging detailed diagnostics for operators.
pub(crate) fn imdb_failure_outcome(error: &ImdbUpdateError) -> JobOutcome {
    match error {
        ImdbUpdateError::Disabled => failed("IMDb ratings update is disabled", "disabled"),
        ImdbUpdateError::AlreadyRunning => failed("IMDb ratings update already in progress", "already_running"),
        ImdbUpdateError::Cancelled => failed("IMDb ratings update was cancelled", "cancelled"),
        ImdbUpdateError::Expired => failed("IMDb ratings update expired while waiting", "expired"),
        ImdbUpdateError::DownloadFailed(_) => {
            log::error!("IMDb ratings download failed: {error}");
            failed("Failed to download IMDb ratings", "download_failed")
        }
        ImdbUpdateError::ProcessFailed(_) => {
            log::error!("IMDb ratings update failed: {error}");
            failed("Failed to process IMDb ratings", "failed")
        }
        ImdbUpdateError::Rejected(_) => {
            log::error!("IMDb ratings update rejected: {error}");
            failed("IMDb ratings update rejected", "failed")
        }
    }
}

/// The `error_kind` a failed maintenance job recorded.
pub fn job_error_kind(job: &JobDto) -> Option<&str> {
    job.result.as_ref().and_then(|result| result.get(ERROR_KIND)).and_then(serde_json::Value::as_str)
}

// ---------------------------------------------------------------------------
// Library scan
// ---------------------------------------------------------------------------

/// One library scan.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LibraryScanJob {
    pub force_rescan: bool,
    /// Prefixes the scan's log lines and progress message (`"Scheduled "`).
    #[serde(default)]
    pub message_prefix: String,
}

pub struct LibraryScanExecutor(AppStateBinding);

impl JobExecutor for LibraryScanExecutor {
    type Payload = LibraryScanJob;

    async fn run(&self, job: LibraryScanJob, ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down").without_retry();
        };
        ctx.report_progress(if job.force_rescan { "Rescanning the whole library" } else { "Scanning the library" });
        let (lib_config, metadata_update, storage_dir) = {
            let config = app_state.app_config.config.load();
            match config.library.as_ref() {
                Some(library) if library.enabled => {
                    (library.clone(), config.metadata_update.clone(), config.storage_dir.clone())
                }
                _ => return failed("The local library is not enabled", "disabled"),
            }
        };
        // Held for the scan, so a playlist update's library rescan skips instead of overlapping.
        let _permit = app_state.playlist_updates.update_guard.acquire_library_lock().await;
        // Build the plan only after the lock: inputs changed while this
        // job waited must be the ones the scan follows.
        let consumption = {
            let sources = app_state.app_config.sources.load();
            tuliprox_library::library::consumption_from_inputs(&sources.inputs, &lib_config.scan_directories)
        };
        let client = app_state.http_clients.default.load().as_ref().clone();
        let options = crate::api::tasks::LibraryScanTaskOptions {
            force_rescan: job.force_rescan,
            message_prefix: job.message_prefix,
            storage_dir,
            consumption: Some(consumption),
        };
        let _scan_guard = app_state.music_index.scan_started_guard();
        let scan_result =
            crate::api::tasks::run_library_scan(&app_state.event_manager, lib_config, metadata_update, client, options)
                .await;
        match scan_result {
            Ok(result) => {
                app_state.spawn_music_index_rebuild();
                let outcome = JobOutcome::succeeded();
                match serde_json::to_value(result) {
                    Ok(value) => outcome.with_result(value),
                    Err(_) => outcome,
                }
            }
            Err(error) => failed(&error, "scan_failed"),
        }
    }

    fn retry_payload(&self, job: &LibraryScanJob) -> Option<LibraryScanJob> { Some(job.clone()) }

    fn encode(&self, job: &LibraryScanJob) -> Option<serde_json::Value> { serde_json::to_value(job).ok() }

    fn decode(&self, value: serde_json::Value) -> Option<LibraryScanJob> { serde_json::from_value(value).ok() }
}

// ---------------------------------------------------------------------------
// GeoIp update
// ---------------------------------------------------------------------------

pub struct GeoIpUpdateExecutor(AppStateBinding);

impl JobExecutor for GeoIpUpdateExecutor {
    type Payload = ();

    async fn run(&self, (): (), ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down").without_retry();
        };
        ctx.report_progress("Downloading the GeoIP database");
        match app_state.update_geoip_db().await {
            Ok(()) => JobOutcome::succeeded(),
            Err(error) => geoip_failure_outcome(&error),
        }
    }

    fn retry_payload(&self, (): &()) -> Option<()> { Some(()) }

    fn encode(&self, (): &()) -> Option<serde_json::Value> { Some(serde_json::Value::Null) }

    fn decode(&self, _value: serde_json::Value) -> Option<()> { Some(()) }
}

// ---------------------------------------------------------------------------
// IMDb ratings update
// ---------------------------------------------------------------------------

pub struct ImdbRatingsUpdateExecutor(AppStateBinding);

impl JobExecutor for ImdbRatingsUpdateExecutor {
    type Payload = ();

    async fn run(&self, (): (), ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down").without_retry();
        };
        ctx.report_progress("Downloading the IMDb ratings");
        match app_state.update_imdb_ratings().await {
            Ok(rows) => JobOutcome::succeeded().with_result(serde_json::json!({ "rows": rows })),
            Err(error) => imdb_failure_outcome(&error),
        }
    }

    fn retry_payload(&self, (): &()) -> Option<()> { Some(()) }

    fn encode(&self, (): &()) -> Option<serde_json::Value> { Some(serde_json::Value::Null) }

    fn decode(&self, _value: serde_json::Value) -> Option<()> { Some(()) }
}

// ---------------------------------------------------------------------------
// Alias account check
// ---------------------------------------------------------------------------

pub struct AliasAccountCheckExecutor(AppStateBinding);

impl JobExecutor for AliasAccountCheckExecutor {
    type Payload = ();

    async fn run(&self, (): (), ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down").without_retry();
        };
        ctx.report_progress("Checking alias provider account info");
        crate::api::tasks::run_alias_account_check(&app_state, &ctx).await
    }

    fn retry_payload(&self, (): &()) -> Option<()> { None }

    fn encode(&self, (): &()) -> Option<serde_json::Value> { Some(serde_json::Value::Null) }

    fn decode(&self, _value: serde_json::Value) -> Option<()> { Some(()) }
}

/// Maps a finished `IMDb` job back to the result the synchronous endpoint answers with.
pub fn imdb_job_result(job: Option<&JobDto>) -> Result<usize, ImdbUpdateError> {
    let Some(job) = job else {
        return Err(ImdbUpdateError::ProcessFailed("The update job was lost".to_string()));
    };
    if job.state == JobState::Succeeded {
        let rows = job.result.as_ref().and_then(|result| result.get("rows")).and_then(serde_json::Value::as_u64);
        return Ok(rows.and_then(|rows| usize::try_from(rows).ok()).unwrap_or_default());
    }
    match job.state {
        JobState::Cancelled => return Err(ImdbUpdateError::Cancelled),
        JobState::Expired => return Err(ImdbUpdateError::Expired),
        _ => {}
    }
    let error = job.error.clone().unwrap_or_else(|| format!("The update ended {:?}", job.state));
    Err(match job_error_kind(job) {
        Some("disabled") => ImdbUpdateError::Disabled,
        Some("already_running") => ImdbUpdateError::AlreadyRunning,
        Some("download_failed") => ImdbUpdateError::DownloadFailed(error),
        _ => ImdbUpdateError::ProcessFailed(error),
    })
}

// ---------------------------------------------------------------------------
// Plugin tasks
// ---------------------------------------------------------------------------

/// What started a plugin task run.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PluginTaskTrigger {
    /// A cron fire at `at` (unix seconds) of `schedule`.
    Scheduled { at: i64, schedule: String },
    /// An operator's "run now".
    Manual,
    /// The plugin queued its own task through `host-v1-3`.
    Requested,
}

/// One run of a plugin's manifest task.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PluginTaskJob {
    pub plugin: String,
    pub task: String,
    pub trigger: PluginTaskTrigger,
}

impl PluginTaskJob {
    /// The resource every run of this task holds, so one task never runs twice at once.
    fn resource(&self) -> String { format!("plugin_task:{}/{}", self.plugin, self.task) }
}

pub struct PluginTaskExecutor(AppStateBinding);

impl JobExecutor for PluginTaskExecutor {
    type Payload = PluginTaskJob;

    async fn run(&self, job: PluginTaskJob, ctx: JobContext) -> JobOutcome {
        use crate::api::tasks::{run_plugin_task, PluginTaskResult, TaskTrigger};
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down").without_retry();
        };
        let (trigger, schedule) = match &job.trigger {
            PluginTaskTrigger::Scheduled { at, schedule } => {
                (TaskTrigger::Scheduled { at: *at }, Some(schedule.as_str()))
            }
            PluginTaskTrigger::Manual | PluginTaskTrigger::Requested => (TaskTrigger::Manual, None),
        };
        ctx.report_progress(format!("Running {} / {}", job.plugin, job.task));
        // A task run ends when its guest call is dropped, the same way a registry reload ends it.
        let result = tokio::select! {
            result = run_plugin_task(&app_state, &job.plugin, &job.task, trigger, schedule) => result,
            () = ctx.cancelled() => return JobOutcome::cancelled(),
        };
        match result {
            PluginTaskResult::Ran(run) => {
                let value = serde_json::to_value(&run).unwrap_or(serde_json::Value::Null);
                match run.error {
                    Some(error) => JobOutcome::failed(error).with_result(value),
                    None => JobOutcome::succeeded().with_result(value),
                }
            }
            PluginTaskResult::Skipped(reason) => JobOutcome {
                state: tuliprox_jobs::JobOutcomeState::Cancelled,
                error: Some(format!("Skipped: {reason}")),
                result: Some(serde_json::json!({ ERROR_KIND: "skipped", "reason": reason })),
                no_retry: true,
            },
            PluginTaskResult::Unknown(reason) => failed(&reason, "unknown").without_retry(),
        }
    }

    fn retry_payload(&self, job: &PluginTaskJob) -> Option<PluginTaskJob> { Some(job.clone()) }

    fn encode(&self, job: &PluginTaskJob) -> Option<serde_json::Value> { serde_json::to_value(job).ok() }

    fn decode(&self, value: serde_json::Value) -> Option<PluginTaskJob> { serde_json::from_value(value).ok() }
}

// ---------------------------------------------------------------------------
// The lanes
// ---------------------------------------------------------------------------

/// The maintenance lanes of the server.
///
/// Every lane is optional so that a state built without a runtime - in tests -
/// still has a value: a missing lane refuses every request as closed.
#[derive(Default)]
pub struct SystemJobs {
    library_scan: Option<JobLane<LibraryScanExecutor>>,
    geoip_update: Option<JobLane<GeoIpUpdateExecutor>>,
    imdb_ratings_update: Option<JobLane<ImdbRatingsUpdateExecutor>>,
    plugin_task: Option<JobLane<PluginTaskExecutor>>,
    alias_account_check: Option<JobLane<AliasAccountCheckExecutor>>,
}

fn closed() -> JobRejection {
    JobRejection { reason: shared::model::JobRejectReason::Closed, queued: 0, queue_size: 0, retry_after: None }
}

fn submit<X: JobExecutor>(
    lane: Option<&JobLane<X>>,
    request: JobRequest<X::Payload>,
) -> Result<JobAccepted, JobRejection> {
    lane.map_or_else(|| Err(closed()), |lane| lane.submit(request))
}

/// For a client that is answered once the job ended. A paused lane refuses it: the job would
/// not end before somebody resumes the lane.
fn submit_for_client<X: JobExecutor>(
    lane: Option<&JobLane<X>>,
    request: JobRequest<X::Payload>,
) -> Result<(JobAccepted, JobCompletion), JobRejection> {
    lane.ok_or_else(closed)?.submit_and_wait_unless_paused(request)
}

fn wait<X: JobExecutor>(lane: Option<&JobLane<X>>, id: &str) -> JobCompletion {
    match lane {
        Some(lane) => Box::pin(lane.wait_for(id)),
        None => Box::pin(std::future::ready(None)),
    }
}

impl SystemJobs {
    /// No lanes: every request is refused as closed.
    pub fn unavailable() -> Self { Self::default() }

    /// Starts the maintenance lanes with the configured settings.
    pub async fn start(
        app_config: &Arc<AppConfig>,
        event_manager: &Arc<EventManager>,
        binding: &AppStateBinding,
    ) -> Self {
        Self::start_with_mode(app_config, event_manager, binding, false).await
    }

    /// Starts the maintenance lanes without dispatching jobs until `resume` is called.
    pub async fn start_paused(
        app_config: &Arc<AppConfig>,
        event_manager: &Arc<EventManager>,
        binding: &AppStateBinding,
    ) -> Self {
        Self::start_with_mode(app_config, event_manager, binding, true).await
    }

    async fn start_with_mode(
        app_config: &Arc<AppConfig>,
        event_manager: &Arc<EventManager>,
        binding: &AppStateBinding,
        paused: bool,
    ) -> Self {
        async fn start_lane<X: tuliprox_jobs::JobExecutor>(
            name: &'static str,
            executor: X,
            lane_settings: tuliprox_jobs::LaneSettings,
            events: &Arc<dyn tuliprox_jobs::JobEventSink>,
            store: &Arc<dyn tuliprox_jobs::JobStore>,
            paused: bool,
        ) -> JobLane<X> {
            let events = Arc::clone(events);
            let store = Arc::clone(store);
            if paused {
                JobLane::start_paused(name, executor, lane_settings, events, store).await
            } else {
                JobLane::start(name, executor, lane_settings, events, store).await
            }
        }
        let (config, jobs, storage_dir) = {
            let config = app_config.config.load_full();
            let jobs = config.jobs.clone();
            let storage_dir = config.storage_dir.clone();
            (config, jobs, storage_dir)
        };
        let store: Arc<dyn tuliprox_jobs::JobStore> =
            Arc::new(tuliprox_jobs::FileJobStore::new(std::path::Path::new(&storage_dir).join("jobs")));
        let events: Arc<dyn tuliprox_jobs::JobEventSink> = Arc::new(EventBusJobSink(Arc::clone(event_manager)));
        let settings = |lane: &str, lane_config: &shared::model::JobLaneConfigDto| {
            super::effective_lane_settings(&config, lane, lane_config)
        };
        Self {
            library_scan: Some(
                start_lane(
                    JOB_LANE_LIBRARY_SCAN,
                    LibraryScanExecutor(binding.clone()),
                    settings(JOB_LANE_LIBRARY_SCAN, &jobs.library_scan),
                    &events,
                    &store,
                    paused,
                )
                .await,
            ),
            geoip_update: Some(
                start_lane(
                    JOB_LANE_GEOIP_UPDATE,
                    GeoIpUpdateExecutor(binding.clone()),
                    settings(JOB_LANE_GEOIP_UPDATE, &jobs.geoip_update),
                    &events,
                    &store,
                    paused,
                )
                .await,
            ),
            imdb_ratings_update: Some(
                start_lane(
                    JOB_LANE_IMDB_RATINGS_UPDATE,
                    ImdbRatingsUpdateExecutor(binding.clone()),
                    settings(JOB_LANE_IMDB_RATINGS_UPDATE, &jobs.imdb_ratings_update),
                    &events,
                    &store,
                    paused,
                )
                .await,
            ),
            plugin_task: Some(
                start_lane(
                    JOB_LANE_PLUGIN_TASK,
                    PluginTaskExecutor(binding.clone()),
                    settings(JOB_LANE_PLUGIN_TASK, &jobs.plugin_task),
                    &events,
                    &store,
                    paused,
                )
                .await,
            ),
            alias_account_check: Some(
                start_lane(
                    JOB_LANE_ALIAS_ACCOUNT_CHECK,
                    AliasAccountCheckExecutor(binding.clone()),
                    settings(JOB_LANE_ALIAS_ACCOUNT_CHECK, &jobs.alias_account_check),
                    &events,
                    &store,
                    paused,
                )
                .await,
            ),
        }
    }

    /// Adds every lane to the registry the jobs API reads.
    pub fn register(&self, registry: &JobRegistry) {
        if let Some(lane) = &self.library_scan {
            registry.register(Arc::new(lane.clone()));
        }
        if let Some(lane) = &self.geoip_update {
            registry.register(Arc::new(lane.clone()));
        }
        if let Some(lane) = &self.imdb_ratings_update {
            registry.register(Arc::new(lane.clone()));
        }
        if let Some(lane) = &self.plugin_task {
            registry.register(Arc::new(lane.clone()));
        }
        if let Some(lane) = &self.alias_account_check {
            registry.register(Arc::new(lane.clone()));
        }
    }

    /// Queues a library scan; an identical waiting scan absorbs it.
    pub fn submit_library_scan(&self, source: JobSourceDto, job: LibraryScanJob) -> Result<JobAccepted, JobRejection> {
        let summary = if job.force_rescan { "Full library rescan" } else { "Library scan" };
        let key = format!("scan:{}", job.force_rescan);
        let request = JobRequest::new(job, source, summary)
            .with_resources(JobResources::Exclusive)
            .with_dedupe_key(key)
            .not_cancellable_while_running();
        submit(self.library_scan.as_ref(), request)
    }

    /// Queues a `GeoIp` database download; a waiting or running one answers it too.
    pub fn submit_geoip_update(&self, source: JobSourceDto) -> Result<JobAccepted, JobRejection> {
        submit(self.geoip_update.as_ref(), geoip_update_request(source))
    }

    /// Queues a `GeoIp` database download and registers a completion receiver before dispatch.
    pub fn submit_geoip_update_and_wait(
        &self,
        source: JobSourceDto,
    ) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        submit_for_client(self.geoip_update.as_ref(), geoip_update_request(source))
    }

    /// Queues a scheduled `GeoIp` database download; on a paused lane it waits there.
    pub fn schedule_geoip_update(&self, source: JobSourceDto) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        self.geoip_update.as_ref().ok_or_else(closed)?.submit_and_wait(geoip_update_request(source))
    }

    /// Queues an `IMDb` ratings download; a waiting or running one answers it too.
    pub fn submit_imdb_update(&self, source: JobSourceDto) -> Result<JobAccepted, JobRejection> {
        submit(self.imdb_ratings_update.as_ref(), imdb_update_request(source))
    }

    /// Queues an `IMDb` ratings download and registers a completion receiver before dispatch.
    pub fn submit_imdb_update_and_wait(
        &self,
        source: JobSourceDto,
    ) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        submit_for_client(self.imdb_ratings_update.as_ref(), imdb_update_request(source))
    }

    /// Queues a scheduled `IMDb` ratings download; on a paused lane it waits there.
    pub fn schedule_imdb_update(&self, source: JobSourceDto) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        self.imdb_ratings_update.as_ref().ok_or_else(closed)?.submit_and_wait(imdb_update_request(source))
    }

    /// Queues a scheduled alias account check; concurrent calls fold into the active job.
    pub fn schedule_alias_account_check(
        &self,
        source: JobSourceDto,
    ) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        self.alias_account_check.as_ref().ok_or_else(closed)?.submit_and_wait(alias_account_check_request(source))
    }

    /// Queues a run of a plugin task.
    ///
    /// Every run of one task holds the same resource, so it never runs twice
    /// at once. A scheduled or plugin-requested fire follows the task's
    /// manifest `concurrency`: `queue` keeps one waiting fire (a later one folds
    /// into it), `skip` drops a fire while the task waits or runs and reports
    /// the covering run (`JobSubmitOutcome::CoveredBy`).
    /// A manual run always queues, ahead of the fires, and is never folded.
    pub fn submit_plugin_task(
        &self,
        source: JobSourceDto,
        job: PluginTaskJob,
        queue_fires: bool,
        add_requester_on_skip: bool,
    ) -> Result<JobSubmitOutcome, JobRejection> {
        let Some(lane) = self.plugin_task.as_ref() else {
            return Err(closed());
        };
        let manual = job.trigger == PluginTaskTrigger::Manual;
        let skip_if_active = !manual && !queue_fires;
        let request = plugin_task_request(source, job);
        if skip_if_active {
            // Checked inside the lane's lock: a run queued or finished meanwhile cannot slip past the check.
            lane.submit_unless_active(request, add_requester_on_skip)
        } else {
            lane.submit(request).map(JobSubmitOutcome::Accepted)
        }
    }

    /// Queues a manual plugin task run and registers its completion receiver before dispatch.
    pub fn submit_manual_plugin_task_and_wait(
        &self,
        source: JobSourceDto,
        job: PluginTaskJob,
    ) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        submit_for_client(self.plugin_task.as_ref(), plugin_task_request(source, job))
    }

    /// Resolves once the job with this id in the named lane finished.
    pub fn completion(&self, lane: &str, id: &str) -> JobCompletion {
        match lane {
            JOB_LANE_LIBRARY_SCAN => wait(self.library_scan.as_ref(), id),
            JOB_LANE_GEOIP_UPDATE => wait(self.geoip_update.as_ref(), id),
            JOB_LANE_IMDB_RATINGS_UPDATE => wait(self.imdb_ratings_update.as_ref(), id),
            JOB_LANE_PLUGIN_TASK => wait(self.plugin_task.as_ref(), id),
            JOB_LANE_ALIAS_ACCOUNT_CHECK => wait(self.alias_account_check.as_ref(), id),
            _ => Box::pin(std::future::ready(None)),
        }
    }
}

fn alias_account_check_request(source: JobSourceDto) -> JobRequest<()> {
    JobRequest::new((), source, "Alias account check")
        .with_resources(JobResources::Exclusive)
        .with_dedupe_key(JOB_LANE_ALIAS_ACCOUNT_CHECK)
        .reusing_running()
}

fn geoip_update_request(source: JobSourceDto) -> JobRequest<()> {
    JobRequest::new((), source, "GeoIp database update")
        .with_resources(JobResources::Exclusive)
        .with_dedupe_key("geoip")
        .reusing_running()
        .not_cancellable_while_running()
}

fn imdb_update_request(source: JobSourceDto) -> JobRequest<()> {
    JobRequest::new((), source, "IMDb ratings update")
        .with_resources(JobResources::Exclusive)
        .with_dedupe_key("imdb")
        .reusing_running()
        .not_cancellable_while_running()
}

fn plugin_task_request(source: JobSourceDto, job: PluginTaskJob) -> JobRequest<PluginTaskJob> {
    let resource = job.resource();
    let manual = job.trigger == PluginTaskTrigger::Manual;
    let summary = format!("{} / {}", job.plugin, job.task);
    let mut request = JobRequest::new(job, source, summary).with_resources(JobResources::keys([resource.clone()]));
    if manual {
        request = request.with_priority(shared::model::JobPriority::High);
    } else {
        request = request.with_dedupe_key(resource);
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{JobChange, JobEventDto};

    fn finished(state: JobState) -> JobDto {
        let mut dto = crate::api::model::sample_job_changed_event_job();
        dto.state = state;
        dto
    }

    #[test]
    fn a_cancelled_or_expired_imdb_job_maps_to_its_distinct_error() {
        assert!(matches!(imdb_job_result(Some(&finished(JobState::Cancelled))), Err(ImdbUpdateError::Cancelled)));
        assert!(matches!(imdb_job_result(Some(&finished(JobState::Expired))), Err(ImdbUpdateError::Expired)));
        assert!(matches!(imdb_job_result(Some(&finished(JobState::Failed))), Err(ImdbUpdateError::ProcessFailed(_))));
        assert!(matches!(imdb_job_result(None), Err(ImdbUpdateError::ProcessFailed(_))));
    }

    #[tokio::test]
    async fn a_paused_lane_refuses_a_client_that_waits_for_the_end_but_queues_the_others() {
        use tuliprox_jobs::LaneHandle;
        struct Done;
        impl JobExecutor for Done {
            type Payload = ();
            fn run(&self, (): (), _ctx: JobContext) -> impl std::future::Future<Output = JobOutcome> + Send {
                std::future::ready(JobOutcome::succeeded())
            }
        }
        let lane = JobLane::start(
            "lane",
            Done,
            tuliprox_jobs::LaneSettings::default(),
            Arc::new(tuliprox_jobs::NoJobEvents),
            Arc::new(tuliprox_jobs::NoJobStore),
        )
        .await;
        let request = || JobRequest::new((), JobSourceDto::new(shared::model::JobSourceKind::Api), "run");
        lane.set_paused(true);
        let refused = submit_for_client(Some(&lane), request()).err().map(|rejection| rejection.reason);
        assert_eq!(refused, Some(shared::model::JobRejectReason::Paused));
        assert!(submit(Some(&lane), request()).is_ok());
        let (_, scheduled) = lane.submit_and_wait(request()).expect("a scheduled run waits on the paused lane");
        lane.set_paused(false);
        assert!(submit_for_client(Some(&lane), request()).is_ok());
        assert_eq!(scheduled.await.map(|job| job.state), Some(JobState::Succeeded));
        lane.shutdown();
    }

    #[test]
    fn geoip_and_imdb_failures_keep_raw_download_diagnostics_out_of_plugin_events_and_alerts() {
        let secret_url = "https://geo.example.test/db.csv?license_key=super-secret-token";
        let geoip_outcome = geoip_failure_outcome(&GeoIpUpdateError::DownloadFailed(format!(
            "error sending request for url ({secret_url})"
        )));
        let mut geoip_dto = finished(JobState::Failed);
        geoip_dto.lane = JOB_LANE_GEOIP_UPDATE.to_string();
        geoip_dto.error = geoip_outcome.error;
        geoip_dto.result = geoip_outcome.result;
        geoip_dto.retries_exhausted = true;
        geoip_dto.attempt = 3;

        assert_eq!(job_error_kind(&geoip_dto), Some("download_failed"));
        let plugin_event = JobEventDto { change: JobChange::Finished, job: geoip_dto.clone() }.redacted_for_plugins();
        let plugin_json = serde_json::to_string(&plugin_event).unwrap();
        assert!(!plugin_json.contains("super-secret-token"));
        assert!(!plugin_json.contains("geo.example.test"));

        let alert = super::super::job_alert(&JobEventDto { change: JobChange::Finished, job: geoip_dto }, 1_000)
            .expect("exhausted retry raises alert");
        let alert_json = serde_json::to_string(&alert).unwrap();
        assert!(!alert_json.contains("super-secret-token"));
        assert!(!alert_json.contains("geo.example.test"));

        let imdb_outcome = imdb_failure_outcome(&ImdbUpdateError::DownloadFailed(format!("GET {secret_url} failed")));
        let mut imdb_dto = finished(JobState::Failed);
        imdb_dto.error = imdb_outcome.error;
        imdb_dto.result = imdb_outcome.result;
        assert_eq!(job_error_kind(&imdb_dto), Some("download_failed"));
        assert!(!imdb_dto.error.as_deref().unwrap_or_default().contains("super-secret-token"));
        assert!(matches!(imdb_job_result(Some(&imdb_dto)), Err(ImdbUpdateError::DownloadFailed(_))));
    }
}
