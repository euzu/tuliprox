use super::providers::{
    LibraryProvider, MediaServerProvider, MusicLibraryProvider, MusicRadioProvider, StalkerProvider, TvChannelProvider,
    XmltvEpgProvider,
};
use crate::{
    fetched_playlist::FetchedPlaylist,
    imdb::ImdbRatingRuntime,
    input_cache,
    metadata_sink::{MetadataUpdateSink, NoopMetadataSink},
    parser::xmltv::{flatten_tvguide, merge_epg_trees, EpgMergeAccumulator},
    playlist_watch::{assemble_watch_changes, diff_target_groups, process_group_watch},
    processor::{
        deduplicate::{group_duplicates, plugin_duplicate_groups},
        epg::{
            adopt_guide_live_epg_id_case, clear_invalid_live_epg_ids, enrich_playlist_programmes,
            inject_managed_epg_for_slice, process_playlist_epg, retain_epg_referenced_by_groups, EpgAssignOptions,
        },
        sort::sort_playlist,
        xtream_series::playlist_resolve_series,
        xtream_vod::playlist_resolve_vod,
        StalkerRefreshMode,
    },
};
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use log::{debug, error, info, log_enabled, warn, Level};
use path_clean::PathClean;
use shared::{
    defaults::{default_as_default, default_probe_delay_secs, default_probe_live_interval},
    error::{get_errors_notify_message, TuliproxError},
    foundation::{get_field_value, set_field_value, Filter, ValueAccessor, ValueProvider},
    model::{
        ClusterFlags, ConfigTargetOptions, CounterModifier, DeduplicateConfig, EventMessage, EventSink, FieldGet,
        FieldSet, HookCtx, InputRefreshOverride, InputRefreshPolicy, InputStats, InputType, InputUpdateAction,
        InputUpdateRequest, MappingStage, NoPlugins, PipelineStats, PlaylistEntry, PlaylistGroup, PlaylistItem,
        PlaylistItemType, PlaylistUpdateInputTelemetry, PlaylistUpdateProgressEvent, PlaylistUpdateRunId,
        PlaylistUpdateRunOrder, PlaylistUpdateScopeDto, PlaylistUpdateState, PlaylistUpdateSummary, PluginAbort,
        PluginGroupMerge, PluginHook, PluginHost, PluginKeepers, PluginRunReport, PluginSortKeys, SourceStats,
        StreamProperties, TargetStats, UUIDType, WatchContext, WatchDisabled, WatchDisabledReason, WatchUnmatched,
        XtreamCluster,
    },
    utils::{create_alias_uuid, interner_gc, Internable},
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    sync::{atomic::AtomicU64, Arc},
    time::{Duration, Instant},
};
use tokio::{
    sync::{watch, Mutex},
    task::JoinSet,
};
use tuliprox_core::{
    model::{
        is_valid, retain_filtered_playlist, AppConfig, ClusterForceUpdate, ClusterUpdateRejection, CompiledMapping,
        ConfigFavourites, ConfigInput, ConfigInputFlags, ConfigInputOptions, ConfigRename, ConfigTarget,
        CurationConfig, Epg, FilterOutcome, HttpClients, ImdbConfig, MappingProgram, ProcessTargets, ProviderIdType,
        ResolveReason, ReverseProxyDisabledHeaderConfig, TransformStage, UpdateGuard, UpdateTask,
    },
    scripting::MappingScriptContext,
    utils::{debug_if_enabled, log_memory_snapshot, release_free_heap, trace_if_enabled, StepMeasure},
};
use tuliprox_curation::{
    evaluate_curation, project_curation_categories, CurationEvaluation, CurationFailure, CurationRunOutcome,
    SelectorOutcome,
};
use tuliprox_repository::{
    persist_ordinary_playlist_views, persist_playlist_views_with_outputs, CategoryKey, FailoverGroupBatch,
    FailoverGroupMeta, MemoryPlaylistSource, PlaylistPublicationPlan, PlaylistSource, PlaylistStorageState,
    TargetPlaylistPersistOptions, TargetReplacementDeadline,
};
use tuliprox_session::ActiveProviderManager;

const PLAYLIST_UPDATE_MAX_DURATION_SECS: u64 = 3600;
const MAX_CONCURRENT_TARGET_FINALIZERS: usize = 2;
static NEXT_PLAYLIST_UPDATE_RUN_ORDER: AtomicU64 = AtomicU64::new(1);

/// Allocates the order at which a run entered the serial execution boundary.
#[must_use]
pub fn next_playlist_update_run_order() -> PlaylistUpdateRunOrder {
    PlaylistUpdateRunOrder::from(NEXT_PLAYLIST_UPDATE_RUN_ORDER.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
}

mod analytics;
mod fetch_outcome;
mod ingest;
mod input_status;
mod m3u_quality;
mod manual_update;
use manual_update::LibraryUpdateMode;
pub(crate) mod overrides;
mod plugin_epg;
mod plugin_output;
mod resources;
mod target;
mod transform;

pub use self::{analytics::*, ingest::*, overrides::*, resources::*, target::*, transform::*};

/// Work the composition root runs once the playlist lock is held, before the
/// update proper starts.
///
/// This was an `Option<Arc<AppState>>` used for exactly one call. Passing the
/// call instead of the state keeps `processing` from naming the server state.
///
/// It was then an
/// `Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>`:
/// two layers of erasure and a heap allocation for a future that is awaited
/// exactly once per update, and every call site had to spell out both
/// coercions. As a trait it is one type parameter, monomorphised, with the
/// future returned by value.
pub trait UpdateBootstrap: Send + Sync + 'static {
    fn run(&self) -> impl Future<Output = ()> + Send;
}

impl<F, Fut> UpdateBootstrap for F
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send,
{
    fn run(&self) -> impl Future<Output = ()> + Send { self() }
}

/// The bootstrap type parameter of a run that has no bootstrap.
///
/// A function pointer rather than a unit struct: it satisfies the blanket
/// `Fn` impl above, so no second impl - and no coherence problem - is needed.
/// A value of this type is never constructed; the field is always `None`.
pub type NoBootstrap = fn() -> std::future::Ready<()>;

#[derive(Clone)]
struct ScopedUpdateEvents<E> {
    sink: E,
    revision: Option<String>,
}

impl<E: EventSink> EventSink for ScopedUpdateEvents<E> {
    fn emit(&self, mut event: EventMessage) {
        match &mut event {
            EventMessage::PlaylistUpdateProgress(progress) if progress.input_id.is_some() => {
                progress.scope_revision.clone_from(&self.revision);
            }
            EventMessage::PlaylistUpdate(summary) => summary.scope_revision.clone_from(&self.revision),
            _ => {}
        }
        self.sink.emit(event);
    }

    fn observe_provider_account(
        &self,
        name: Arc<str>,
        identity: shared::model::ProviderAccountIdentity,
        status: Option<shared::model::ProxyUserStatus>,
        exp_date: Option<i64>,
    ) {
        self.sink.observe_provider_account(name, identity, status, exp_date);
    }
}

/// Everything one playlist update run needs.
///
/// `exec_processing` took twelve positional arguments, seven of them
/// `Option<_>`, so a call site was a wall of `None`s and `Some(..)`s in which
/// the reader had to count commas to work out which knob was being set - and
/// the compiler could not catch two same-typed arguments swapped.
///
/// Four of the twelve are always present, so they are constructor arguments.
/// The rest are optional in fact as well as in type, and a call site names the
/// ones it actually sets.
pub struct ProcessingRun<
    E: EventSink + Clone + 'static,
    B: UpdateBootstrap = NoBootstrap,
    M: MetadataUpdateSink = NoopMetadataSink,
    P: PluginHost = NoPlugins,
> {
    client: reqwest::Client,
    http_clients: Option<Arc<HttpClients>>,
    run_id: PlaylistUpdateRunId,
    app_config: Arc<AppConfig>,
    targets: Arc<ProcessTargets>,
    events: E,
    bootstrap: Option<B>,
    playlist_state: Option<Arc<PlaylistStorageState>>,
    update_guard: Option<UpdateGuard>,
    disabled_headers: Option<ReverseProxyDisabledHeaderConfig>,
    provider_manager: Option<Arc<ActiveProviderManager>>,
    metadata_manager: Option<Arc<M>>,
    pre_processed_inputs: Option<HashSet<Arc<str>>>,
    epg_refresh: Option<EpgRefresh>,
    acquired_permit: Option<tuliprox_core::model::UpdateGuardPermit>,
    input_refresh: Option<InputRefreshOverride>,
    library_update_mode: LibraryUpdateMode,
    maintenance: Option<Arc<dyn tuliprox_core::model::MaintenanceGate>>,
    plugins: P,
    override_status: Option<Arc<tuliprox_repository::OverrideStatusStore>>,
    expected_scope: Option<PlaylistUpdateScopeDto>,
    replace_target_contents: bool,
    cancellation: Option<tokio_util::sync::CancellationToken>,
    /// The sources the run reads; `None` reads the current ones when it starts.
    sources: Option<Arc<tuliprox_core::model::SourcesConfig>>,
}

/// How a playlist update run ended, for the caller that queued it.
///
/// The same outcome also goes out as the run's `PlaylistUpdate` event; this is
/// the copy for the job queue, which records it against the job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistRunOutcome {
    pub state: PlaylistUpdateState,
    pub error: Option<String>,
    /// The run was stopped through [`ProcessingRun::with_cancellation`].
    pub cancelled: bool,
}

impl PlaylistRunOutcome {
    fn of(summary: &PlaylistUpdateSummary) -> Self {
        Self { state: summary.state, error: summary.error.clone(), cancelled: false }
    }
}

/// Publishes the summary of a run that was cancelled before it processed anything.
fn conclude_cancelled<E: EventSink>(
    events: &E,
    run_id: PlaylistUpdateRunId,
    execution_order: PlaylistUpdateRunOrder,
) -> PlaylistRunOutcome {
    let mut summary = PlaylistUpdateSummary::for_run(run_id, execution_order, PlaylistUpdateState::Failure);
    summary.error = Some("Playlist update cancelled".to_string());
    let mut outcome = conclude(events, summary);
    outcome.cancelled = true;
    outcome
}

/// Publishes a run's terminal summary and returns it as the run's outcome.
fn conclude<E: EventSink>(events: &E, summary: PlaylistUpdateSummary) -> PlaylistRunOutcome {
    let outcome = PlaylistRunOutcome::of(&summary);
    events.emit(EventMessage::PlaylistUpdate(summary));
    outcome
}

impl<E: EventSink + Clone + 'static> ProcessingRun<E, NoBootstrap, NoopMetadataSink> {
    pub fn new(client: reqwest::Client, app_config: Arc<AppConfig>, targets: Arc<ProcessTargets>, events: E) -> Self {
        Self::for_run(PlaylistUpdateRunId::generate(), client, app_config, targets, events)
    }

    /// Creates a run for an identity already allocated by an accepted queue request.
    #[must_use]
    pub fn for_run(
        run_id: PlaylistUpdateRunId,
        client: reqwest::Client,
        app_config: Arc<AppConfig>,
        targets: Arc<ProcessTargets>,
        events: E,
    ) -> Self {
        Self {
            client,
            http_clients: None,
            run_id,
            app_config,
            targets,
            events,
            bootstrap: None,
            playlist_state: None,
            update_guard: None,
            disabled_headers: None,
            provider_manager: None,
            metadata_manager: None,
            pre_processed_inputs: None,
            epg_refresh: None,
            acquired_permit: None,
            input_refresh: None,
            library_update_mode: LibraryUpdateMode::ExistingCatalog,
            maintenance: None,
            plugins: NoPlugins,
            override_status: None,
            expected_scope: None,
            replace_target_contents: false,
            cancellation: None,
            sources: None,
        }
    }
}

impl<E: EventSink + Clone + 'static, B: UpdateBootstrap, M: MetadataUpdateSink, P: PluginHost>
    ProcessingRun<E, B, M, P>
{
    /// Work the composition root runs once the lock is held, before the update
    /// proper starts.
    ///
    /// Changes the run's bootstrap type, so it rebuilds rather than mutates.
    #[must_use]
    pub fn with_bootstrap<B2: UpdateBootstrap>(self, bootstrap: B2) -> ProcessingRun<E, B2, M, P> {
        ProcessingRun {
            client: self.client,
            http_clients: self.http_clients,
            run_id: self.run_id,
            app_config: self.app_config,
            targets: self.targets,
            events: self.events,
            bootstrap: Some(bootstrap),
            playlist_state: self.playlist_state,
            update_guard: self.update_guard,
            disabled_headers: self.disabled_headers,
            provider_manager: self.provider_manager,
            metadata_manager: self.metadata_manager,
            pre_processed_inputs: self.pre_processed_inputs,
            epg_refresh: self.epg_refresh,
            acquired_permit: self.acquired_permit,
            input_refresh: self.input_refresh,
            library_update_mode: self.library_update_mode,
            maintenance: self.maintenance,
            plugins: self.plugins,
            override_status: self.override_status,
            expected_scope: self.expected_scope,
            replace_target_contents: self.replace_target_contents,
            cancellation: self.cancellation,
            sources: self.sources,
        }
    }

    #[must_use]
    pub fn with_override_status(
        mut self,
        status: impl Into<Option<Arc<tuliprox_repository::OverrideStatusStore>>>,
    ) -> Self {
        self.override_status = status.into();
        self
    }

    #[must_use]
    pub fn with_playlist_state(mut self, state: impl Into<Option<Arc<PlaylistStorageState>>>) -> Self {
        self.playlist_state = state.into();
        self
    }

    /// The lock this run acquires. Ignored when an already-acquired permit is
    /// supplied via [`Self::with_acquired_permit`].
    #[must_use]
    pub fn with_update_guard(mut self, guard: impl Into<Option<UpdateGuard>>) -> Self {
        self.update_guard = guard.into();
        self
    }

    #[must_use]
    pub fn with_disabled_headers(mut self, headers: impl Into<Option<ReverseProxyDisabledHeaderConfig>>) -> Self {
        self.disabled_headers = headers.into();
        self
    }

    #[must_use]
    pub fn with_provider_manager(mut self, manager: impl Into<Option<Arc<ActiveProviderManager>>>) -> Self {
        self.provider_manager = manager.into();
        self
    }

    /// The background metadata worker.
    ///
    /// Changes the run's sink type, so it rebuilds rather than mutates.
    #[must_use]
    pub fn with_metadata_manager<M2: MetadataUpdateSink>(self, manager: Arc<M2>) -> ProcessingRun<E, B, M2, P> {
        ProcessingRun {
            client: self.client,
            http_clients: self.http_clients,
            run_id: self.run_id,
            app_config: self.app_config,
            targets: self.targets,
            events: self.events,
            bootstrap: self.bootstrap,
            playlist_state: self.playlist_state,
            update_guard: self.update_guard,
            disabled_headers: self.disabled_headers,
            provider_manager: self.provider_manager,
            metadata_manager: Some(manager),
            pre_processed_inputs: self.pre_processed_inputs,
            epg_refresh: self.epg_refresh,
            acquired_permit: self.acquired_permit,
            input_refresh: self.input_refresh,
            library_update_mode: self.library_update_mode,
            maintenance: self.maintenance,
            plugins: self.plugins,
            override_status: self.override_status,
            expected_scope: self.expected_scope,
            replace_target_contents: self.replace_target_contents,
            cancellation: self.cancellation,
            sources: self.sources,
        }
    }

    /// The plugin host whose hooks this run awaits.
    ///
    /// Changes the run's host type, so it rebuilds rather than mutates.
    #[must_use]
    pub fn with_plugins<P2: PluginHost>(self, plugins: P2) -> ProcessingRun<E, B, M, P2> {
        ProcessingRun {
            client: self.client,
            http_clients: self.http_clients,
            run_id: self.run_id,
            app_config: self.app_config,
            targets: self.targets,
            events: self.events,
            bootstrap: self.bootstrap,
            playlist_state: self.playlist_state,
            update_guard: self.update_guard,
            disabled_headers: self.disabled_headers,
            provider_manager: self.provider_manager,
            metadata_manager: self.metadata_manager,
            pre_processed_inputs: self.pre_processed_inputs,
            epg_refresh: self.epg_refresh,
            acquired_permit: self.acquired_permit,
            input_refresh: self.input_refresh,
            library_update_mode: self.library_update_mode,
            maintenance: self.maintenance,
            plugins,
            override_status: self.override_status,
            expected_scope: self.expected_scope,
            replace_target_contents: self.replace_target_contents,
            cancellation: self.cancellation,
            sources: self.sources,
        }
    }

    // Always built with the default hasher here; generalising would buy nothing.
    #[allow(clippy::implicit_hasher)]
    #[must_use]
    pub fn with_pre_processed_inputs(mut self, inputs: impl Into<Option<HashSet<Arc<str>>>>) -> Self {
        self.pre_processed_inputs = inputs.into();
        self
    }

    /// Makes the run download these EPG sources. The caller names the inputs to read from disk
    /// with [`Self::with_pre_processed_inputs`].
    #[must_use]
    pub fn with_epg_refresh(mut self, epg_refresh: impl Into<Option<EpgRefresh>>) -> Self {
        self.epg_refresh = epg_refresh.into();
        self
    }

    /// A playlist lock the caller already holds. Takes precedence over
    /// [`Self::with_update_guard`], which would otherwise acquire a second one.
    #[must_use]
    pub fn with_acquired_permit(mut self, permit: impl Into<Option<tuliprox_core::model::UpdateGuardPermit>>) -> Self {
        self.acquired_permit = permit.into();
        self
    }

    /// Carries a validated card action through the existing serial run.
    #[must_use]
    pub fn with_manual_input_update(mut self, request: Option<InputUpdateRequest>) -> Self {
        if let Some(request) = request {
            match request.action {
                InputUpdateAction::Provider(policy) => {
                    self.input_refresh = Some(InputRefreshOverride { input_id: request.input_id, policy });
                }
                InputUpdateAction::Rescan => {
                    self.library_update_mode = LibraryUpdateMode::Rescan { input_id: request.input_id };
                    self.input_refresh = None;
                }
                InputUpdateAction::Rebuild => {
                    // Target rebuild: no library scan. The selected input
                    // reuses a valid cache; other enabled inputs use NORMAL
                    // acquisition and fetch only when their cache is invalid.
                    self.library_update_mode = LibraryUpdateMode::ExistingCatalog;
                    self.input_refresh = None;
                }
            }
        }
        self
    }

    /// Inputs taken out of service; their provider is not contacted during this run.
    #[must_use]
    pub fn with_maintenance<G: tuliprox_core::model::MaintenanceGate + 'static>(mut self, gate: Arc<G>) -> Self {
        self.maintenance = Some(gate);
        self
    }

    /// Applies one manual policy override without changing the input configuration.
    #[must_use]
    pub fn with_input_refresh(mut self, input_refresh: impl Into<Option<InputRefreshOverride>>) -> Self {
        self.input_refresh = input_refresh.into();
        self
    }

    /// Supplies per-proxy HTTP client sets for input-scoped playlist and metadata traffic.
    #[must_use]
    pub fn with_http_clients(mut self, http_clients: impl Into<Option<Arc<HttpClients>>>) -> Self {
        self.http_clients = http_clients.into();
        self
    }

    #[must_use]
    pub fn with_replace_target_contents(mut self, replace: bool) -> Self {
        self.replace_target_contents = replace;
        self
    }

    #[must_use]
    pub fn with_expected_scope(mut self, expected_scope: Option<PlaylistUpdateScopeDto>) -> Self {
        self.expected_scope = expected_scope;
        self
    }

    /// Stops the run when `token` is cancelled, the same way the run deadline
    /// does: work still preparing is abandoned, publications already writing
    /// finish, and the run reports what was published by then.
    #[must_use]
    pub fn with_cancellation(mut self, token: impl Into<Option<tokio_util::sync::CancellationToken>>) -> Self {
        self.cancellation = token.into();
        self
    }

    /// Reads exactly these sources instead of the ones current when the run
    /// starts: the snapshot a scheduler reserved the run's resources against,
    /// so a reload in between cannot make the run touch inputs it did not reserve.
    #[must_use]
    pub fn with_sources(mut self, sources: impl Into<Option<Arc<tuliprox_core::model::SourcesConfig>>>) -> Self {
        self.sources = sources.into();
        self
    }
}

#[allow(clippy::too_many_lines)]
pub async fn exec_processing<
    E: EventSink + Clone + 'static,
    B: UpdateBootstrap,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    run: ProcessingRun<E, B, M, P>,
) -> PlaylistRunOutcome {
    let ProcessingRun {
        client,
        http_clients,
        run_id,
        app_config,
        targets,
        events,
        bootstrap,
        playlist_state,
        update_guard,
        disabled_headers,
        provider_manager,
        metadata_manager,
        pre_processed_inputs,
        epg_refresh,
        acquired_permit,
        input_refresh,
        library_update_mode,
        maintenance,
        plugins,
        override_status,
        expected_scope,
        replace_target_contents,
        cancellation,
        sources: pinned_sources,
    } = run;
    let mut events =
        ScopedUpdateEvents { sink: events, revision: expected_scope.as_ref().map(PlaylistUpdateScopeDto::revision) };

    let max_update_duration = Duration::from_secs(PLAYLIST_UPDATE_MAX_DURATION_SECS);
    let playlist_guard = if let Some(permit) = acquired_permit {
        Some(permit)
    } else if let Some(guard) = &update_guard {
        if let Some(permit) = guard.acquire_playlist_lock().await {
            Some(permit)
        } else {
            warn!("Playlist update lock is closed; update skipped.");
            let execution_order = next_playlist_update_run_order();
            return conclude(
                &events,
                PlaylistUpdateSummary::for_run(run_id, execution_order, shared::model::PlaylistUpdateState::Failure),
            );
        }
    } else {
        None
    };
    let execution_order = next_playlist_update_run_order();

    // Cancellation is observed from here on: during the setup waits below and,
    // once processing starts, through the publication deadline.
    let cancelled = || {
        let token = cancellation.clone();
        async move {
            match token {
                Some(token) => token.cancelled_owned().await,
                None => std::future::pending().await,
            }
        }
    };

    if playlist_guard.is_some() {
        if let Some(bootstrap) = bootstrap.as_ref() {
            let bootstrapped = tokio::select! {
                result = tokio::time::timeout(max_update_duration, bootstrap.run()) => Some(result),
                () = cancelled() => None,
            };
            match bootstrapped {
                None => return conclude_cancelled(&events, run_id, execution_order),
                Some(Err(_)) => {
                    error!(
                        "Playlist update bootstrap timed out after {PLAYLIST_UPDATE_MAX_DURATION_SECS} secs while holding playlist lock",
                    );
                    return conclude(
                        &events,
                        PlaylistUpdateSummary::for_run(
                            run_id,
                            execution_order,
                            shared::model::PlaylistUpdateState::Failure,
                        ),
                    );
                }
                Some(Ok(())) => {}
            }
        }
    }

    // Pause background metadata/probe tasks for the full update lifecycle.
    let _background_pause_guard = if let Some(manager) = metadata_manager.as_ref() {
        tokio::select! {
            guard = manager.acquire_update_pause_guard() => Some(guard),
            () = cancelled() => return conclude_cancelled(&events, run_id, execution_order),
        }
    } else {
        None
    };

    let sources = pinned_sources.unwrap_or_else(|| app_config.sources.load_full());
    let scope = sources.playlist_update_scope();
    if expected_scope.is_some_and(|expected| scope != expected) {
        let reason = "Playlist update scope changed while the request was queued";
        warn!("{reason}; update skipped");
        let mut summary =
            PlaylistUpdateSummary::for_run(run_id, execution_order, shared::model::PlaylistUpdateState::Failure);
        summary.error = Some(reason.to_string());
        return conclude(&events, summary);
    }
    events.revision = Some(scope.revision());
    // Progress and writes share the source snapshot for the life of the run.
    let mut config = (*app_config).clone();
    config.sources = Arc::new(arc_swap::ArcSwap::from(sources));
    let app_config = Arc::new(config);

    info!("🌷 Update process started.");

    log_memory_snapshot("exec_processing start");

    let deadline = tokio::time::Instant::now() + max_update_duration;
    let publication_deadline = Arc::new(TargetReplacementDeadline::new(deadline));

    // One ratings runtime for the whole run: a dataset replaced while the run is
    // active must not mix two tables across targets. The table itself is opened
    // lazily, the first time a target actually has an item to rate, and dropped
    // with the run, so a live-only run never touches it.
    let imdb_config =
        app_config.config.load().metadata_update.as_ref().map_or_else(ImdbConfig::default, |m| m.imdb.clone());
    let imdb = ImdbRatingRuntime::for_run(app_config.clone(), imdb_config);

    // Initialize Context
    let ctx = PlaylistProcessingContext {
        client,
        http_clients,
        run_id: run_id.clone(),
        execution_order,
        config: app_config.clone(),
        user_targets: targets.clone(),
        events: events.clone(),
        playlist_state: playlist_state.clone(),
        processed_inputs: Arc::default(),
        input_completions: Arc::new(Mutex::new(HashMap::new())),
        epg_downloads: Arc::default(),
        disabled_headers,
        provider_manager,
        metadata_manager,
        pre_processed_inputs: pre_processed_inputs.map(Arc::new),
        epg_refresh: epg_refresh.map(Arc::new),
        stalker_refresh_mode: if app_config.config.load().process_parallel {
            StalkerRefreshMode::Parallel
        } else if update_guard.is_some() {
            StalkerRefreshMode::ServerSlice
        } else {
            StalkerRefreshMode::Complete
        },
        partial_refresh: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        had_quality_rejections: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        replace_target_contents,
        publication_deadline: Some(publication_deadline.clone()),
        input_refresh,
        library_update_mode,
        maintenance,
        plugins,
        override_status,
        imdb,
    };

    let start_time = Instant::now();
    let operation =
        std::panic::AssertUnwindSafe(manual_update::process_manual_update(&ctx, update_guard.as_ref())).catch_unwind();
    let stop = cancelled();
    let process_result = publication_deadline.run_until(operation, stop).await;
    if replace_target_contents && process_result.is_ok() {
        target::report_target_replacement_details(&ctx, None);
    }
    let (stats, errors) = match process_result {
        Ok(Ok((stats, errors))) => (stats, errors),
        Ok(Err(_)) => {
            error!("Playlist processing panicked");
            let mut summary =
                PlaylistUpdateSummary::for_run(run_id, execution_order, shared::model::PlaylistUpdateState::Failure);
            summary.error = Some("Playlist processing panicked".to_string());
            return conclude(&events, summary);
        }
        Err(tuliprox_repository::Interrupted { published: published_targets, stopped }) => {
            let reason = if stopped {
                "Playlist update cancelled".to_string()
            } else {
                format!("Playlist processing timed out after {PLAYLIST_UPDATE_MAX_DURATION_SECS} secs")
            };
            if stopped {
                warn!("{reason}; {} target(s) were already published", published_targets.len());
            } else {
                error!("{reason} while holding playlist lock");
            }
            let state =
                if published_targets.is_empty() { PlaylistUpdateState::Failure } else { PlaylistUpdateState::Partial };
            let mut summary = PlaylistUpdateSummary::for_run(run_id, execution_order, state);
            if replace_target_contents {
                target::report_target_replacement_details(&ctx, Some((&published_targets, &reason)));
                summary.stats = published_targets_by_source(&app_config, &published_targets);
            }
            if replace_target_contents || stopped {
                summary.error = Some(reason);
            }
            drop(playlist_guard);
            let mut outcome = conclude(&events, summary);
            outcome.cancelled = stopped;
            return outcome;
        }
    };
    log_memory_snapshot("exec_processing after_process_sources");

    // Keep the update lock only for the critical processing section.
    drop(playlist_guard);
    debug!("Released playlist update lock; dispatching notifications and events");

    // log errors
    for err in &errors {
        error!("{}", err.message());
    }

    if !stats.is_empty() {
        if let Ok(stats_msg) = serde_json::to_string(&stats) {
            info!("stats: {stats_msg}");
        }
    }

    // One event for the whole run, carrying both the outcome and what it
    // did. These used to be two independent messages - the statistics went
    // straight to the notification layer, the outcome went to the bus - and
    // because both resolve to `playlist.update.completed`, a successful
    // refresh notified twice. Subscribers now get one event with everything,
    // and the bridge renders the single message from it.
    let error = get_errors_notify_message!(errors, 255);
    let outcome = PlaylistRunSignals {
        has_error: error.is_some(),
        has_pending_stalker_refresh: ctx.partial_refresh.load(std::sync::atomic::Ordering::Acquire),
        has_quality_rejections: ctx.had_quality_rejections.load(std::sync::atomic::Ordering::Acquire),
    }
    .state();
    let outcome = if replace_target_contents
        && outcome == PlaylistUpdateState::Failure
        && stats.iter().flat_map(|source| &source.targets).any(|target| target.success)
    {
        PlaylistUpdateState::Partial
    } else {
        outcome
    };
    let outcome = conclude(
        &events,
        PlaylistUpdateSummary {
            run_id: Some(run_id.clone()),
            execution_order: Some(execution_order),
            scope_revision: None,
            state: outcome,
            stats,
            error,
        },
    );

    queue_container_extension_sampling(&ctx).await;

    let elapsed = start_time.elapsed().as_secs();
    let update_finished_message = format!("🌷 Update process finished! Took {elapsed} secs.");

    events.emit(EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::for_run_global(
        run_id,
        execution_order,
        "Playlist Update",
        update_finished_message.clone(),
    )));
    // Updates can run in parallel; sweep the interner only when this run is the
    // last one out, and hold the exclusive permit for the whole sweep so no
    // update starts in the middle of it. Without a guard (CLI) there is no one
    // to exclude.
    let sweep = match update_guard.as_ref() {
        None => Some(None),
        Some(guard) => guard.try_playlist().map(Some),
    };
    if let Some(_sweep_permit) = sweep {
        log_memory_snapshot("exec_processing before_interner_gc");
        debug!("StringInterner GC removed {} strings", interner_gc());
        log_memory_snapshot("exec_processing after_interner_gc");
        release_free_heap();
    }

    info!("{update_finished_message}");
    outcome
}

/// Hands every input that opted into container-extension sampling to the background worker.
///
/// Only an input this run acquired and left usable has a catalog to sample, so a failed input and an
/// input the run never touched are skipped; an input in maintenance is refused by the run itself.
async fn queue_container_extension_sampling<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
) {
    let Some(manager) = ctx.metadata_manager.as_ref() else {
        return;
    };
    let sources = ctx.config.sources.load();
    let candidates: Vec<Arc<str>> = sources
        .inputs
        .iter()
        .filter(|input| input.input_type.is_stalker() && input.container_extension_sampling().is_some())
        .map(|input| Arc::clone(&input.name))
        .collect();
    drop(sources);
    for input_name in candidates {
        if ctx.is_input_sampling_eligible(&input_name).await {
            Arc::clone(manager).queue_container_extension_sampling(input_name);
        }
    }
}

fn published_targets_by_source(config: &AppConfig, published: &[String]) -> Vec<SourceStats> {
    config
        .sources
        .load()
        .sources
        .iter()
        .filter_map(|source| {
            let targets: Vec<_> = source
                .targets
                .iter()
                .filter(|target| published.contains(&target.name))
                .map(|target| TargetStats::success(&target.name))
                .collect();
            (!targets.is_empty()).then_some(SourceStats { inputs: Vec::new(), targets })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct PlaylistRunSignals {
    pub(crate) has_error: bool,
    pub(crate) has_pending_stalker_refresh: bool,
    pub(crate) has_quality_rejections: bool,
}

impl PlaylistRunSignals {
    pub(crate) const fn state(self) -> PlaylistUpdateState {
        if self.has_error {
            PlaylistUpdateState::Failure
        } else if self.has_pending_stalker_refresh || self.has_quality_rejections {
            PlaylistUpdateState::Partial
        } else {
            PlaylistUpdateState::Success
        }
    }
}

#[cfg(test)]
mod tests;
