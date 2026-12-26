//! The playlist update lane: what one update job carries, how it runs, and the
//! port every caller submits through.
//!
//! Manual updates, schedules, the boot update, metadata-triggered updates,
//! failover, media-server refreshes, MCP and plugins all go through one
//! [`PlaylistUpdateSubmit`]. In the server that is a [`PlaylistUpdateQueue`] -
//! a `tuliprox-jobs` lane - so every update shares one queue size, one
//! parallel limit, one history and one set of metrics.

use super::update_runtime::{run_on, run_on_update_threads};
use crate::{
    api::model::{AppState, UpdateGuard},
    model::{ProcessTargets, SourcesConfig},
    processing::processor::EpgRefresh,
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
    /// Downloads only these guides; every input is read from its stored playlist.
    pub epg_refresh: Option<EpgRefresh>,
    /// Re-resolve `targets` when the job starts, from the then-current sources:
    /// a schedule names targets, and their ids may change while the job waits.
    pub resolve_on_start: Option<ScheduleTargets>,
    /// The sources revision `targets` was resolved against. A job whose sources
    /// changed before it starts is re-resolved by target name, or fails when it
    /// pins more than names (an input action, a contents replacement, a scope).
    pub sources_revision: Option<String>,
    /// What the job will run against, fixed by the queue each time it considers
    /// starting the job ([`JobExecutor::prepare`]): the reservation and the run
    /// read the same sources snapshot. Never persisted.
    pub prepared: Option<PreparedRun>,
}

/// The sources snapshot a job's reservation was computed from, and the targets
/// resolved against it (or why they could not be).
#[derive(Clone, Debug)]
pub struct PreparedRun {
    pub sources: Arc<SourcesConfig>,
    pub targets: Result<Arc<ProcessTargets>, String>,
    resources: std::collections::BTreeSet<String>,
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
            epg_refresh: None,
            resolve_on_start: None,
            sources_revision: None,
            prepared: None,
        }
    }

    /// Records the sources revision `targets` was resolved against.
    #[must_use]
    pub fn resolved_against(mut self, sources: &SourcesConfig) -> Self {
        self.sources_revision = Some(sources.playlist_update_scope().revision());
        self
    }
}

/// Waits for a job to finish; `None` when the queue does not know it.
pub type JobCompletion = Pin<Box<dyn Future<Output = Option<JobDto>> + Send>>;

/// Where playlist updates are submitted.
pub trait PlaylistUpdateSubmit: Send + Sync {
    /// Queues the job, folds it into an identical waiting one, or refuses it.
    fn submit(&self, source: JobSourceDto, job: PlaylistUpdateJob) -> Result<JobAccepted, JobRejection>;

    /// Queues an update and registers its completion receiver under the lane lock.
    fn submit_and_wait(
        &self,
        source: JobSourceDto,
        job: PlaylistUpdateJob,
    ) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        let accepted = self.submit(source, job)?;
        let completion = self.completion(&accepted.id);
        Ok((accepted, completion))
    }

    /// Resolves once the job with this id finished.
    fn completion(&self, id: &str) -> JobCompletion;

    /// The sources were reloaded: waiting jobs recompute which targets and inputs they touch.
    fn sources_changed(&self) {}
}

/// What starts, serializes and narrows playlist updates.
pub struct PlaylistUpdateControl {
    /// Targets forced by program arguments. Shared with the queue's executor,
    /// which narrows scheduled jobs to them when they start.
    pub forced_targets: Arc<ArcSwap<ProcessTargets>>,
    pub update_guard: UpdateGuard,
    /// Every playlist update is submitted here.
    pub queue: Arc<dyn PlaylistUpdateSubmit>,
}

impl PlaylistUpdateControl {
    pub fn new(forced_targets: Arc<ArcSwap<ProcessTargets>>, queue: Arc<dyn PlaylistUpdateSubmit>) -> Self {
        Self { forced_targets, update_guard: UpdateGuard::new(), queue }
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
            Arc::new(ArcSwap::from_pointee(ProcessTargets {
                enabled: false,
                inputs: Vec::new(),
                targets: Vec::new(),
                target_names: Vec::new(),
            })),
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

    fn build_request(&self, source: JobSourceDto, mut job: PlaylistUpdateJob) -> JobRequest<PlaylistUpdateJob> {
        let sources = self.app_config.sources.load();
        if job.resolve_on_start.is_none() && job.sources_revision.is_none() {
            // A caller that resolved its ids without saying against what resolved
            // them against the sources current a moment ago.
            job.sources_revision = Some(sources.playlist_update_scope().revision());
        }
        let resources = job_resources(&sources, &job);
        let summary = job_summary(&job);
        let dedupe_key = job_dedupe_key(&job);
        let id = job.run_id.to_string();
        JobRequest::new(job, source, summary).with_id(id).with_resources(resources).with_dedupe_key(dedupe_key)
    }
}

impl PlaylistUpdateSubmit for PlaylistUpdateQueue {
    fn submit(&self, source: JobSourceDto, job: PlaylistUpdateJob) -> Result<JobAccepted, JobRejection> {
        self.lane.submit(self.build_request(source, job))
    }

    fn submit_and_wait(
        &self,
        source: JobSourceDto,
        job: PlaylistUpdateJob,
    ) -> Result<(JobAccepted, JobCompletion), JobRejection> {
        self.lane.submit_and_wait(self.build_request(source, job))
    }

    fn completion(&self, id: &str) -> JobCompletion { Box::pin(self.lane.wait_for(id)) }

    fn sources_changed(&self) { self.lane.refresh(); }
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
    let schedule = scheduled_targets(sources, job);
    let selection = match &schedule {
        Some(ScheduleTargets(None)) => return JobResources::Exclusive,
        Some(ScheduleTargets(Some(names))) => UpdateSelection::Named(Some(names)),
        None if !job.targets.enabled => return JobResources::Exclusive,
        None => UpdateSelection::Targets(&job.targets),
    };
    JobResources::Shared(playlist_update_resources(sources, selection))
}

/// The targets a scheduled job names. An EPG update that names sources reaches only the targets that use them.
fn scheduled_targets(sources: &SourcesConfig, job: &PlaylistUpdateJob) -> Option<ScheduleTargets> {
    let schedule = job.resolve_on_start.as_ref()?;
    let Some(refresh) = job.epg_refresh.as_ref().filter(|refresh| refresh.sources.is_some()) else {
        return Some(schedule.clone());
    };
    let is_wanted = |name: &str| {
        schedule.0.as_ref().is_none_or(|names| names.iter().any(|wanted| wanted.eq_ignore_ascii_case(name)))
    };
    let uses_source = |input_name: &Arc<str>| {
        sources
            .get_input_by_name(input_name)
            .and_then(|input| input.epg.as_ref())
            .is_some_and(|epg| epg.sources.iter().any(|source| refresh.selects(source.name.as_deref())))
    };
    let names = sources
        .sources
        .iter()
        .filter(|source| source.inputs.iter().any(uses_source))
        .flat_map(|source| &source.targets)
        .filter(|target| target.enabled && is_wanted(&target.name))
        .map(|target| target.name.clone())
        .collect();
    Some(ScheduleTargets(Some(names)))
}

/// Every input (and input alias) the selected targets read, by name.
pub(super) fn stored_input_names(sources: &SourcesConfig, targets: &ProcessTargets) -> HashSet<Arc<str>> {
    let mut names = HashSet::new();
    for source in &sources.sources {
        if !source.targets.iter().any(|target| targets.has_target(target.id)) {
            continue;
        }
        for input in sources.inputs.iter().filter(|input| source.inputs.contains(&input.name)) {
            if !targets.has_input(input.id) {
                continue;
            }
            names.insert(Arc::clone(&input.name));
            for alias in input.aliases.iter().flatten() {
                names.insert(Arc::clone(&alias.name));
            }
        }
    }
    names
}

fn job_summary(job: &PlaylistUpdateJob) -> String {
    let names: Vec<&str> = match &job.resolve_on_start {
        Some(ScheduleTargets(Some(names))) => names.iter().map(String::as_str).collect(),
        None if job.targets.enabled => job.targets.target_names.iter().map(String::as_str).collect(),
        Some(ScheduleTargets(None)) | None => Vec::new(),
    };
    let mut summary = if names.is_empty() { "All targets".to_string() } else { names.join(", ") };
    if let Some(refresh) = &job.epg_refresh {
        let guides = refresh.sources.as_ref().map_or_else(|| "all sources".to_string(), |names| names.join(", "));
        let _ = write!(summary, " (EPG: {guides})");
    }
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
        shared::model::InputUpdateAction::Rebuild => "target rebuild",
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
        "epg_refresh": job.epg_refresh,
        "schedule": job.resolve_on_start,
        "sources_revision": job.sources_revision,
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Running a job
// ---------------------------------------------------------------------------

/// Runs one playlist update job with the server's state.
pub struct PlaylistUpdateExecutor {
    app: super::AppStateBinding,
    app_config: Arc<crate::model::AppConfig>,
    forced_targets: Arc<ArcSwap<ProcessTargets>>,
}

impl PlaylistUpdateExecutor {
    pub fn new(
        app: super::AppStateBinding,
        app_config: Arc<crate::model::AppConfig>,
        forced_targets: Arc<ArcSwap<ProcessTargets>>,
    ) -> Self {
        Self { app, app_config, forced_targets }
    }

    /// Resolves the job against `sources`: what it will update, and so what it holds.
    fn prepare_against(&self, job: &PlaylistUpdateJob, sources: Arc<SourcesConfig>) -> PreparedRun {
        let targets = resolve_targets(&sources, &self.forced_targets.load(), job).map(Arc::new);
        let resources = match &targets {
            Ok(targets) => crate::processing::processor::playlist_update_resources(
                &sources,
                crate::processing::processor::UpdateSelection::Targets(targets),
            ),
            // A job that cannot run touches nothing; it fails as soon as it starts.
            Err(_) => std::collections::BTreeSet::new(),
        };
        PreparedRun { sources, targets, resources }
    }
}

/// The targets a job updates when it starts against `sources`.
///
/// A scheduled job resolves its names now and fails when one no longer exists,
/// rather than widening to every target. A job with resolved ids keeps them
/// while the sources are the ones they were resolved against. After a change
/// it is re-resolved by target name; an input action, a contents replacement
/// or a pinned scope cannot be re-resolved, so that job fails.
fn resolve_targets(
    sources: &SourcesConfig,
    forced: &ProcessTargets,
    job: &PlaylistUpdateJob,
) -> Result<ProcessTargets, String> {
    if let Some(ScheduleTargets(names)) = scheduled_targets(sources, job) {
        if job.epg_refresh.is_some() && names.as_ref().is_some_and(Vec::is_empty) {
            return Err("No target uses the EPG sources of this schedule".to_string());
        }
        return resolve_schedule_targets(sources, forced, names.as_ref());
    }
    let revision = sources.playlist_update_scope().revision();
    if job.sources_revision.as_deref().is_none_or(|resolved| resolved == revision) {
        return Ok((*job.targets).clone());
    }
    if job.input_action.is_some() || job.replace_target_contents || job.expected_scope.is_some() {
        return Err("The sources changed while this update waited; request it again".to_string());
    }
    if !job.targets.enabled {
        return sources.validate_targets(None).map_err(|err| err.to_string());
    }
    sources
        .validate_targets(Some(&job.targets.target_names))
        .map_err(|err| format!("The sources changed while this update waited and its targets no longer resolve: {err}"))
}

/// A schedule's targets against `sources`, narrowed to the targets forced on
/// the command line. A named target that no longer exists fails the job.
fn resolve_schedule_targets(
    sources: &SourcesConfig,
    forced: &ProcessTargets,
    names: Option<&Vec<String>>,
) -> Result<ProcessTargets, String> {
    let resolved =
        sources.validate_targets(names).map_err(|err| format!("A scheduled target no longer exists: {err}"))?;
    if !resolved.enabled {
        // The schedule names no targets: every target, or the forced ones.
        return Ok(if forced.enabled { forced.clone() } else { resolved });
    }
    if !forced.enabled {
        return Ok(resolved);
    }
    // Forced targets narrow the schedule's targets; its inputs stay as resolved.
    let targets: Vec<u16> = resolved.targets.iter().filter(|id| forced.targets.contains(id)).copied().collect();
    let target_names =
        resolved.target_names.iter().filter(|name| forced.target_names.contains(name)).cloned().collect();
    Ok(ProcessTargets { enabled: true, inputs: resolved.inputs, targets, target_names })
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
    #[serde(default)]
    epg_refresh: Option<EpgRefresh>,
    resolve_on_start: Option<ScheduleTargets>,
    /// The revision the ids were resolved against.
    #[serde(default, alias = "revision")]
    sources_revision: Option<String>,
}

impl JobExecutor for PlaylistUpdateExecutor {
    type Payload = PlaylistUpdateJob;

    async fn run(&self, mut job: PlaylistUpdateJob, ctx: JobContext) -> JobOutcome {
        let Some(app_state) = self.app.app_state().await else {
            return JobOutcome::failed("The server is shutting down").without_retry();
        };
        // Always prepared by the lane before it starts; a job started otherwise
        // resolves against the sources current now.
        let prepared =
            job.prepared.take().unwrap_or_else(|| self.prepare_against(&job, self.app_config.sources.load_full()));
        run_playlist_update_job(&app_state, job, prepared, ctx).await
    }

    fn prepare(&self, job: &mut PlaylistUpdateJob) -> Option<JobResources> {
        let sources = self.app_config.sources.load_full();
        let current = job.prepared.as_ref().is_some_and(|prepared| Arc::ptr_eq(&prepared.sources, &sources));
        if !current {
            job.prepared = Some(self.prepare_against(job, sources));
        }
        // An update of every target runs alone: keys of an older snapshot would not keep a
        // job for targets added by a reload from starting beside it.
        job.prepared.as_ref().map(|prepared| match &prepared.targets {
            Ok(targets) if !targets.enabled => JobResources::Exclusive,
            _ => JobResources::Shared(prepared.resources.clone()),
        })
    }

    /// The copy kept for a retry drops the prepared run: `prepare` resolves it again, and holding
    /// it would keep a replaced sources config alive for as long as the job sits in the history.
    fn retry_payload(&self, job: &PlaylistUpdateJob) -> Option<PlaylistUpdateJob> {
        Some(PlaylistUpdateJob { prepared: None, ..job.clone() })
    }

    /// A job queued again by hand is a new run, with its own id.
    fn restamp(&self, job: &mut PlaylistUpdateJob) -> Option<String> {
        job.run_id = PlaylistUpdateRunId::generate();
        Some(job.run_id.to_string())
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
            epg_refresh: job.epg_refresh.clone(),
            resolve_on_start: job.resolve_on_start.clone(),
            sources_revision: job.sources_revision.clone(),
        })
        .ok()
    }

    fn decode(&self, value: serde_json::Value) -> Option<PlaylistUpdateJob> {
        let persisted: PersistedPlaylistUpdateJob = serde_json::from_value(value).ok()?;
        // Sources that changed while the server was down are handled when the job
        // is prepared to start, like a change while it waits: re-resolved by name,
        // or failed when it pins more than names.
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
            epg_refresh: persisted.epg_refresh,
            resolve_on_start: persisted.resolve_on_start,
            sources_revision: persisted.sources_revision,
            prepared: None,
        })
    }
}

async fn run_playlist_update_job(
    app_state: &Arc<AppState>,
    job: PlaylistUpdateJob,
    prepared: PreparedRun,
    ctx: JobContext,
) -> JobOutcome {
    use crate::processing::processor::{exec_processing, next_playlist_update_run_order, ProcessingRun};

    let targets = match prepared.targets {
        Ok(targets) => targets,
        Err(reason) => {
            log::warn!("Playlist update {} not run: {reason}", job.run_id);
            // The run never starts, so its outcome is published here: the Web UI follows runs by id.
            let mut summary = shared::model::PlaylistUpdateSummary::for_run(
                job.run_id,
                next_playlist_update_run_order(),
                PlaylistUpdateState::Failure,
            );
            summary.error = Some(reason.clone());
            app_state.event_manager.send_event(shared::model::EventMessage::PlaylistUpdate(summary));
            // The same targets would be missing on every attempt.
            return JobOutcome::failed(reason).without_retry();
        }
    };
    ctx.report_progress(if targets.target_names.is_empty() {
        "Updating all targets".to_string()
    } else {
        format!("Updating {}", targets.target_names.join(", "))
    });
    let is_epg_refresh = job.epg_refresh.is_some();
    let stored_inputs =
        if is_epg_refresh { Some(stored_input_names(&prepared.sources, &targets)) } else { job.pre_processed_inputs };
    // Routing is pinned with the sources: a reload during the run reaches only later runs.
    let http_clients =
        match crate::api::model::pin_http_clients(&app_state.http_clients, &app_state.app_config, &prepared.sources) {
            Ok(clients) => Arc::new(clients),
            Err(err) => {
                let reason = format!("The proxy routes of this update are not valid: {err}");
                let mut summary = shared::model::PlaylistUpdateSummary::for_run(
                    job.run_id,
                    next_playlist_update_run_order(),
                    PlaylistUpdateState::Failure,
                );
                summary.error = Some(reason.clone());
                app_state.event_manager.send_event(shared::model::EventMessage::PlaylistUpdate(summary));
                return JobOutcome::failed(reason).without_retry();
            }
        };
    let update_guard = app_state.playlist_updates.update_guard.clone();
    let permit = update_guard.acquire_playlist_lock().await;
    let client = http_clients.default.load().as_ref().clone();
    let server = tokio::runtime::Handle::current();
    let run = ProcessingRun::for_run(
        job.run_id,
        client,
        Arc::clone(&app_state.app_config),
        targets,
        Arc::clone(&app_state.event_manager),
    )
    .with_http_clients(http_clients)
    .with_expected_scope(job.expected_scope)
    .with_replace_target_contents(job.replace_target_contents)
    .with_manual_input_update(job.input_action)
    .with_pre_processed_inputs(stored_inputs)
    .with_epg_refresh(job.epg_refresh)
    .with_bootstrap({
        let state = Arc::clone(app_state);
        move || {
            let state = Arc::clone(&state);
            let server = server.clone();
            async move {
                // Asks the provider panels, which a guide refresh has no reason to do. It uses the
                // connections of the server, so it stays on the threads of the server.
                if !is_epg_refresh {
                    run_on(&server, async move { crate::api::sync_panel_api_exp_dates(&state).await }).await;
                }
            }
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
    .with_sources(prepared.sources)
    .with_acquired_permit(permit);
    let outcome = run_on_update_threads(exec_processing(run)).await;
    crate::api::api_utils::failover_group_hot_apply::reapply_newer_overrides(app_state).await;
    if outcome.cancelled {
        return JobOutcome {
            state: tuliprox_jobs::JobOutcomeState::Cancelled,
            error: outcome.error,
            result: None,
            no_retry: false,
        };
    }
    match outcome.state {
        PlaylistUpdateState::Success => JobOutcome::succeeded(),
        PlaylistUpdateState::Partial => JobOutcome::partial(outcome.error),
        PlaylistUpdateState::Failure => {
            JobOutcome::failed(outcome.error.unwrap_or_else(|| "The playlist update failed".to_string()))
        }
    }
}

/// Forwards lane changes to the event bus as `job.changed`, and the few that need a person's
/// attention as `job.alert`, which the notification channels can carry.
pub struct EventBusJobSink(pub Arc<crate::api::model::EventManager>);

impl tuliprox_jobs::JobEventSink for EventBusJobSink {
    fn job_changed(&self, event: shared::model::JobEventDto) {
        let alert = job_alert(&event, i64::try_from(shared::utils::current_time_secs()).unwrap_or(i64::MAX));
        self.0.send_event(shared::model::EventMessage::JobChanged(Arc::new(event)));
        if let Some(alert) = alert {
            self.0.send_event(shared::model::EventMessage::JobAlert(alert));
        }
    }
}

/// What a lane's change means to an operator, if it means anything.
///
/// A job's ordinary failure is not here: the feature that ran it reports that (`playlist.update`,
/// `library.scan.failed`, `scheduled_task.failed`). These are what only the queue knows: a job that
/// ran past its limit, one that waited too long, one that failed every attempt.
#[must_use]
pub fn job_alert(event: &shared::model::JobEventDto, now_secs: i64) -> Option<shared::model::JobAlertDto> {
    use shared::model::{JobAlertDto, JobAlertReason, JobChange, JobState};
    let job = &event.job;
    let since = |at_ms: Option<i64>| u64::try_from(now_secs - at_ms.unwrap_or(now_secs * 1000) / 1000).unwrap_or(0);
    let (reason, after_secs) = match event.change {
        JobChange::TimedOut => {
            (JobAlertReason::TimedOut, job.run_ms.map_or_else(|| since(job.started_at), |ms| ms / 1000))
        }
        JobChange::Delayed => {
            (JobAlertReason::WaitedTooLong, job.wait_ms.map_or_else(|| since(Some(job.queued_at)), |ms| ms / 1000))
        }
        JobChange::Finished if job.state == JobState::Failed && job.retries_exhausted => {
            (JobAlertReason::RetriesExhausted, 0)
        }
        _ => return None,
    };
    Some(JobAlertDto {
        reason,
        lane: job.lane.clone(),
        job_id: job.id.clone(),
        summary: job.summary.clone(),
        attempt: job.attempt,
        after_secs,
        error: job.error.clone(),
    })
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
    forced_targets: &Arc<ArcSwap<ProcessTargets>>,
) -> PlaylistUpdateQueue {
    start_playlist_update_lane_with_mode(app_config, event_manager, binding, forced_targets, false).await
}

/// Like [`start_playlist_update_lane`], keeping dispatch paused until `resume` is called.
pub async fn start_playlist_update_lane_paused(
    app_config: &Arc<crate::model::AppConfig>,
    event_manager: &Arc<crate::api::model::EventManager>,
    binding: &super::AppStateBinding,
    forced_targets: &Arc<ArcSwap<ProcessTargets>>,
) -> PlaylistUpdateQueue {
    start_playlist_update_lane_with_mode(app_config, event_manager, binding, forced_targets, true).await
}

async fn start_playlist_update_lane_with_mode(
    app_config: &Arc<crate::model::AppConfig>,
    event_manager: &Arc<crate::api::model::EventManager>,
    binding: &super::AppStateBinding,
    forced_targets: &Arc<ArcSwap<ProcessTargets>>,
    paused: bool,
) -> PlaylistUpdateQueue {
    let (settings, store) = {
        let config = app_config.config.load();
        (
            effective_lane_settings(&config, JOB_LANE_PLAYLIST_UPDATE, &config.jobs.playlist_update),
            Arc::new(tuliprox_jobs::FileJobStore::new(std::path::Path::new(&config.storage_dir).join("jobs"))),
        )
    };
    let executor = PlaylistUpdateExecutor::new(binding.clone(), Arc::clone(app_config), Arc::clone(forced_targets));
    let events = Arc::new(EventBusJobSink(Arc::clone(event_manager)));
    let lane = if paused {
        JobLane::start_paused(JOB_LANE_PLAYLIST_UPDATE, executor, settings, events, store).await
    } else {
        JobLane::start(JOB_LANE_PLAYLIST_UPDATE, executor, settings, events, store).await
    };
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

#[cfg(test)]
mod resolve_tests {
    use super::{resolve_schedule_targets, resolve_targets, PlaylistUpdateJob, ScheduleTargets};
    use crate::model::{ConfigSource, ConfigTarget, ProcessTargets, SourcesConfig};
    use shared::utils::Internable;
    use std::sync::Arc;

    fn sources(targets: &[(u16, &str)]) -> SourcesConfig {
        let target = |(id, name): &(u16, &str)| {
            Arc::new(ConfigTarget::from(&shared::model::ConfigTargetDto {
                id: *id,
                name: (*name).to_string(),
                ..Default::default()
            }))
        };
        SourcesConfig {
            sources: vec![ConfigSource { inputs: vec!["in".intern()], targets: targets.iter().map(target).collect() }],
            ..SourcesConfig::default()
        }
    }

    fn unforced() -> ProcessTargets {
        ProcessTargets { enabled: false, inputs: vec![], targets: vec![], target_names: vec![] }
    }

    #[test]
    fn a_schedule_naming_a_removed_target_fails_instead_of_updating_everything() {
        let after = sources(&[(2, "b")]);
        let names = vec!["a".to_string()];
        assert!(resolve_schedule_targets(&after, &unforced(), Some(&names)).is_err());
        let all = resolve_schedule_targets(&after, &unforced(), None).unwrap();
        assert!(!all.enabled, "a schedule without names still means every target");
    }

    #[test]
    fn a_pinned_job_keeps_its_ids_until_the_sources_change_then_resolves_by_name() {
        let before = sources(&[(1, "a"), (2, "b")]);
        let targets = before.validate_targets(Some(&vec!["a".to_string()])).unwrap();
        let job = PlaylistUpdateJob::new(Arc::new(targets)).resolved_against(&before);
        assert_eq!(resolve_targets(&before, &unforced(), &job).unwrap().targets, [1]);

        // A reload gives `a` a new id; the waiting job follows the name.
        let after = sources(&[(7, "a"), (2, "b")]);
        assert_eq!(resolve_targets(&after, &unforced(), &job).unwrap().targets, [7]);

        let mut action = job.clone();
        action.replace_target_contents = true;
        assert!(resolve_targets(&after, &unforced(), &action).is_err(), "a contents replacement pins its ids");

        let gone = sources(&[(2, "b")]);
        assert!(resolve_targets(&gone, &unforced(), &job).is_err());
    }

    #[test]
    fn a_schedule_is_narrowed_to_the_forced_targets() {
        let config = sources(&[(1, "a"), (2, "b")]);
        let forced = config.validate_targets(Some(&vec!["b".to_string()])).unwrap();
        let both = vec!["a".to_string(), "b".to_string()];
        let narrowed = resolve_schedule_targets(&config, &forced, Some(&both)).unwrap();
        assert_eq!(narrowed.targets, [2]);
        let _ = ScheduleTargets(None);
    }
}

#[cfg(test)]
mod alert_tests {
    use super::job_alert;
    use shared::model::{JobAlertReason, JobChange, JobEventDto, JobState};

    fn event(change: JobChange, state: JobState, attempt: u32) -> JobEventDto {
        let mut job = crate::api::model::sample_job_changed_event_job();
        job.state = state;
        job.attempt = attempt;
        job.queued_at = 1_000_000;
        job.started_at = Some(1_100_000);
        job.error = Some("boom".to_string());
        JobEventDto { change, job }
    }

    #[test]
    fn only_what_the_queue_alone_knows_is_an_alert() {
        let now = 1_700;
        let timed_out = job_alert(&event(JobChange::TimedOut, JobState::Running, 1), now).expect("alert");
        assert_eq!((timed_out.reason, timed_out.after_secs), (JobAlertReason::TimedOut, 600));
        let waited = job_alert(&event(JobChange::Delayed, JobState::Queued, 1), now).expect("alert");
        assert_eq!((waited.reason, waited.after_secs), (JobAlertReason::WaitedTooLong, 700));
        let mut last = event(JobChange::Finished, JobState::Failed, 3);
        last.job.retries_exhausted = true;
        let exhausted = job_alert(&last, now).expect("alert");
        assert_eq!(
            (exhausted.reason, exhausted.attempt, exhausted.error.as_deref()),
            (JobAlertReason::RetriesExhausted, 3, Some("boom"))
        );

        // An ordinary failure is reported by the feature that ran the job.
        assert!(job_alert(&event(JobChange::Finished, JobState::Failed, 1), now).is_none());
        assert!(job_alert(&event(JobChange::Finished, JobState::Succeeded, 3), now).is_none());
        assert!(job_alert(&event(JobChange::Started, JobState::Running, 1), now).is_none());
        assert!(job_alert(&event(JobChange::Retrying, JobState::Queued, 2), now).is_none());
    }

    #[test]
    fn a_retried_job_that_fails_without_using_up_its_retries_is_not_alerted() {
        // Failed on a later attempt for a reason retrying cannot fix (the server is stopping).
        assert!(job_alert(&event(JobChange::Finished, JobState::Failed, 2), 1_700).is_none());
    }

    #[test]
    fn a_job_stopped_for_running_too_long_is_alerted_once_not_again_when_it_ends() {
        let mut ended = event(JobChange::Finished, JobState::Failed, 2);
        ended.job.timed_out = true;
        assert!(job_alert(&ended, 1_700).is_none(), "the timeout already raised its alert");
    }

    #[test]
    fn job_alert_reports_monotonic_elapsed_time_even_when_wall_clock_moves_backward() {
        let mut timed_out = event(JobChange::TimedOut, JobState::Running, 1);
        timed_out.job.started_at = Some(2_000_000);
        timed_out.job.run_ms = Some(10_500);
        // Wall clock stepped backward from 2000s to 1500s; monotonic `run_ms` still reports 10s.
        let alert = job_alert(&timed_out, 1_500).expect("timeout alert");
        assert_eq!((alert.reason, alert.after_secs), (JobAlertReason::TimedOut, 10));

        let mut delayed = event(JobChange::Delayed, JobState::Queued, 1);
        delayed.job.queued_at = 2_000_000;
        delayed.job.wait_ms = Some(45_200);
        let wait_alert = job_alert(&delayed, 1_500).expect("delay alert");
        assert_eq!((wait_alert.reason, wait_alert.after_secs), (JobAlertReason::WaitedTooLong, 45));
    }
}

#[cfg(test)]
mod lane_tests;
