//! The maintenance lanes: local library scans, `GeoIp` database updates and
//! `IMDb` ratings updates.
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
    JobDto, JobSourceDto, JobState, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE, JOB_LANE_LIBRARY_SCAN,
};
use std::sync::{Arc, Weak};
use tokio::sync::watch;
use tuliprox_jobs::{
    JobAccepted, JobContext, JobExecutor, JobLane, JobOutcome, JobRegistry, JobRejection, JobRequest, JobResources,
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

fn failed(error: &impl std::fmt::Display, kind: &str) -> JobOutcome {
    JobOutcome::failed(error.to_string()).with_result(serde_json::json!({ ERROR_KIND: kind }))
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

    async fn run(&self, job: LibraryScanJob, _ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down");
        };
        let (lib_config, metadata_update, storage_dir) = {
            let config = app_state.app_config.config.load();
            match config.library.as_ref() {
                Some(library) if library.enabled => {
                    (library.clone(), config.metadata_update.clone(), config.storage_dir.clone())
                }
                _ => return failed(&"The local library is not enabled", "disabled"),
            }
        };
        // Held for the scan, so a playlist update's library rescan skips instead of overlapping.
        let _permit = app_state.playlist_updates.update_guard.acquire_library_lock().await;
        let client = app_state.http_clients.default.load().as_ref().clone();
        let options = crate::api::tasks::LibraryScanTaskOptions {
            force_rescan: job.force_rescan,
            message_prefix: job.message_prefix,
            storage_dir,
        };
        match crate::api::tasks::run_library_scan(
            &app_state.event_manager,
            lib_config,
            metadata_update,
            client,
            options,
        )
        .await
        {
            Ok(result) => {
                let outcome = JobOutcome::succeeded();
                match serde_json::to_value(result) {
                    Ok(value) => outcome.with_result(value),
                    Err(_) => outcome,
                }
            }
            Err(error) => failed(&error, "scan_failed"),
        }
    }

    fn encode(&self, job: &LibraryScanJob) -> Option<serde_json::Value> { serde_json::to_value(job).ok() }

    fn decode(&self, value: serde_json::Value) -> Option<LibraryScanJob> { serde_json::from_value(value).ok() }
}

// ---------------------------------------------------------------------------
// GeoIp update
// ---------------------------------------------------------------------------

pub struct GeoIpUpdateExecutor(AppStateBinding);

impl JobExecutor for GeoIpUpdateExecutor {
    type Payload = ();

    async fn run(&self, (): (), _ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down");
        };
        match app_state.update_geoip_db().await {
            Ok(()) => JobOutcome::succeeded(),
            Err(error @ GeoIpUpdateError::Disabled) => failed(&error, "disabled"),
            Err(error @ GeoIpUpdateError::DownloadFailed(_)) => failed(&error, "download_failed"),
            Err(error) => failed(&error, "failed"),
        }
    }

    fn encode(&self, (): &()) -> Option<serde_json::Value> { Some(serde_json::Value::Null) }

    fn decode(&self, _value: serde_json::Value) -> Option<()> { Some(()) }
}

// ---------------------------------------------------------------------------
// IMDb ratings update
// ---------------------------------------------------------------------------

pub struct ImdbRatingsUpdateExecutor(AppStateBinding);

impl JobExecutor for ImdbRatingsUpdateExecutor {
    type Payload = ();

    async fn run(&self, (): (), _ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.0.app_state().await else {
            return JobOutcome::failed("The server is shutting down");
        };
        match app_state.update_imdb_ratings().await {
            Ok(rows) => JobOutcome::succeeded().with_result(serde_json::json!({ "rows": rows })),
            Err(error @ ImdbUpdateError::Disabled) => failed(&error, "disabled"),
            Err(error @ ImdbUpdateError::AlreadyRunning) => failed(&error, "already_running"),
            Err(error @ ImdbUpdateError::DownloadFailed(_)) => failed(&error, "download_failed"),
            Err(error) => failed(&error, "failed"),
        }
    }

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
    let error = job.error.clone().unwrap_or_else(|| format!("The update ended {:?}", job.state));
    Err(match job_error_kind(job) {
        Some("disabled") => ImdbUpdateError::Disabled,
        Some("already_running") => ImdbUpdateError::AlreadyRunning,
        Some("download_failed") => ImdbUpdateError::DownloadFailed(error),
        _ => ImdbUpdateError::ProcessFailed(error),
    })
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
        let (jobs, storage_dir) = {
            let config = app_config.config.load();
            (config.jobs.clone(), config.storage_dir.clone())
        };
        let store: Arc<dyn tuliprox_jobs::JobStore> =
            Arc::new(tuliprox_jobs::FileJobStore::new(std::path::Path::new(&storage_dir).join("jobs")));
        let events: Arc<dyn tuliprox_jobs::JobEventSink> = Arc::new(EventBusJobSink(Arc::clone(event_manager)));
        let settings = |config: &shared::model::JobLaneConfigDto| tuliprox_jobs::LaneSettings::from(config);
        Self {
            library_scan: Some(
                JobLane::start(
                    JOB_LANE_LIBRARY_SCAN,
                    LibraryScanExecutor(binding.clone()),
                    settings(&jobs.library_scan),
                    Arc::clone(&events),
                    Arc::clone(&store),
                )
                .await,
            ),
            geoip_update: Some(
                JobLane::start(
                    JOB_LANE_GEOIP_UPDATE,
                    GeoIpUpdateExecutor(binding.clone()),
                    settings(&jobs.geoip_update),
                    Arc::clone(&events),
                    Arc::clone(&store),
                )
                .await,
            ),
            imdb_ratings_update: Some(
                JobLane::start(
                    JOB_LANE_IMDB_RATINGS_UPDATE,
                    ImdbRatingsUpdateExecutor(binding.clone()),
                    settings(&jobs.imdb_ratings_update),
                    events,
                    store,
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

    /// Queues a `GeoIp` database download; a waiting one absorbs it.
    pub fn submit_geoip_update(&self, source: JobSourceDto) -> Result<JobAccepted, JobRejection> {
        let request = JobRequest::new((), source, "GeoIp database update")
            .with_resources(JobResources::Exclusive)
            .with_dedupe_key("geoip")
            .not_cancellable_while_running();
        submit(self.geoip_update.as_ref(), request)
    }

    /// Queues an `IMDb` ratings download; a waiting one absorbs it.
    pub fn submit_imdb_update(&self, source: JobSourceDto) -> Result<JobAccepted, JobRejection> {
        let request = JobRequest::new((), source, "IMDb ratings update")
            .with_resources(JobResources::Exclusive)
            .with_dedupe_key("imdb")
            .not_cancellable_while_running();
        submit(self.imdb_ratings_update.as_ref(), request)
    }

    /// Resolves once the job with this id in the named lane finished.
    pub fn completion(&self, lane: &str, id: &str) -> JobCompletion {
        match lane {
            JOB_LANE_LIBRARY_SCAN => wait(self.library_scan.as_ref(), id),
            JOB_LANE_GEOIP_UPDATE => wait(self.geoip_update.as_ref(), id),
            JOB_LANE_IMDB_RATINGS_UPDATE => wait(self.imdb_ratings_update.as_ref(), id),
            _ => Box::pin(std::future::ready(None)),
        }
    }
}
