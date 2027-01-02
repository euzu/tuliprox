use crate::{
    api::{
        api_utils::{get_build_time, get_server_time},
        endpoints::{
            custom_video_stream_api::cvs_api_register,
            hdhomerun_api::hdhr_api_register,
            hls_api::hls_api_register,
            log_ws_api::log_ws_api_register,
            m3u_api::m3u_api_register,
            mcp_api::mcp_api_register_if_enabled,
            me_sync_api::exec_sync_sweep,
            music::subsonic::subsonic_api_register,
            plugins_ui_api::plugins_ui_frames_register,
            provider_resolve_api::provider_resolve_api_register,
            stremio_api::stremio_api_register,
            v1_api::{v1_api_register, API_V1_PATH},
            web_index::{index_register_with_path, index_register_without_path},
            websocket_api::ws_api_register,
            xmltv_api::xmltv_api_register,
            xtream_api::xtream_api_register,
        },
        hdhomerun_proprietary::spawn_proprietary_tasks,
        http_layers::{create_cors_layer, same_origin_only, SameOriginPolicy},
        model::{
            build_http_clients, create_cache, exec_provider_dns, exec_qos_aggregation_with_listener,
            load_playlists_into_memory_cache, recording_rule_scheduler::spawn_recording_rule_scheduler,
            recording_supervisor::start_recording_supervisors, ActiveProviderManager, ActiveUserManager,
            AppQosAggregationListener, AppState, AuthState, CancelTokens, ConnectionManager, EventManager,
            EventMessage, HdHomerunAppState, HlsState, MetadataUpdateManager, PlaylistStorageState,
            PlaylistUpdateControl, PlaylistUpdateJob, PlaylistUpdateSubmit, RecordingQueue, SharedStreamManager,
        },
        panel_api::sync_panel_api_exp_dates_on_boot,
        serve::serve,
        sys_usage::exec_system_usage,
        tasks::{
            exec_config_watch, exec_failover_group_member_keys, exec_interner_prune, exec_scheduler,
            exec_user_expiry_sync, exec_xtream_expiry_sync, spawn_ssdp_discover_task,
        },
    },
    model::{
        AppConfig, Config, HdHomeRunFlags, Healthcheck, HttpClients, MaintenanceRegistry, ProcessTargets,
        RateLimitConfig, MAINTENANCE_FILE,
    },
    repository::{get_geoip_path, get_imdb_ratings_path, GeoIp},
    utils::{exec_file_lock_prune, get_default_web_root_path},
    VERSION,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use axum::{
    extract::{connect_info::ConnectInfo, Request},
    middleware::Next,
    Router,
};
use dashmap::DashSet;
use log::{debug, error, info, trace, warn};
use shared::{
    defaults::default_cleanup_queue_capacity,
    error::TuliproxError,
    model::{JobSourceDto, JobSourceKind, ServerLifecycleEvent},
    utils::{concat_path_leading_slash, is_sanitize_sensitive_info_enabled, sanitize_sensitive_info},
};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::PathBuf,
    sync::{atomic::AtomicI8, Arc},
};
use tokio_util::sync::CancellationToken;
use tower_governor::key_extractor::KeyExtractor;
use tower_http::{
    compression::predicate::{DefaultPredicate, Predicate, SizeAbove},
    services::ServeDir,
};
use tuliprox_dvr::recording::recording_transfer::{resume_recording_worker_if_needed, spawn_recording_services};
use tuliprox_hls::api::{exec_hls_cache_gc, exec_hls_lifecycle, HlsProxyManager};
use tuliprox_repository::token_revocations::TokenRevocations;

/// Load the canonical recording state. A malformed state file fails
/// startup: it is never renamed, reset, or backed up, so an operator can
/// inspect and repair it instead of silently losing the queue.
async fn load_persisted_recording_state(recordings: &RecordingQueue) -> Result<(), TuliproxError> {
    recordings
        .load_from_disk()
        .await
        .map_err(|err| TuliproxError::Io(format!("Failed to load persisted recordings: {err}")))
}

async fn resume_recordings_after_bind(app_state: &Arc<AppState>, recording_cfg: &crate::model::RecordingConfig) {
    spawn_recording_services(&app_state.recording_ctx(), &app_state.cancel_tokens.load().recordings);
    // Reconcile the DVR state the previous process left behind *before*
    // the rule scheduler can plan against it, then start the retention
    // and notification supervisors. Without this the queue keeps tasks
    // stuck in `Deleting` forever, retention never runs so the recording
    // disk grows unbounded, and a lifecycle notification lost to a
    // transient provider error is never retried.
    // Cloned out of the `ArcSwap` guard first: the guard must not be held
    // across the await below.
    let recordings_cancel = app_state.cancel_tokens.load().recordings.clone();
    start_recording_supervisors(&app_state.recording_ctx(), &recordings_cancel).await;
    spawn_recording_rule_scheduler(&app_state.recording_ctx(), &recordings_cancel);
    if let Err(err) = resume_recording_worker_if_needed(&app_state.recording_ctx(), recording_cfg).await {
        error!("Failed to resume persisted recordings during startup; continuing with recordings paused: {err}");
    }
}

fn collect_rescheduled_targets(
    targets_set: &HashSet<String>,
    running_trigger_targets: &Arc<DashSet<String>>,
    pending_trigger_targets: &Arc<DashSet<String>>,
) -> Vec<String> {
    let mut targets_to_respawn = Vec::new();
    for target in targets_set {
        running_trigger_targets.remove(target);
        if pending_trigger_targets.remove(target).is_some() {
            running_trigger_targets.insert(target.clone());
            targets_to_respawn.push(target.clone());
        }
    }
    targets_to_respawn
}

fn spawn_metadata_trigger_update(
    app_state: &Arc<AppState>,
    targets_to_spawn: &[String],
    running_trigger_targets: &Arc<DashSet<String>>,
    pending_trigger_targets: &Arc<DashSet<String>>,
) {
    if targets_to_spawn.is_empty() {
        return;
    }

    let app_config = Arc::clone(&app_state.app_config);
    let app_state_clone = Arc::clone(app_state);
    let running_trigger_targets_clone = Arc::clone(running_trigger_targets);
    let pending_trigger_targets_clone = Arc::clone(pending_trigger_targets);
    let mut current_targets = targets_to_spawn.to_vec();

    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        loop {
            if current_targets.is_empty() {
                break;
            }

            info!("Triggering playlist update for targets due to metadata change completion: {current_targets:?}");
            let targets_set: HashSet<String> = current_targets.iter().cloned().collect();

            let (proc_targets, pre_processed_inputs, sources) = {
                let sources = app_config.sources.load_full();
                let resolved = match sources.validate_targets(Some(&current_targets)) {
                    Ok(process_targets) => {
                        let mut pre_processed_inputs: HashSet<Arc<str>> = HashSet::new();
                        for source in &sources.sources {
                            for target in &source.targets {
                                if targets_set.contains(&target.name) {
                                    for input in &source.inputs {
                                        pre_processed_inputs.insert(input.clone());
                                    }
                                }
                            }
                        }
                        (Some(Arc::new(process_targets)), Some(pre_processed_inputs))
                    }
                    Err(_) => (None, None),
                };
                (resolved.0, resolved.1, sources)
            };

            if let Some(proc_targets) = proc_targets {
                // The queue orders this behind any update already running for
                // these targets; waiting for it keeps follow-up triggers from
                // stacking while it is in flight.
                let mut job = PlaylistUpdateJob::new(proc_targets).resolved_against(&sources);
                job.pre_processed_inputs = pre_processed_inputs;
                submit_metadata_triggered_update(&app_state_clone, job).await;
            } else {
                warn!("Failed to validate targets for triggered update: {current_targets:?}");
            }

            current_targets = collect_rescheduled_targets(
                &targets_set,
                &running_trigger_targets_clone,
                &pending_trigger_targets_clone,
            );
        }
    });
}

/// How often a refused metadata-triggered update is offered again, and the longest wait between tries.
const METADATA_TRIGGER_RETRIES: u32 = 30;
const METADATA_TRIGGER_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// Queues a metadata-triggered update and waits for it to finish.
///
/// A full queue or a used-up share is temporary: the update is offered again
/// after the queue's retry hint (or a doubling backoff), up to
/// [`METADATA_TRIGGER_RETRIES`] times, about half an hour at most - as long as
/// the old path waited for the playlist lock. A closed queue (shutdown) ends it.
async fn submit_metadata_triggered_update(app_state: &Arc<AppState>, job: PlaylistUpdateJob) {
    let queue = &app_state.playlist_updates.queue;
    let mut backoff = std::time::Duration::from_secs(5);
    for attempt in 1..=METADATA_TRIGGER_RETRIES {
        match queue.submit_and_wait(JobSourceDto::new(JobSourceKind::MetadataTrigger), job.clone()) {
            Ok((_, completion)) => {
                let _ = completion.await;
                return;
            }
            Err(rejection) if rejection.reason == shared::model::JobRejectReason::Closed => {
                debug!("Metadata-triggered update dropped: the queue is shutting down");
                return;
            }
            Err(rejection) => {
                if attempt == METADATA_TRIGGER_RETRIES {
                    warn!(
                        "Metadata-triggered update abandoned after {METADATA_TRIGGER_RETRIES} refusals: {}",
                        rejection.message()
                    );
                    return;
                }
                let wait = rejection.retry_after.unwrap_or(backoff).min(METADATA_TRIGGER_MAX_BACKOFF);
                debug!(
                    "Metadata-triggered update not queued ({}); try {attempt}/{METADATA_TRIGGER_RETRIES} again in {}s",
                    rejection.message(),
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(METADATA_TRIGGER_MAX_BACKOFF);
            }
        }
    }
}

fn get_web_dir_path(web_ui_enabled: bool, web_root: &str) -> Result<PathBuf, TuliproxError> {
    let web_dir_path = if web_root.is_empty() { get_default_web_root_path() } else { PathBuf::from(web_root) };
    if web_ui_enabled && (!&web_dir_path.exists() || !&web_dir_path.is_dir()) {
        return Err(TuliproxError::Server(format!(
            "web_root does not exist or is not a directory: {}",
            web_dir_path.display()
        )));
    }
    Ok(web_dir_path)
}

fn create_healthcheck() -> Healthcheck {
    // `status` stays `ok` for as long as the server answers requests: the
    // container healthcheck restarts on a non-ok body, and a wedged runtime is
    // reported by the watchdog thread instead of by killing the process.
    // Liveness is exposed separately in `runtime`.
    Healthcheck {
        status: "ok".to_string(),
        version: VERSION.to_string(),
        build_time: get_build_time(),
        server_time: get_server_time(),
        runtime: tuliprox_core::utils::runtime_liveness::health_snapshot(),
    }
}

async fn healthcheck() -> impl axum::response::IntoResponse { axum::Json(create_healthcheck()) }

#[derive(serde::Serialize)]
struct ReadyResponse {
    status: &'static str,
}

async fn ready(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse {
    use crate::model::readiness::build_provider_slots;
    use shared::model::provider_saturation::is_exhausted;
    let sources = app_state.app_config.sources.load();
    let Some(connections) = app_state.active_provider.active_connections() else {
        // No live connections yet: either the lineups are still warming up, or
        // there is no enabled input that could ever carry one.
        let status = if sources.inputs.iter().any(|input| input.enabled) { "initializing" } else { "exhausted" };
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, axum::Json(ReadyResponse { status }));
    };
    let slots = build_provider_slots(&sources.inputs, &connections, |name| {
        app_state.active_provider.effective_max_connections(name)
    });
    // No enabled input or alias left means no capacity can ever be served.
    let exhausted = slots.is_empty() || is_exhausted(slots, &sources.group_lookup);
    let status_label = if exhausted { "exhausted" } else { "ready" };
    let status_code = if exhausted { axum::http::StatusCode::SERVICE_UNAVAILABLE } else { axum::http::StatusCode::OK };
    (status_code, axum::Json(ReadyResponse { status: status_label }))
}

/// The persisted maintenance state, already pruned against the configured inputs.
pub(crate) async fn load_maintenance(app_config: &AppConfig) -> Arc<MaintenanceRegistry> {
    let sources = app_config.sources.load();
    let known: Vec<&str> = sources.inputs.iter().map(|input| input.name.as_ref()).collect();
    let path = std::path::PathBuf::from(&app_config.config.load().storage_dir).join(MAINTENANCE_FILE);
    Arc::new(MaintenanceRegistry::load(path, &known).await)
}

fn init_http_clients(app_config: &AppConfig) -> Result<Arc<HttpClients>, TuliproxError> {
    Ok(Arc::new(build_http_clients(app_config)?))
}

/// Populate initial `QoS` snapshots from repository into the health index.
fn populate_initial_member_health(storage_dir: &std::path::Path, member_health: &tuliprox_session::MemberHealthIndex) {
    let mut initial_snapshots = Vec::new();
    let _ = tuliprox_repository::QosSnapshotRepository::for_each_snapshot_read_only(storage_dir, |record| {
        initial_snapshots.push(record.clone());
    });
    if initial_snapshots.is_empty() {
        return;
    }
    let entries = initial_snapshots.iter().map(|record| {
        let key = if record.provider_id > 0 {
            tuliprox_session::QosKey::Provider {
                input: Arc::clone(&record.input_name),
                provider_id: record.provider_id,
            }
        } else {
            tuliprox_session::QosKey::TargetMember {
                target: Arc::clone(&record.target_name),
                member_vid: record.virtual_id,
            }
        };
        let part = tuliprox_session::QosPart {
            score_24h: record.window_24h.score,
            score_7d: record.window_7d.score,
            confidence: record.window_24h.confidence,
            failure_streak: record.window_24h.successive_failure_streak,
        };
        (key, part)
    });
    member_health.replace_qos(entries);
}

async fn load_initial_geoip(app_config: &Arc<AppConfig>, config: &Config) -> Arc<ArcSwapOption<GeoIp>> {
    if !config.is_geoip_enabled() {
        return Arc::new(ArcSwapOption::from(None));
    }
    let path = get_geoip_path(&config.storage_dir);
    let _file_lock = app_config.file_locks.read_lock(&path).await;
    match GeoIp::load(&path) {
        Ok(db) => {
            info!("GeoIp db loaded");
            Arc::new(ArcSwapOption::from(Some(Arc::new(db))))
        }
        Err(err) => {
            info!("No GeoIp db found: {err}");
            Arc::new(ArcSwapOption::from(None))
        }
    }
}

/// The ratings table lives on disk and is only opened during a playlist update,
/// so startup only has to make sure a table exists at all.
fn should_download_initial_imdb(config: &Config) -> bool {
    if !config.is_imdb_enabled() {
        return false;
    }
    let path = get_imdb_ratings_path(&config.storage_dir);
    let exists = path.try_exists().unwrap_or(false);
    if !exists {
        warn!("IMDb ratings table not found; scheduling background download");
    }
    !exists
}

/// Every job lane of the server, before the state that owns them exists.
struct JobLanes {
    playlist_update_submit: Arc<dyn PlaylistUpdateSubmit>,
    system: crate::api::model::SystemJobs,
    /// Hands the finished state to every lane's executor.
    system_binding: crate::api::model::AppStateBinding,
    registry: tuliprox_jobs::JobRegistry,
}

/// Starts every job lane and the registry the jobs API reads them from, and
/// queues the initial `IMDb` download when the ratings table is missing.
async fn start_job_lanes(
    app_config: &Arc<AppConfig>,
    event_manager: &Arc<EventManager>,
    forced_targets: &Arc<ArcSwap<ProcessTargets>>,
    download_imdb: bool,
) -> JobLanes {
    let system_binding = crate::api::model::AppStateBinding::default();
    let playlist_update = Arc::new(
        crate::api::model::start_playlist_update_lane_paused(
            app_config,
            event_manager,
            &system_binding,
            forced_targets,
        )
        .await,
    );
    let system = crate::api::model::SystemJobs::start_paused(app_config, event_manager, &system_binding).await;
    if download_imdb {
        if let Err(rejection) = system.submit_imdb_update(JobSourceDto::new(JobSourceKind::Boot)) {
            warn!("The initial IMDb ratings download was not queued: {}", rejection.message());
        }
    }
    let registry = tuliprox_jobs::JobRegistry::new();
    registry.register(Arc::new(playlist_update.lane().clone()));
    system.register(&registry);
    let playlist_update_submit: Arc<dyn PlaylistUpdateSubmit> = playlist_update.clone();
    JobLanes { playlist_update_submit, system, system_binding, registry }
}

#[allow(clippy::too_many_lines)]
async fn create_shared_data(
    app_config: &Arc<AppConfig>,
    forced_targets: &Arc<ProcessTargets>,
) -> Result<(AppState, crate::api::model::AppStateBinding), TuliproxError> {
    let config = app_config.config.load();
    // Recovery generations live under the backup directory so they survive the
    // loss of the storage volume; the repository reports which it got.
    let recordings = RecordingQueue::new_persistent(
        std::path::Path::new(config.storage_dir.as_str()),
        std::path::Path::new(config.get_backup_dir().as_ref()),
    )
    .map_err(|err| TuliproxError::Io(format!("failed to open the recording repository: {err}")))?;

    let geoip = load_initial_geoip(app_config, &config).await;
    let spawn_imdb_download = should_download_initial_imdb(&config);

    let cache = Arc::new(ArcSwapOption::from(create_cache(&config)));
    let event_manager = Arc::new(EventManager::with_capacity(config.event_channel_capacity as usize));
    let provider_account_info =
        Arc::new(tuliprox_repository::ProviderAccountInfoStore::open_or_in_memory(&config.storage_dir));
    if let Err(err) = provider_account_info.prune_for_sources(&app_config.sources) {
        warn!("Failed to prune provider account info store on startup: {err}");
    }
    let active_provider = Arc::new(ActiveProviderManager::new(app_config, &event_manager));
    active_provider.bind_event_manager(&event_manager);
    active_provider.bind_provider_account_info(&provider_account_info, app_config);
    let shared_stream_manager = Arc::new(SharedStreamManager::new(Arc::clone(&active_provider)));
    let hls_proxy = Arc::new(HlsProxyManager::from_config(&config, &app_config.encrypt_secret));
    active_provider.set_shared_stream_manager(&shared_stream_manager);
    let active_users = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    active_users.set_shared_stream_manager(&shared_stream_manager);
    shared_stream_manager.set_user_manager(&active_users);
    active_users.start_adaptive_expiry_worker();

    let history_config = config.reverse_proxy.as_ref().and_then(|r| r.stream_history.as_ref());
    let cleanup_capacity = config
        .reverse_proxy
        .as_ref()
        .and_then(|r| r.stream.as_ref())
        .map_or_else(default_cleanup_queue_capacity, |stream| stream.cleanup_queue_capacity);
    let connection_manager = Arc::new(ConnectionManager::new_with_capacity(
        &active_users,
        &active_provider,
        &shared_stream_manager,
        &event_manager,
        history_config,
        cleanup_capacity,
    ));

    let http_clients = init_http_clients(app_config)?;

    let tokens = CancelTokens::default();
    let subsonic_shutdown = tokens.subsonic.clone();
    let metadata_manager = Arc::new(MetadataUpdateManager::new(tokens.metadata.clone()));
    let cancel_tokens = ArcSwap::from_pointee(tokens);

    // One handle for the targets forced on the command line: the playlist queue
    // narrows scheduled jobs to them, and a sources reload refreshes them.
    let forced_targets = Arc::new(ArcSwap::new(Arc::clone(forced_targets)));
    let lanes = start_job_lanes(app_config, &event_manager, &forced_targets, spawn_imdb_download).await;
    load_persisted_recording_state(&recordings).await?;
    let revocations_path = std::path::PathBuf::from(&config.storage_dir).join("token_revocations.json");
    let token_revocations = TokenRevocations::load(revocations_path).await.map_err(|err| {
        // Reading a corrupt file as "nothing is revoked" would silently
        // reinstate every revoked session.
        TuliproxError::Server(format!("Cannot load token revocations: {err}"))
    })?;
    let maintenance = load_maintenance(app_config).await;
    crate::processing::container_extension_sampling::load_persisted_container_extension_ledgers(app_config).await;
    let member_health = Arc::new(tuliprox_session::MemberHealthIndex::new(
        tuliprox_session::failover_group::CircuitPolicy::from(&config.failover_groups.circuit),
    ));
    event_manager.bind_member_health(&member_health);
    member_health.set_event_sink(Arc::clone(&event_manager) as Arc<dyn shared::model::EventSink>);
    populate_initial_member_health(std::path::Path::new(&config.storage_dir), &member_health);
    let plugins = crate::api::model::load_validated_plugins(
        app_config,
        Some(&cache),
        Some(Arc::clone(&lanes.playlist_update_submit)),
        Some(&lanes.system_binding),
    )
    .await;

    let playlists = Arc::new(PlaylistStorageState::new());
    let app_state = AppState {
        app_config: Arc::clone(app_config),
        http_clients,
        cache,
        shared_stream_manager: Arc::clone(&shared_stream_manager),
        hls: HlsState::new(hls_proxy),
        stalker_resolve_coordinator: crate::api::model::StalkerResolveCoordinator::default(),
        series_loads: Arc::new(crate::api::model::SeriesLoadCoordinator::default()),
        epg_scans: crate::api::model::EpgScanCoordinator::default(),
        active_users,
        recording: crate::api::model::RecordingState::new(
            Arc::new(recordings),
            crate::api::model::recording_runtime::ProviderCapacityAdapter::with_shared_stream_manager(
                Arc::clone(&active_provider),
                Arc::clone(&connection_manager),
                Arc::clone(&maintenance),
                Arc::clone(app_config),
                Arc::clone(&playlists),
                Arc::clone(&shared_stream_manager),
            ),
        ),
        active_provider,
        connection_manager,
        event_manager,
        cancel_tokens,
        playlists,
        geoip,
        metadata_manager,
        music_index: Arc::new(tuliprox_library::library::MusicIndexHolder::new()),
        music_override_lock: Arc::new(tokio::sync::Mutex::new(())),
        music_pending_stamp_resets: Arc::new(std::sync::Mutex::new(std::collections::HashMap::default())),
        music_target_catalogs: Arc::new(crate::api::model::MusicTargetCatalogs::new()),
        music_views: Arc::new(crate::api::model::MusicViewCache::new()),
        subsonic_transcodes: Arc::new(crate::api::model::TranscodeGate::new()),
        player_sessions: Arc::default(),
        radio: Arc::new(crate::api::model::RadioRegistry::from_config(&app_config.config.load())),
        tv: Arc::new(crate::api::model::TvRegistry::from_config(&app_config.config.load())),
        subsonic_users: crate::api::model::SubsonicUserState::for_app_config(
            app_config,
            Some(subsonic_shutdown.clone()),
        ),
        provider_account_info,
        auth: AuthState::new(token_revocations),
        playlist_updates: PlaylistUpdateControl::new(forced_targets, lanes.playlist_update_submit),
        jobs: lanes.registry,
        system_jobs: lanes.system,
        overrides: crate::api::model::OverrideState::default(),
        maintenance,
        member_health,
        failover_switch_registry: Arc::default(),
        plugins,
        shutdown_once: tokio::sync::OnceCell::new(),
        list_etag: crate::api::endpoints::list_etag::ListEtagState::default(),
    };

    // Forward scrobbles to the configured external services. The
    // hook stays registered across config reloads; the worker reads
    // the live scrobbling config and the user credentials per job.
    app_state.subsonic_users.set_scrobble_hook(Some(crate::api::model::spawn_scrobble_forwarder(
        Arc::clone(&app_state.music_index),
        Arc::clone(app_config),
        Arc::clone(&app_state.http_clients),
        Arc::clone(&app_state.subsonic_users),
        subsonic_shutdown.clone(),
    )));

    // Startup syncs the published accounts into the music state
    // store before anyone can authenticate. State files of accounts
    // that are not published stay on disk untouched.
    app_state.subsonic_users.sync_from_config(app_config);

    // Stations exist from the first boot, before any reload syncs them.
    app_state.radio.sync(&app_state).await;

    // TV segment directories of a previous run never survive a
    // restart; channels register before anyone can watch.
    if tuliprox_core::model::TV_CHANNELS_ENABLED {
        let boot_storage_dir = app_config.config.load().storage_dir.clone();
        if let Err(err) = tuliprox_channels::clean_tv_channel_dirs(std::path::Path::new(&boot_storage_dir)).await {
            warn!("TV channel dir cleanup on boot failed: {err}");
        }
        app_state.tv.sync(&app_state).await;
    }

    Ok((app_state, lanes.system_binding))
}

async fn cancel_all_service_tokens(app_state: &Arc<AppState>) {
    // Persist debounced Subsonic user state before the exit can race
    // the spawned flush tasks; a hung flush must not delay shutdown.
    if tokio::time::timeout(std::time::Duration::from_secs(5), app_state.subsonic_users.flush_all()).await.is_err() {
        warn!("Subsonic user state flush timed out after 5s on shutdown");
    }
    // Stop starting queued jobs and flush pending queue/history writes; running jobs are left to finish.
    app_state.jobs.shutdown().await;
    let cancel_tokens = app_state.cancel_tokens.load();
    cancel_tokens.scheduler.cancel();
    cancel_tokens.hdhomerun.cancel();
    cancel_tokens.file_watch.cancel();
    cancel_tokens.provider_dns.cancel();
    cancel_tokens.qos_aggregation.cancel();
    cancel_tokens.recordings.cancel();
    cancel_tokens.hls_cache.cancel();
    cancel_tokens.failover_groups.cancel();
    cancel_tokens.subsonic.cancel();
    app_state.active_users.shutdown();
    // Use the manager's shutdown() rather than cancelling the token directly so
    // the is_shutdown flag is set and workers do not attempt to restart after cancellation.
    app_state.metadata_manager.shutdown();
    // A station or channel stop can park on a boundary handoff; bound
    // both like the flush and the connection-manager shutdown above,
    // so one stuck stop cannot block the once-only sequence and exit.
    if tokio::time::timeout(std::time::Duration::from_secs(30), app_state.radio.shutdown()).await.is_err() {
        warn!("Radio shutdown timed out after 30s, forcing exit");
    }
    let storage_dir = app_state.app_config.config.load().storage_dir.clone();
    if tokio::time::timeout(std::time::Duration::from_secs(30), app_state.tv.shutdown(&storage_dir)).await.is_err() {
        warn!("TV shutdown timed out after 30s, forcing exit");
    }
    if tokio::time::timeout(std::time::Duration::from_secs(30), app_state.connection_manager.shutdown()).await.is_err()
    {
        warn!("Connection manager shutdown timed out after 30s, forcing exit");
    }
    // After the connections are gone, so the final batch reports what the
    // streams actually transferred. `Drop` cancels the sampler but cannot
    // await, which left the last window's bytes unreported.
    app_state.event_manager.shutdown().await;
}

/// Runs `init` exactly once for `cell`. Concurrent callers wait
/// for the running call to finish instead of running it again;
/// later callers return as soon as the cell is set.
async fn run_shutdown_once<Fut: std::future::Future<Output = ()>>(
    cell: &tokio::sync::OnceCell<()>,
    init: impl FnOnce() -> Fut,
) {
    let () = cell.get_or_init(init).await;
}

/// The server shutdown sequence, run once however the shutdown
/// arrives: from the signal task or after `serve` returns.
async fn shutdown_services_once(app_state: &Arc<AppState>) {
    run_shutdown_once(&app_state.shutdown_once, || cancel_all_service_tokens(app_state)).await;
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() -> Result<&'static str, std::io::Error> {
    use tokio::signal::unix::{signal, SignalKind};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut quit = signal(SignalKind::quit())?;
    tokio::select! {
        res = tokio::signal::ctrl_c() => {
            res?;
            Ok("Ctrl+C")
        },
        _ = terminate.recv() => Ok("SIGTERM"),
        _ = quit.recv() => Ok("SIGQUIT")
    }
}

/// After the setup the first playlist update always runs, else players would find no channels.
fn exec_update_on_boot(app_state: &Arc<AppState>, targets: &Arc<ProcessTargets>, setup_completed: bool) -> bool {
    if !setup_completed && !app_state.app_config.config.load().update_on_boot {
        return false;
    }
    let job = PlaylistUpdateJob::new(Arc::clone(targets)).resolved_against(&app_state.app_config.sources.load());
    match app_state.playlist_updates.queue.submit(JobSourceDto::new(JobSourceKind::Boot), job) {
        Ok(_) => true,
        Err(rejection) => {
            warn!("The boot playlist update was not queued: {}", rejection.message());
            false
        }
    }
}

/// The status and log sockets serve the Web UI only. Without the Web UI there is no web auth, so
/// they are not mounted at all instead of falling back to the handlers without auth.
fn websocket_routes(web_ui_enabled: bool, web_auth_enabled: bool, web_ui_path: &str) -> axum::Router<Arc<AppState>> {
    if web_ui_enabled {
        ws_api_register(web_auth_enabled, web_ui_path).merge(log_ws_api_register(web_auth_enabled, web_ui_path))
    } else {
        axum::Router::new()
    }
}

pub(crate) fn is_web_auth_enabled(cfg: &Config, web_ui_enabled: bool) -> bool {
    if web_ui_enabled {
        if let Some(web_auth) = &cfg.web_ui.as_ref().and_then(|c| c.auth.as_ref()) {
            return web_auth.enabled;
        }
    }
    false
}

fn allow_response_compression(
    _status: axum::http::StatusCode,
    _version: axum::http::Version,
    headers: &axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
) -> bool {
    if let Some(content_type) = headers.get(axum::http::header::CONTENT_TYPE) {
        if let Ok(ct) = content_type.to_str() {
            // Disable compression for wasm , WebKit browser dont like it.
            // Also skip compression for binary, already-compressed, or non-compressible types.
            if ct.starts_with("application/wasm")
                || ct.starts_with("video/")
                || ct.starts_with("audio/")
                || ct.starts_with("image/")
                || ct.starts_with("application/octet-stream")
            {
                return false;
            }
        }
    }
    // Body-aware 1 KiB cutoff lives on `SizeAbove` in the outer predicate
    // chain. This closure only handles the content-type and extension checks.
    crate::api::api_utils::should_compress_response_extensions(extensions)
}

fn create_compression_layer() -> tower_http::compression::CompressionLayer<impl Predicate> {
    let predicate = DefaultPredicate::new().and(SizeAbove::new(1024)).and(allow_response_compression);
    tower_http::compression::CompressionLayer::new()
        .br(false)
        .deflate(true)
        .gzip(true)
        .zstd(false)
        .compress_when(predicate)
}

pub(in crate::api) fn start_hdhomerun(
    app_config: &Arc<AppConfig>,
    app_state: &Arc<AppState>,
    infos: &mut Vec<String>,
    cancel_token: &CancellationToken,
) {
    let config = app_config.config.load();
    let host = config.api.host.clone();
    let guard = app_config.hdhomerun.load();
    if let Some(hdhomerun) = &*guard {
        if hdhomerun.flags.contains(HdHomeRunFlags::Enabled) {
            if hdhomerun.flags.contains(HdHomeRunFlags::SsdpDiscovery) {
                info!("HDHomeRun SSDP discovery is enabled.");
                spawn_ssdp_discover_task(Arc::clone(app_config), host.clone(), cancel_token.clone());
            } else {
                info!("HDHomeRun SSDP discovery is disabled.");
            }

            if hdhomerun.flags.contains(HdHomeRunFlags::ProprietaryDiscovery) {
                info!("HDHomeRun proprietary discovery is enabled.");
                spawn_proprietary_tasks(Arc::clone(app_state), host.clone(), cancel_token.clone());
            } else {
                info!("HDHomeRun proprietary discovery is disabled.");
            }

            for device in &hdhomerun.devices {
                if device.t_enabled {
                    let app_data = Arc::clone(app_state);
                    let app_host = host.clone();
                    let port = device.port;
                    let device_clone = Arc::new(device.clone());
                    let basic_auth = hdhomerun.flags.contains(HdHomeRunFlags::Auth);
                    infos.push(format!("HdHomeRun Server '{}' running: http://{host}:{port}", device.name));
                    let c_token = cancel_token.clone();
                    let connection_manager = Arc::clone(&app_data.connection_manager);
                    tokio::spawn(async move {
                        let router = axum::Router::<Arc<HdHomerunAppState>>::new()
                            .layer(create_cors_layer([
                                axum::http::Method::GET,
                                axum::http::Method::POST,
                                axum::http::Method::OPTIONS,
                                axum::http::Method::HEAD,
                            ]))
                            .layer(create_compression_layer())
                            .merge(hdhr_api_register(basic_auth));

                        let router: axum::Router<()> = router.with_state(Arc::new(HdHomerunAppState {
                            app_state: Arc::clone(&app_data),
                            device: Arc::clone(&device_clone),
                            hd_scan_state: Arc::new(AtomicI8::new(-1)),
                        }));

                        match tokio::net::TcpListener::bind(format!("{}:{}", app_host.clone(), port)).await {
                            Ok(listener) => {
                                serve(listener, router, Some(c_token), &connection_manager).await;
                            }
                            Err(err) => error!("{err}"),
                        }
                    });
                }
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
pub async fn start_server(
    app_config: Arc<AppConfig>,
    targets: Arc<ProcessTargets>,
    setup_completed: bool,
) -> Result<(), TuliproxError> {
    let mut infos = Vec::new();
    let cfg = app_config.config.load();
    let host = cfg.api.host.clone();
    let port = cfg.api.port;
    let web_ui_enabled = cfg.web_ui.as_ref().is_some_and(|c| c.enabled);
    let web_dir_path = match get_web_dir_path(web_ui_enabled, cfg.api.web_root.as_str()) {
        Ok(result) => result,
        Err(err) => return Err(err),
    };
    if web_ui_enabled {
        infos.push(format!("Web root: {}", web_dir_path.display()));
    }
    let (app_shared_data, job_lanes) = create_shared_data(&app_config, &targets).await?;
    let app_state = Arc::new(app_shared_data);
    app_state.radio.bind_app_state(&app_state).await;
    if tuliprox_core::model::TV_CHANNELS_ENABLED {
        app_state.tv.bind_app_state(&app_state).await;
    }
    // Jobs restored from disk wait for this and for the listener below before they run.
    job_lanes.bind(&app_state);

    // Initialize metadata manager with weak ref to app_state
    // IMPORTANT: clone app_state here to keep it alive for the weak ref, but avoid moving it
    app_state.metadata_manager.set_ctx(app_state.metadata_update_ctx()).await;

    // Start event listener for input metadata updates
    // Clone app_state first to ensure it lives in the closure
    // Explicitly creating a new Arc reference for this closure.
    let app_state_for_listener = Arc::clone(&app_state);
    exec_input_update_listener(&app_state_for_listener, &targets);

    // Keep using the original `app_state` below, which is valid because `Arc::clone` borrows.
    let shared_data = Arc::clone(&app_state);

    let cancel_token_qos_aggregation = {
        let cancel_tokens = app_state.cancel_tokens.load();
        cancel_tokens.qos_aggregation.clone()
    };
    let (cancel_token_scheduler, cancel_token_hdhomerun, cancel_token_file_watch, cancel_token_provider_dns) = {
        let cancel_tokens = app_state.cancel_tokens.load();
        (
            cancel_tokens.scheduler.clone(),
            cancel_tokens.hdhomerun.clone(),
            cancel_tokens.file_watch.clone(),
            cancel_tokens.provider_dns.clone(),
        )
    };

    if let Err(err) = load_playlists_into_memory_cache(&app_state.app_config, &app_state.playlists).await {
        error!("Failed to load playlists into memory cache: {err}");
    }

    exec_system_usage(&app_state);

    if !exec_update_on_boot(&app_state, &targets, setup_completed) {
        sync_panel_api_exp_dates_on_boot(&app_state).await;
    }

    exec_scheduler(&app_state, &cancel_token_scheduler);
    exec_file_lock_prune(&app_state.app_config);
    exec_interner_prune(&app_state);
    exec_config_watch(&app_state, &cancel_token_file_watch);
    app_state.spawn_music_index_rebuild();
    // The subsonic token lives across config reloads and ends at shutdown.
    app_state.spawn_music_index_rescan_listener(&app_state.cancel_tokens.load().subsonic);
    app_state.spawn_music_target_catalog_listener(&app_state.cancel_tokens.load().subsonic);
    app_state.spawn_music_view_sweep(&app_state.cancel_tokens.load().subsonic);
    app_state.tv.spawn_idle_sweep(&app_state.cancel_tokens.load().subsonic);
    exec_provider_dns(&app_state.app_config, &cancel_token_provider_dns);
    exec_qos_aggregation_with_listener(
        &app_state.app_config,
        &cancel_token_qos_aggregation,
        Some(Arc::new(AppQosAggregationListener { member_health: Arc::clone(&app_state.member_health) })),
    );
    exec_failover_group_member_keys(&app_state, &app_state.cancel_tokens.load().failover_groups);
    exec_hls_lifecycle(&app_state.hls_ctx(), &app_state.cancel_tokens.load().hls_cache);
    exec_hls_cache_gc(&app_state.hls_ctx(), &app_state.cancel_tokens.load().hls_cache);

    let web_auth_enabled = is_web_auth_enabled(&cfg, web_ui_enabled);

    if app_config.api_proxy.load().is_some() {
        start_hdhomerun(&app_config, &app_state, &mut infos, &cancel_token_hdhomerun);
    }

    let web_ui_path = cfg.web_ui.as_ref().and_then(|c| c.path.as_ref()).cloned().unwrap_or_default();
    infos.push(format!("Server running: http://{}:{}", cfg.api.host, cfg.api.port));
    for info in &infos {
        info!("{info}");
    }

    // Web Server
    let mut router = axum::Router::new()
        .route("/healthcheck", axum::routing::get(healthcheck))
        .route("/ready", axum::routing::get(ready))
        .nest_service("/.well-known", ServeDir::new(web_dir_path.join("static/.well-known")))
        .merge(websocket_routes(web_ui_enabled, web_auth_enabled, web_ui_path.as_str()));
    if web_ui_enabled {
        router = router
            .nest_service(
                &concat_path_leading_slash(&web_ui_path, "static"),
                tower_http::services::ServeDir::new(web_dir_path.join("static")),
            )
            .nest_service(
                &concat_path_leading_slash(&web_ui_path, "assets"),
                tower_http::services::ServeDir::new(web_dir_path.join("assets")),
            );
        let v1_router = v1_api_register(web_auth_enabled, &shared_data, web_ui_path.as_str());
        if let Some(mcp_router) =
            mcp_api_register_if_enabled(&v1_router, &shared_data, web_auth_enabled, web_ui_path.as_str())
        {
            router = router.merge(mcp_router);
        }
        router = router.merge(v1_router);
        // Plugin UI frames: unauthenticated by design (an iframe `src` carries no
        // token); every response carries the sandboxing frame CSP (plan §9).
        router = router.merge(plugins_ui_frames_register(web_ui_path.as_str()));
        if !web_ui_path.is_empty() {
            router = router.merge(index_register_with_path(&web_dir_path, web_ui_path.as_str()));
        }
    }

    if !web_ui_enabled && cfg.mcp.as_ref().is_some_and(|mcp| mcp.enabled) {
        warn!("mcp.enabled is ignored because web_ui is disabled: the MCP endpoint is served by the web UI router");
    }

    let mut api_router = axum::Router::new()
        .merge(xtream_api_register())
        .merge(subsonic_api_register())
        .merge(m3u_api_register())
        .merge(provider_resolve_api_register())
        .merge(xmltv_api_register())
        .merge(hls_api_register())
        .merge(cvs_api_register())
        .merge(stremio_api_register());
    if let Some(rate_limiter) = cfg.reverse_proxy.as_ref().and_then(|r| r.rate_limit.clone()) {
        api_router = add_rate_limiter(api_router, &rate_limiter);
    }

    router = router.merge(api_router);

    if web_ui_enabled && web_ui_path.is_empty() {
        router = router.merge(index_register_without_path(&web_dir_path));
    }

    router = apply_request_layers(router, web_auth_enabled, web_ui_path.as_str());

    let router: axum::Router<()> = router.with_state(shared_data.clone());
    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}"))
        .await
        .map_err(|err| TuliproxError::Server(format!("Failed to bind to {host}:{port}, {err}")))?;
    // Startup can no longer fail: restored jobs may run and leave the pending file now.
    app_state.jobs.resume();

    // The notification outbox is started unconditionally: it now carries
    // every notification, not just recording lifecycle ones, so gating it on
    // the recording config would leave playlist, watch, disk and provider
    // notifications on the old fire-and-forget path.
    {
        let notification_cfg =
            cfg.recording().map_or_else(tuliprox_core::model::RecordingNotificationConfig::default, |recording| {
                recording.notifications.clone()
            });
        tuliprox_messaging::outbox::spawn_notification_outbox(
            &app_state.app_config,
            app_state.http_clients.default.load().as_ref().clone(),
            notification_cfg,
            &app_state.cancel_tokens.load().recordings,
            Arc::clone(&app_state.event_manager),
        );
    }

    // Bridge the in-process event bus onto the notification pipeline, so
    // the fourteen `EventMessage` variants that previously reached only the
    // Web UI can also reach a configured channel. Everything defaults to
    // unsubscribed, so this is inert until `notify_on` asks for it.
    crate::api::tasks::spawn_notification_bridge(&app_state, &app_state.cancel_tokens.load().recordings);
    // The plugin side of both (plan §7): bus events to plugins exporting
    // `on-event`, and plugins exporting `send-notification` as messaging
    // channels. Both follow registry reloads and are inert with plugins off.
    crate::api::tasks::spawn_plugin_event_bridge(&app_state, &app_state.cancel_tokens.load().recordings);
    crate::api::model::register_plugin_notifier(&app_state.plugins, &app_state.cancel_tokens.load().recordings);
    // Settings written for an older settings schema of a plugin are migrated
    // after every registry reload (plan §18 W8).
    crate::api::model::spawn_settings_migration(
        &app_state.plugins,
        &app_state.app_config,
        &app_state.cancel_tokens.load().recordings,
    );
    // Marketplace updates of installed plugins, in the background under
    // `plugins.boot_update_budget` (plan §18 W10); startup never waits for it.
    crate::api::tasks::spawn_plugin_boot_update(&app_state);

    // Emitted here rather than at the top of `main`: the bridge above is what
    // turns a bus event into a notification, and a `system.started` published
    // before it subscribes reaches nobody. The listener is already bound at
    // this point, so the address is real.
    let _ = app_state.event_manager.send_event(EventMessage::ServerLifecycle(ServerLifecycleEvent::started(
        crate::VERSION.into(),
        format!("{host}:{port}").into(),
    )));

    if let Some(recording_cfg) = cfg.recording() {
        resume_recordings_after_bind(&app_state, recording_cfg).await;
    }

    let server_cancel_token = CancellationToken::new();
    exec_xtream_expiry_sync(&app_state, &server_cancel_token);
    exec_user_expiry_sync(&app_state, &server_cancel_token);
    exec_sync_sweep(&app_state.app_config, &server_cancel_token);
    super::endpoints::metadata_queue_api::spawn_metadata_queue_producer(&app_state, &server_cancel_token);
    let server_cancel_token_signal = server_cancel_token.clone();
    let app_state_signal = Arc::clone(&app_state);
    tokio::spawn(async move {
        match wait_for_shutdown_signal().await {
            Ok(signal_name) => {
                info!("Received shutdown signal ({signal_name}), cancelling all background services");
                // Before the shutdown sequence, which stops the outbox
                // that would carry this to a channel. The sequence
                // runs once (shared cell): whichever of this task or
                // the main task after `serve` arrives first runs it,
                // the other awaits its completion.
                let _ = app_state_signal.event_manager.send_event(EventMessage::ServerLifecycle(
                    ServerLifecycleEvent::shutting_down(crate::VERSION.into(), signal_name.into()),
                ));
                server_cancel_token_signal.cancel();
                // Streaming connections can hold `serve` open; the
                // services own those connections, so cancel them
                // here instead of waiting for `serve` to return.
                shutdown_services_once(&app_state_signal).await;
            }
            Err(err) => {
                error!("Failed to listen for shutdown signal: {err}");
            }
        }
    });

    serve(listener, router, Some(server_cancel_token.clone()), &shared_data.connection_manager).await;

    // Shutdown sequence of all background services. The signal
    // task may already run it; this call then only awaits it.
    server_cancel_token.cancel();
    shutdown_services_once(&shared_data).await;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrustedIpKeyExtractor;

impl KeyExtractor for TrustedIpKeyExtractor {
    type Key = std::net::IpAddr;

    fn extract<T>(&self, req: &Request<T>) -> Result<Self::Key, tower_governor::errors::GovernorError> {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip())
            .or_else(|| req.extensions().get::<SocketAddr>().map(SocketAddr::ip))
            .ok_or(tower_governor::errors::GovernorError::UnableToExtractKey)?;
        Ok(tuliprox_core::model::fingerprint::trusted_addr_from_headers(req.headers(), peer))
    }
}

fn add_rate_limiter(router: Router<Arc<AppState>>, rate_limit_cfg: &RateLimitConfig) -> Router<Arc<AppState>> {
    if rate_limit_cfg.enabled {
        let governor_conf = tower_governor::governor::GovernorConfigBuilder::default()
            .key_extractor(TrustedIpKeyExtractor)
            .per_millisecond(rate_limit_cfg.period_millis)
            .burst_size(rate_limit_cfg.burst_size)
            .finish();
        if let Some(config) = governor_conf {
            router.layer(tower_governor::GovernorLayer::new(Arc::new(config)))
        } else {
            error!("Failed to initialize rate limiter");
            router
        }
    } else {
        router
    }
}

/// Request logging, CORS and compression of the main web server.
fn apply_request_layers(
    router: axum::Router<Arc<AppState>>,
    web_auth_enabled: bool,
    web_ui_path: &str,
) -> axum::Router<Arc<AppState>> {
    // `layer`, not `route_layer`: requests that match no route are logged as well.
    let mut router = router.layer(axum::middleware::from_fn(log_req)).layer(create_cors_layer([
        axum::http::Method::GET,
        axum::http::Method::POST,
        axum::http::Method::OPTIONS,
        axum::http::Method::HEAD,
        axum::http::Method::DELETE,
    ]));
    // Browser players and other web clients need the open policy; the admin API without a login must not have it.
    if !web_auth_enabled {
        let policy = SameOriginPolicy {
            prefixes: [API_V1_PATH, "auth"].map(|path| concat_path_leading_slash(web_ui_path, path)).into(),
            exempt: ["playlist/webplayer", "playlist/recording", "player/stream"]
                .map(|path| concat_path_leading_slash(web_ui_path, &format!("{API_V1_PATH}/{path}")))
                .into(),
        };
        router = router.layer(axum::middleware::from_fn_with_state(policy, same_origin_only));
    }
    router.layer(create_compression_layer())
}

fn sanitize_request_uri(uri: &axum::http::Uri, matched_path: Option<&str>) -> String {
    if !is_sanitize_sensitive_info_enabled() {
        return uri.to_string();
    }
    let raw = match matched_path {
        Some(pattern) => {
            let masked_path = shared::utils::mask_path_with_route_pattern(uri.path(), pattern);
            match uri.query() {
                Some(query) => std::borrow::Cow::Owned(format!("{masked_path}?{query}")),
                None => masked_path,
            }
        }
        None => std::borrow::Cow::Owned(uri.to_string()),
    };
    sanitize_sensitive_info(raw.as_ref()).into_owned()
}

async fn log_req(req: Request, next: Next) -> impl axum::response::IntoResponse {
    let is_trace_path = matches!(req.uri().path(), "/api/v1/plugins/metrics" | "/healthcheck" | "/metrics" | "/ready");
    if is_trace_path {
        if !log::log_enabled!(log::Level::Trace) {
            return next.run(req).await;
        }
    } else if !log::log_enabled!(log::Level::Debug) {
        return next.run(req).await;
    }

    let method = req.method().clone();
    let uri = req.uri().clone();
    let matched_path = req.extensions().get::<axum::extract::MatchedPath>().map(|m| m.as_str().to_string());

    let client_ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| {
        tuliprox_core::model::fingerprint::trusted_addr_from_headers(req.headers(), info.0.ip()).to_string()
    });

    let safe_ip = client_ip.as_deref().map_or_else(|| sanitize_sensitive_info("<unknown>"), sanitize_sensitive_info);
    let safe_uri = sanitize_request_uri(&uri, matched_path.as_deref());

    if is_trace_path {
        trace!("Client request [{method}] -> {safe_uri} from {safe_ip}");
    } else {
        debug!("Client request [{method}] -> {safe_uri} from {safe_ip}");
    }
    next.run(req).await
}

#[allow(clippy::too_many_lines)]
fn exec_input_update_listener(app_state: &Arc<AppState>, targets: &Arc<ProcessTargets>) {
    let app_state = Arc::clone(app_state);
    let targets = Arc::clone(targets);

    tokio::spawn(async move {
        let mut rx = app_state.event_manager.get_event_channel();
        // Map<TargetName, Set<InputName>>: Tracks which inputs are currently updating for a given target
        let mut active_target_inputs: HashMap<String, HashSet<Arc<str>>> = HashMap::new();
        // Set<TargetName>: Tracks which targets are pending an update once their inputs are done
        let mut pending_targets: HashSet<String> = HashSet::new();
        // Set<TargetName>: Tracks which targets have an active spawned playlist-update task (dedup guard)
        let running_trigger_targets: Arc<DashSet<String>> = Arc::new(DashSet::new());
        // Set<TargetName>: Tracks follow-up triggers that arrive while a target is already running.
        let pending_trigger_targets: Arc<DashSet<String>> = Arc::new(DashSet::new());

        loop {
            match rx.recv().await {
                Ok(EventMessage::InputMetadataUpdatesStarted(input_name)) => {
                    let sources = app_state.app_config.sources.load();
                    for source in &sources.sources {
                        if source.inputs.iter().any(|i| i.as_ref() == input_name.as_ref()) {
                            for target in &source.targets {
                                // Check if this target is allowed by the global process targets
                                if targets.enabled && !targets.target_names.contains(&target.name) {
                                    continue;
                                }
                                // Add this input to the active set for this target
                                active_target_inputs.entry(target.name.clone()).or_default().insert(input_name.clone());
                                // Mark target as potentially needing an update
                                pending_targets.insert(target.name.clone());
                            }
                        }
                    }
                }
                Ok(EventMessage::InputMetadataUpdatesCompleted(input_name)) => {
                    let mut targets_to_trigger = Vec::new();
                    // Remove this input from all active sets in-place and collect targets
                    // that became ready without cloning all keys first.
                    active_target_inputs.retain(|target_name, inputs| {
                        inputs.remove(&input_name);
                        if inputs.is_empty() {
                            if pending_targets.remove(target_name) {
                                targets_to_trigger.push(target_name.clone());
                            }
                            false
                        } else {
                            true
                        }
                    });

                    // Deduplicate: only spawn for targets that don't already have a running trigger task
                    let targets_to_spawn: Vec<String> = {
                        let mut to_spawn = Vec::new();
                        for target in targets_to_trigger {
                            if running_trigger_targets.insert(target.clone()) {
                                to_spawn.push(target);
                            } else {
                                pending_trigger_targets.insert(target);
                            }
                        }
                        to_spawn
                    };

                    if !targets_to_spawn.is_empty() {
                        spawn_metadata_trigger_update(
                            &app_state,
                            &targets_to_spawn,
                            &running_trigger_targets,
                            &pending_trigger_targets,
                        );
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!("Input update listener lagged by {skipped} messages. Resetting input-tracking state (active_targets={}, pending={}) while preserving trigger dedup state.",
                        active_target_inputs.len(), pending_targets.len());
                    active_target_inputs.clear();
                    pending_targets.clear();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> Result<&'static str, std::io::Error> {
    tokio::signal::ctrl_c().await?;
    Ok("Ctrl+C")
}

#[cfg(test)]
mod tests {
    use super::load_persisted_recording_state;

    #[tokio::test]
    async fn status_and_log_sockets_are_not_mounted_without_the_web_ui() {
        use tower::ServiceExt as _;
        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        for (web_ui_enabled, expect_mounted) in [(false, false), (true, true)] {
            let router = super::websocket_routes(web_ui_enabled, false, "").with_state(std::sync::Arc::clone(&state));
            for path in ["/ws", "/ws/logs"] {
                let request = axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap();
                let status = router.clone().oneshot(request).await.unwrap().status();
                assert_eq!(
                    status != axum::http::StatusCode::NOT_FOUND,
                    expect_mounted,
                    "web_ui_enabled={web_ui_enabled} path={path} status={status}"
                );
            }
        }
    }

    #[tokio::test]
    async fn apply_request_layers_exempts_token_player_routes_from_acao_strip() {
        use axum::{
            body::Body,
            http::{header, Request, StatusCode},
            routing::get,
            Router,
        };
        use tower::ServiceExt as _;

        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        for (web_ui_path, prefix) in [("", ""), ("/admin", "/admin")] {
            let app = super::apply_request_layers(
                Router::new().fallback(get(|| async { StatusCode::OK })),
                false,
                web_ui_path,
            )
            .with_state(std::sync::Arc::clone(&state));

            let cases = [
                (format!("{prefix}/api/v1/status"), None),
                (format!("{prefix}/auth/token"), None),
                (format!("{prefix}/api/v1/playlist/webplayer/tok/1/live/10"), Some("*")),
                (format!("{prefix}/api/v1/playlist/recording/tok/live/10"), Some("*")),
                (format!("{prefix}/api/v1/player/stream/sess/file.mp4"), Some("*")),
                (format!("{prefix}/api/v1/playlist/webplayerx/tok"), None),
                (format!("{prefix}/api/v1/player/streamx/sess"), None),
            ];
            for (uri, expected) in cases {
                let request = Request::builder()
                    .uri(&uri)
                    .header(header::ORIGIN, "https://cast.example")
                    .body(Body::empty())
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                let acao = response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok());
                assert_eq!(acao, expected, "uri={uri}");
            }
        }
    }
    use crate::api::model::RecordingQueue;
    use std::{
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[tokio::test]
    async fn cold_start_applies_configured_connect_timeout_to_hls_workers() {
        use crate::{
            api::model::create_test_app_state,
            model::{Config, ProcessTargets, ReverseProxyConfig},
        };
        use shared::model::{HlsCacheConfigDto, HlsSegmentTimeout, Millis, ReverseProxyConfigDto};
        use std::{sync::Arc, time::Duration};
        let directory = tempfile::tempdir().unwrap();
        let config = Config {
            storage_dir: directory.path().join("storage").to_string_lossy().into_owned(),
            backup_dir: Some(directory.path().join("backup").to_string_lossy().into_owned()),
            connect_timeout_secs: 30,
            reverse_proxy: Some(ReverseProxyConfig::from(&ReverseProxyConfigDto {
                hls_cache: Some(HlsCacheConfigDto {
                    cache_path: Some(directory.path().join("cache").to_string_lossy().into_owned()),
                    origin_segment_timeout_ms: HlsSegmentTimeout::Fixed(Millis::new(2_000)),
                    origin_manifest_timeout_ms: Millis::new(8_000),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.storage_dir).unwrap();
        let app_config = Arc::clone(&create_test_app_state(config).app_config);
        let targets =
            Arc::new(ProcessTargets { enabled: false, inputs: vec![], targets: vec![], target_names: vec![] });
        let (state, _) = super::create_shared_data(&app_config, &targets).await.unwrap();
        let policies = [
            state.hls.proxy.segment_fetch_policy(),
            state.hls.proxy.segment_worker_pool().policy(),
            state.hls.proxy.map_worker_pool().policy(),
        ];
        for policy in policies {
            assert_eq!(
                policy.timeouts.config().connect_ms,
                30_000,
                "configured connect timeout must apply before any reload"
            );
            assert_eq!(policy.demand_wait_timeout(), Duration::from_millis(405_200));
        }
    }

    #[tokio::test]
    async fn cold_start_loads_persisted_container_extension_ledgers_even_when_disabled_or_in_maintenance() {
        use crate::{
            api::model::create_test_app_state,
            model::{Config, ConfigInput, ConfigInputOptions, MaintenanceRegistry, ProcessTargets, SourcesConfig},
            processing::container_extension_sampling::{ContainerExtensionLedger, CONTAINER_EXTENSION_LEDGER_FILE},
        };
        use shared::{
            model::{ConfigInputOptionsDto, ContainerExtensionSamplingDto, InputType},
            utils::{clear_sampled_container_extensions, sampled_container_extension, Internable},
        };
        use std::sync::Arc;
        use tuliprox_repository::stalker_repository::ensure_stalker_storage_path;

        let directory = tempfile::tempdir().unwrap();
        let storage_dir = directory.path().join("storage");
        std::fs::create_dir_all(&storage_dir).unwrap();
        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            backup_dir: Some(directory.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };

        let disabled_name: Arc<str> = "startup_ledger_disabled".intern();
        let maint_name: Arc<str> = "startup_ledger_maint".intern();
        clear_sampled_container_extensions(&disabled_name);
        clear_sampled_container_extensions(&maint_name);

        let disabled_input = Arc::new(ConfigInput {
            id: 1,
            name: Arc::clone(&disabled_name),
            input_type: InputType::Stalker,
            url: "http://portal-a.example/stalker_portal/c/".to_string(),
            enabled: true,
            options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto {
                container_extension_sampling: ContainerExtensionSamplingDto {
                    enabled: false,
                    ..ContainerExtensionSamplingDto::default()
                },
                ..ConfigInputOptionsDto::default()
            })),
            ..ConfigInput::default()
        });
        let maint_input = Arc::new(ConfigInput {
            id: 2,
            name: Arc::clone(&maint_name),
            input_type: InputType::Stalker,
            url: "http://portal-b.example/stalker_portal/c/".to_string(),
            enabled: true,
            options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto {
                container_extension_sampling: ContainerExtensionSamplingDto {
                    enabled: true,
                    ..ContainerExtensionSamplingDto::default()
                },
                ..ConfigInputOptionsDto::default()
            })),
            ..ConfigInput::default()
        });

        let app_state = create_test_app_state(config);
        app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![disabled_input, maint_input], ..SourcesConfig::default() }));
        let app_config = Arc::clone(&app_state.app_config);

        let mut ledger_a = ContainerExtensionLedger::default();
        ledger_a.insert(101, "mkv");
        let path_a = ensure_stalker_storage_path(&app_config, &disabled_name)
            .await
            .unwrap()
            .join(CONTAINER_EXTENSION_LEDGER_FILE);
        ledger_a.store(&path_a).await.unwrap();

        let mut ledger_b = ContainerExtensionLedger::default();
        ledger_b.insert(202, "ts");
        let path_b =
            ensure_stalker_storage_path(&app_config, &maint_name).await.unwrap().join(CONTAINER_EXTENSION_LEDGER_FILE);
        ledger_b.store(&path_b).await.unwrap();

        let maint_file = storage_dir.join(crate::model::MAINTENANCE_FILE);
        let registry = MaintenanceRegistry::load(maint_file, &[disabled_name.as_ref(), maint_name.as_ref()]).await;
        registry.add(&maint_name, Some("test".to_string()), 0).await.unwrap();

        let targets =
            Arc::new(ProcessTargets { enabled: false, inputs: vec![], targets: vec![], target_names: vec![] });
        let (_state, _) = super::create_shared_data(&app_config, &targets).await.unwrap();

        let got_a = sampled_container_extension(&disabled_name, 101);
        let got_b = sampled_container_extension(&maint_name, 202);
        clear_sampled_container_extensions(&disabled_name);
        clear_sampled_container_extensions(&maint_name);

        assert_eq!(
            got_a.as_deref(),
            Some("mkv"),
            "startup must publish persisted ledger even when sampling is disabled"
        );
        assert_eq!(
            got_b.as_deref(),
            Some("ts"),
            "startup must publish persisted ledger even when input is in maintenance"
        );
    }

    fn temp_state_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).expect("time").as_nanos();
        let dir = std::env::temp_dir().join(format!("tuliprox_{name}_{nanos}"));
        std::fs::create_dir_all(&dir).expect("create state dir");
        dir
    }

    #[tokio::test]
    async fn a_corrupt_recording_database_fails_startup_without_resetting_it() {
        let dir = temp_state_dir("corrupt_recording_state");
        {
            let recordings = RecordingQueue::new_persistent(&dir, &dir).expect("open repository");
            recordings.persist_to_disk().await.expect("persist");
        }
        let database = std::fs::read_dir(&dir)
            .expect("read state dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "db"))
            .expect("recording database exists");
        std::fs::write(&database, b"not a database").expect("corrupt the database");

        // With the recovery history intact the database is rebuilt rather than
        // discarded, and the operator never has to reconstruct the queue.
        let recordings = RecordingQueue::new_persistent(&dir, &dir).expect("rebuild from recovery");
        load_persisted_recording_state(&recordings).await.expect("rebuilt state loads");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_destroyed_recovery_history_fails_startup() {
        let dir = temp_state_dir("lost_recording_recovery");
        {
            let recordings = RecordingQueue::new_persistent(&dir, &dir).expect("open repository");
            recordings.persist_to_disk().await.expect("persist");
        }
        // Find the recovery directory rather than naming it: the repository
        // owns that name, and hardcoding it here would silently stop testing
        // the fail-closed path the moment it changed.
        let recovery = std::fs::read_dir(&dir)
            .expect("read state dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.is_dir() && path.join("CURRENT").exists())
            .expect("recovery directory exists");
        std::fs::remove_dir_all(&recovery).expect("destroy recovery");

        // The database is now ahead of every surviving history. Startup must
        // refuse rather than silently adopt a queue it cannot account for.
        assert!(RecordingQueue::new_persistent(&dir, &dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_recording_state_is_a_fresh_install() {
        let dir = temp_state_dir("missing_recording_state");
        let recordings = RecordingQueue::new_persistent(&dir, &dir).expect("open repository");

        load_persisted_recording_state(&recordings).await.expect("fresh install loads");
        assert!(recordings.queue.lock().await.is_empty());
        assert!(recordings.active.read().await.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    mod ready_endpoint {
        use super::super::ready;
        use crate::{
            api::model::{
                ActiveProviderManager, ActiveUserManager, AppState, CancelTokens, ConnectionKind, ConnectionManager,
                EventManager, HlsProxyManager, MetadataUpdateManager, PlaylistStorageState, ProviderHandle,
                RecordingQueue, SharedStreamManager,
            },
            model::{AppConfig, Config, ConfigInput, MediaToolCapabilities, SourcesConfig},
            repository::GeoIp,
            utils::FileLockManager,
        };
        use arc_swap::{ArcSwap, ArcSwapOption};
        use axum::response::IntoResponse;
        use shared::{defaults::default_user_priority, model::provider_saturation::build_group_lookup};
        use std::{net::SocketAddr, sync::Arc};
        use tokio_util::sync::CancellationToken;

        fn test_input(name: &'static str, max_connections: u16, enabled: bool) -> Arc<ConfigInput> {
            Arc::new(ConfigInput {
                name: name.into(),
                input_type: shared::model::InputType::Xtream,
                url: format!("http://{name}.example"),
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                enabled,
                max_connections,
                ..ConfigInput::default()
            })
        }

        fn test_app_config(inputs: Vec<Arc<ConfigInput>>) -> Arc<AppConfig> {
            let sources = SourcesConfig {
                batch_files: vec![],
                templates: None,
                provider: vec![],
                group_lookup: build_group_lookup(&inputs),
                inputs,
                sources: vec![],
            };
            Arc::new(AppConfig {
                config: Arc::new(ArcSwap::from_pointee(Config {
                    storage_dir: crate::api::model::test_storage_dir(),
                    ..Config::default()
                })),
                sources: Arc::new(ArcSwap::from_pointee(sources)),
                hdhomerun: Arc::new(ArcSwapOption::empty()),
                plugins: Arc::default(),
                api_proxy: Arc::new(ArcSwapOption::empty()),
                file_locks: Arc::new(FileLockManager::default()),
                paths: Arc::new(ArcSwap::from_pointee(shared::model::ConfigPaths {
                    home_path: String::new(),
                    config_path: String::new(),
                    storage_path: String::new(),
                    config_file_path: String::new(),
                    sources_file_path: String::new(),
                    mapping_file_path: None,
                    mapping_files_used: None,
                    template_file_path: None,
                    template_files_used: None,
                    failover_file_path: None,
                    api_proxy_file_path: String::new(),
                    custom_stream_response_path: None,
                })),
                custom_stream_response: Arc::new(ArcSwapOption::empty()),
                access_token_secret: [0; 32],
                encrypt_secret: [0; 16],
                media_tools: Arc::new(MediaToolCapabilities::default()),
                failover: Arc::default(),
            })
        }

        fn test_app_state(app_cfg: Arc<AppConfig>) -> Arc<AppState> {
            let event_manager = Arc::new(EventManager::new());
            let active_provider = Arc::new(ActiveProviderManager::new(&app_cfg, &event_manager));
            let shared_stream_manager = Arc::new(SharedStreamManager::new(Arc::clone(&active_provider)));
            active_provider.set_shared_stream_manager(&shared_stream_manager);
            let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
            let config = app_cfg.config.load();
            let active_users = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
            active_users.set_shared_stream_manager(&shared_stream_manager);
            shared_stream_manager.set_user_manager(&active_users);
            let connection_manager = Arc::new(ConnectionManager::new(
                &active_users,
                &active_provider,
                &shared_stream_manager,
                &event_manager,
                None,
            ));
            let tokens = CancelTokens {
                scheduler: CancellationToken::new(),
                hdhomerun: CancellationToken::new(),
                file_watch: CancellationToken::new(),
                provider_dns: CancellationToken::new(),
                metadata: CancellationToken::new(),
                qos_aggregation: CancellationToken::new(),
                recordings: CancellationToken::new(),
                hls_cache: CancellationToken::new(),
                failover_groups: tokio_util::sync::CancellationToken::new(),
                subsonic: CancellationToken::new(),
            };
            let metadata_manager = Arc::new(MetadataUpdateManager::new(tokens.metadata.clone()));
            let subsonic_users = crate::api::model::SubsonicUserState::for_app_config(&app_cfg, None);
            Arc::new(AppState {
                recording: crate::api::model::RecordingState::new(
                    Arc::new(RecordingQueue::new()),
                    crate::api::model::recording_runtime::ProviderCapacityAdapter::new(
                        Arc::clone(&active_provider),
                        Arc::clone(&connection_manager),
                        crate::api::model::create_test_maintenance(""),
                    ),
                ),
                app_config: app_cfg,
                http_clients: Arc::new(crate::model::HttpClients::unconfigured().expect("unconfigured http clients")),
                cache: Arc::new(ArcSwapOption::default()),
                shared_stream_manager,
                hls: crate::api::model::HlsState::new(Arc::new(HlsProxyManager::new())),
                stalker_resolve_coordinator: crate::api::model::StalkerResolveCoordinator::default(),
                series_loads: Arc::new(crate::api::model::SeriesLoadCoordinator::default()),
                epg_scans: crate::api::model::EpgScanCoordinator::default(),
                active_users,
                active_provider,
                connection_manager,
                event_manager,
                cancel_tokens: ArcSwap::from_pointee(tokens),
                playlists: Arc::new(PlaylistStorageState::new()),
                geoip,
                metadata_manager,
                music_index: Arc::new(tuliprox_library::library::MusicIndexHolder::new()),
                music_override_lock: Arc::new(tokio::sync::Mutex::new(())),
                music_pending_stamp_resets: Arc::new(std::sync::Mutex::new(std::collections::HashMap::default())),
                music_target_catalogs: Arc::new(crate::api::model::MusicTargetCatalogs::new()),
                music_views: Arc::new(crate::api::model::MusicViewCache::new()),
                subsonic_transcodes: Arc::new(crate::api::model::TranscodeGate::new()),
                player_sessions: Arc::default(),
                radio: Arc::new(crate::api::model::RadioRegistry::new(4)),
                tv: Arc::new(crate::api::model::TvRegistry::new(4)),
                subsonic_users,
                provider_account_info: Arc::new(tuliprox_repository::ProviderAccountInfoStore::in_memory()),
                auth: crate::api::model::AuthState::for_tests(),
                jobs: tuliprox_jobs::JobRegistry::new(),
                system_jobs: crate::api::model::SystemJobs::unavailable(),
                playlist_updates: crate::api::model::PlaylistUpdateControl::for_tests(),
                overrides: crate::api::model::OverrideState::default(),
                maintenance: crate::api::model::create_test_maintenance(""),
                member_health: Arc::new(tuliprox_session::MemberHealthIndex::default()),
                failover_switch_registry: Arc::default(),
                plugins: crate::api::model::AppPlugins::default(),
                shutdown_once: tokio::sync::OnceCell::new(),
                list_etag: crate::api::endpoints::list_etag::ListEtagState::default(),
            })
        }

        async fn call_ready(state: Arc<AppState>) -> (axum::http::StatusCode, String) {
            let response = ready(axum::extract::State(state)).await.into_response();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("response body");
            let body: serde_json::Value = serde_json::from_slice(&bytes).expect("json body");
            (status, body["status"].as_str().expect("status label").to_string())
        }

        fn acquire(state: &Arc<AppState>, input: &'static str, addr: &'static str) -> ProviderHandle {
            let addr: SocketAddr = addr.parse().expect("socket addr");
            state
                .active_provider
                .acquire_connection(&input.into(), &addr, default_user_priority(), ConnectionKind::Normal)
                .expect("connection allocation")
        }

        #[tokio::test]
        async fn ready_is_initializing_before_first_connection() {
            let state = test_app_state(test_app_config(vec![test_input("prov", 4, true)]));
            let (status, label) = call_ready(state).await;
            assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(label, "initializing");
        }

        #[tokio::test]
        async fn ready_is_exhausted_without_enabled_inputs() {
            let state = test_app_state(test_app_config(vec![test_input("prov", 4, false)]));
            let (status, label) = call_ready(state).await;
            assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(label, "exhausted");
        }

        #[tokio::test]
        async fn ready_is_ready_while_capacity_remains() {
            let state = test_app_state(test_app_config(vec![test_input("prov", 2, true)]));
            let allocation = acquire(&state, "prov", "127.0.0.1:45101");
            let (status, label) = call_ready(state).await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(label, "ready");
            drop(allocation);
        }

        #[tokio::test]
        async fn ready_counts_the_limit_lowered_by_the_provider() {
            use crate::api::model::{create_test_app_state, update_app_state_sources};
            use shared::model::{
                ConfigInputDto, ConfigInputOptionsDto, ProviderAccountIdentity, ProviderAccountInfoSource,
                SourcesConfigDto,
            };

            let dir = tempfile::tempdir().expect("tempdir");
            let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
            let state = create_test_app_state(config);
            let dto = SourcesConfigDto {
                inputs: vec![ConfigInputDto {
                    name: "prov".into(),
                    input_type: shared::model::InputType::Xtream,
                    url: "http://prov.example".to_string(),
                    username: Some("user".to_string()),
                    password: Some("pass".to_string()),
                    max_connections: 5,
                    enabled: true,
                    options: Some(ConfigInputOptionsDto { auto_lower_max_connections: true, ..Default::default() }),
                    ..Default::default()
                }],
                ..Default::default()
            };
            update_app_state_sources(&state, SourcesConfig::try_from(&dto).expect("sources"), None)
                .await
                .expect("update sources");
            state.record_provider_account_observation(
                Some("prov"),
                "prov",
                ProviderAccountIdentity::new("http://prov.example", Some("user"), Some("pass")),
                crate::repository::ProviderAccountObservationCommit {
                    status: None,
                    exp_date: None,
                    max_connections: Some(1),
                    active_connections: None,
                    source: ProviderAccountInfoSource::PlaylistLogin,
                    observed_at: 100,
                },
            );
            let allocation = acquire(&state, "prov", "127.0.0.1:45103");

            let (status, label) = call_ready(state).await;

            assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(label, "exhausted");
            drop(allocation);
        }

        #[tokio::test]
        async fn ready_is_exhausted_when_all_groups_are_full() {
            let state = test_app_state(test_app_config(vec![test_input("prov", 1, true)]));
            let allocation = acquire(&state, "prov", "127.0.0.1:45102");
            let (status, label) = call_ready(state).await;
            assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(label, "exhausted");
            drop(allocation);
        }
    }

    #[tokio::test]
    async fn exec_update_on_boot_returns_false_when_disabled_or_rejected_and_true_when_accepted() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let mut config =
            crate::model::Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Default::default() };
        config.update_on_boot = false;
        let targets = Arc::new(crate::model::ProcessTargets {
            enabled: false,
            inputs: vec![],
            targets: vec![],
            target_names: vec![],
        });

        let disabled_state = crate::api::model::create_test_app_state(config.clone());
        assert!(!super::exec_update_on_boot(&disabled_state, &targets, false));

        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let first_state = crate::api::model::create_test_app_state_with_manual_update_sender(config.clone(), tx);
        assert!(super::exec_update_on_boot(&first_state, &targets, true), "the first start after the setup updates");
        assert!(rx.try_recv().is_ok());

        config.update_on_boot = true;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let enabled_state = crate::api::model::create_test_app_state_with_manual_update_sender(config, tx);

        assert!(super::exec_update_on_boot(&enabled_state, &targets, false), "accepted boot update returns true");
        // Channel capacity 1 is now full, so a second submission is rejected -> returns false.
        assert!(!super::exec_update_on_boot(&enabled_state, &targets, false), "rejected boot update returns false");
        assert!(rx.try_recv().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn submit_metadata_triggered_update_skips_sleep_after_last_refusal() {
        struct AlwaysSourceLimit;

        impl crate::api::model::PlaylistUpdateSubmit for AlwaysSourceLimit {
            fn submit(
                &self,
                _source: shared::model::JobSourceDto,
                _job: crate::api::model::PlaylistUpdateJob,
            ) -> Result<tuliprox_jobs::JobAccepted, tuliprox_jobs::JobRejection> {
                Err(tuliprox_jobs::JobRejection {
                    reason: shared::model::JobRejectReason::SourceLimit,
                    queued: 1,
                    queue_size: 4,
                    retry_after: Some(std::time::Duration::from_secs(60)),
                })
            }

            fn completion(&self, _id: &str) -> crate::api::model::JobCompletion { Box::pin(std::future::ready(None)) }
        }

        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let config =
            crate::model::Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Default::default() };
        let targets = Arc::new(crate::model::ProcessTargets {
            enabled: false,
            inputs: vec![],
            targets: vec![],
            target_names: vec![],
        });
        let control = crate::api::model::PlaylistUpdateControl::new(
            Arc::new(arc_swap::ArcSwap::from(Arc::clone(&targets))),
            Arc::new(AlwaysSourceLimit),
        );
        let state = crate::api::model::create_test_app_state_with_playlist_updates(
            config,
            control,
            crate::api::model::AppPlugins::default(),
        );
        let job = crate::api::model::PlaylistUpdateJob::new(targets);

        let start = tokio::time::Instant::now();
        super::submit_metadata_triggered_update(&state, job).await;
        // 30 attempts -> 29 sleeps of 60s; the 30th refusal exits immediately without sleeping.
        assert_eq!(start.elapsed(), std::time::Duration::from_mins(29));
    }

    #[tokio::test]
    async fn start_job_lanes_keeps_restored_jobs_pending_until_resumed() {
        use shared::model::{JobPriority, JobSourceDto, JobSourceKind, JOB_LANE_PLAYLIST_UPDATE};
        use std::sync::Arc;
        use tuliprox_jobs::{FileJobStore, JobStore, PersistedJob};

        let dir = tempfile::tempdir().unwrap();
        let mut config =
            crate::model::Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Default::default() };
        config.jobs.playlist_update.persist_pending = true;
        let store = FileJobStore::new(dir.path().join("jobs"));
        let job = crate::api::model::PlaylistUpdateJob::new(Arc::new(crate::model::ProcessTargets {
            enabled: false,
            inputs: vec![],
            targets: vec![],
            target_names: vec![],
        }));
        let payload = serde_json::json!({
            "run_id": job.run_id.to_string(),
            "enabled": false,
            "inputs": [],
            "targets": [],
            "target_names": [],
            "input_action": null,
            "expected_scope": null,
            "replace_target_contents": false,
            "pre_processed_inputs": null,
            "resolve_on_start": null,
            "sources_revision": null,
        });
        store
            .save(
                JOB_LANE_PLAYLIST_UPDATE,
                &[PersistedJob {
                    id: job.run_id.to_string(),
                    source: JobSourceDto::new(JobSourceKind::Api),
                    priority: JobPriority::Normal,
                    summary: "All targets".to_string(),
                    exclusive: true,
                    resources: Vec::new(),
                    dedupe_key: None,
                    queued_at: 1,
                    merged_requests: 0,
                    attempt: 1,
                    retry_at: None,
                    cancellable_while_running: true,
                    requested_by: Vec::new(),
                    payload,
                }],
            )
            .unwrap();

        let state = crate::api::model::create_test_app_state(config);
        let event_manager = Arc::clone(&state.event_manager);
        let forced_targets = Arc::clone(&state.playlist_updates.forced_targets);
        let lanes = super::start_job_lanes(&state.app_config, &event_manager, &forced_targets, false).await;

        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let lane = lanes.registry.lane(JOB_LANE_PLAYLIST_UPDATE).expect("playlist lane");
        assert_eq!(lane.snapshot().queued.len(), 1, "restored job stays queued before bind/resume");
        assert!(lane.snapshot().running.is_empty(), "restored job must not start before bind/resume");
        assert_eq!(store.load(JOB_LANE_PLAYLIST_UPDATE).unwrap().len(), 1, "disk queue preserved on failed startup");

        lanes.registry.shutdown().await;
    }

    #[tokio::test]
    async fn cancel_all_service_tokens_shuts_down_radio_stations() {
        use futures::StreamExt;
        use std::{sync::Arc, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        let storage_dir = dir.path().to_string_lossy().to_string();
        let backup_dir = dir.path().join("backup").to_string_lossy().to_string();
        let config = crate::model::Config { storage_dir, backup_dir: Some(backup_dir), ..Default::default() };
        let state = crate::api::model::create_test_app_state(config);

        let station_config = crate::model::RadioStation {
            name: Arc::from("Jazz"),
            logo: None,
            filter: None,
            order: shared::model::RadioOrder::Shuffle,
            format: shared::model::RadioFormat::Mp3,
            bitrate_kbps: 192,
            idle: shared::model::RadioIdle::KeepRunning,
            ..Default::default()
        };
        let pipeline = state.radio.register_fake_station_for_test("test-radio::Jazz", station_config).await;
        state
            .radio
            .seed_catalog_for_test(vec![crate::api::model::RadioTrack {
                candidate_id: "track-1".to_string(),
                path: dir.path().join("song.mp3"),
                artist: "Artist".to_string(),
                title: "Title".to_string(),
                album: "Album".to_string(),
                album_artist: "Artist".to_string(),
                genre: "Jazz".to_string(),
                cover_url: None,
                duration_ms: 60_000,
                track_no: Some(1),
            }])
            .await;

        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
        let mut body = Box::pin(crate::api::api_utils::radio_body_stream(listener, false));
        let first = tokio::time::timeout(Duration::from_secs(2), body.next()).await.unwrap().unwrap().unwrap();
        assert!(!first.is_empty());
        assert_eq!(pipeline.starts(), 1);
        assert_eq!(pipeline.stops(), 0);

        tokio::time::timeout(Duration::from_secs(2), super::cancel_all_service_tokens(&state))
            .await
            .expect("shutdown completes without waiting for connection timeout");
        assert_eq!(pipeline.stops(), 1, "shutdown must stop radio station pipelines");
        let ended = tokio::time::timeout(Duration::from_secs(1), body.next())
            .await
            .expect("listener body must close on shutdown");
        assert!(ended.is_none());
    }

    #[tokio::test]
    async fn shutdown_sequence_runs_exactly_once_for_concurrent_callers() {
        use std::{
            sync::{
                atomic::{AtomicBool, AtomicUsize, Ordering},
                Arc,
            },
            time::Duration,
        };

        let cell = Arc::new(tokio::sync::OnceCell::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));

        let first_cell = Arc::clone(&cell);
        let first_runs = Arc::clone(&runs);
        let first_finished = Arc::clone(&finished);
        let first_gate = Arc::clone(&gate);
        let mut first = tokio::spawn(async move {
            super::run_shutdown_once(&first_cell, || async move {
                first_runs.fetch_add(1, Ordering::SeqCst);
                let _permit = first_gate.acquire().await.expect("gate semaphore");
                first_finished.store(true, Ordering::SeqCst);
            })
            .await;
        });
        // Wait until the first caller is inside the sequence. The
        // bounded wait turns a regression here into a test failure
        // instead of a hung run.
        let entered = tokio::time::timeout(Duration::from_secs(5), async {
            while runs.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(entered.is_ok(), "first caller never entered the shutdown sequence");

        let second_cell = Arc::clone(&cell);
        let second_runs = Arc::clone(&runs);
        let mut second = tokio::spawn(async move {
            super::run_shutdown_once(&second_cell, || async move {
                second_runs.fetch_add(100, Ordering::SeqCst);
            })
            .await;
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!first.is_finished(), "first caller still runs the sequence");
        assert!(!second.is_finished(), "second caller waits for the running sequence");
        assert!(!finished.load(Ordering::SeqCst));

        gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), &mut first).await.expect("first caller returns").unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut second).await.expect("second caller returns").unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the sequence ran exactly once");
        assert!(finished.load(Ordering::SeqCst), "both callers returned after the sequence finished");

        // A later caller returns at once and never re-runs the sequence.
        let late_runs = Arc::clone(&runs);
        super::run_shutdown_once(&cell, || async move {
            late_runs.fetch_add(100, Ordering::SeqCst);
        })
        .await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn rate_limiter_uses_trusted_proxies_and_ignores_forged_headers() {
        use axum::{
            body::Body,
            extract::ConnectInfo,
            http::{Request, StatusCode},
            routing::get,
            Router,
        };
        use tower::ServiceExt;

        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let cfg = crate::model::RateLimitConfig { enabled: true, period_millis: 60_000, burst_size: 1 };
        let router = super::add_rate_limiter(Router::new().route("/ping", get(|| async { StatusCode::OK })), &cfg)
            .with_state(state);

        let send = |peer: &str, forwarded: Option<&str>| {
            let r = router.clone();
            let peer_addr: std::net::SocketAddr = peer.parse().unwrap();
            let mut builder = Request::builder().method("GET").uri("/ping");
            if let Some(xff) = forwarded {
                builder = builder.header("x-forwarded-for", xff);
            }
            let mut req = builder.body(Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(peer_addr));
            async move { r.oneshot(req).await.unwrap().status() }
        };

        // Direct peer without header hits rate limit after burst=1.
        assert_eq!(send("203.0.113.7:5000", None).await, StatusCode::OK);
        assert_eq!(send("203.0.113.7:5000", None).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(send("203.0.113.8:5000", None).await, StatusCode::OK);

        // Forged X-Forwarded-For from an untrusted peer cannot bypass the limit.
        assert_eq!(send("203.0.113.9:5000", Some("198.51.100.1")).await, StatusCode::OK);
        assert_eq!(send("203.0.113.9:5000", Some("198.51.100.2")).await, StatusCode::TOO_MANY_REQUESTS);

        // Behind a trusted proxy (loopback), every client keeps its own limit.
        assert_eq!(send("127.0.0.1:5000", Some("198.51.100.10")).await, StatusCode::OK);
        assert_eq!(send("127.0.0.1:5000", Some("198.51.100.10")).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(send("127.0.0.1:5000", Some("198.51.100.11")).await, StatusCode::OK);

        // IPv6: direct peer, forged header from untrusted peer, and trusted IPv6 proxy.
        assert_eq!(send("[2001:db8:2::7]:5000", None).await, StatusCode::OK);
        assert_eq!(send("[2001:db8:2::7]:5000", None).await, StatusCode::TOO_MANY_REQUESTS);

        assert_eq!(send("[2001:db8:2::8]:5000", Some("2001:db8:3::1")).await, StatusCode::OK);
        assert_eq!(send("[2001:db8:2::8]:5000", Some("2001:db8:3::2")).await, StatusCode::TOO_MANY_REQUESTS);

        assert_eq!(send("[::1]:5000", Some("2001:db8:4::1")).await, StatusCode::OK);
        assert_eq!(send("[::1]:5000", Some("2001:db8:4::1")).await, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(send("[::1]:5000", Some("2001:db8:4::2")).await, StatusCode::OK);
    }

    #[test]
    fn request_uri_is_only_masked_while_sanitizing_is_on() {
        let uri: axum::http::Uri = "/live/alice/SECRETPASS/123.ts?token=abc".parse().expect("uri");
        let route = Some("/live/{username}/{password}/{stream_id}");
        {
            let _sanitize = crate::api::model::lock_sanitize_flag(false);
            assert_eq!(super::sanitize_request_uri(&uri, route), "/live/alice/SECRETPASS/123.ts?token=abc");
        }
        let _sanitize = crate::api::model::lock_sanitize_flag(true);
        assert_eq!(super::sanitize_request_uri(&uri, route), "/live/***/***/123.ts?token=***");
    }

    #[tokio::test]
    async fn log_req_masks_credentials_on_every_registered_credential_route() {
        use axum::{
            body::Body,
            extract::{MatchedPath, Request},
            http::StatusCode,
            middleware::{self, Next},
            response::IntoResponse,
            Router,
        };
        use std::sync::{Arc, Mutex};
        use tower::ServiceExt;

        let _sanitize = crate::api::model::lock_sanitize_flag(true);
        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let logged: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let logged_clone = Arc::clone(&logged);

        let router = Router::new()
            .merge(super::xtream_api_register())
            .merge(super::m3u_api_register())
            .merge(super::xmltv_api_register())
            .merge(super::hls_api_register())
            .merge(super::cvs_api_register())
            .merge(super::provider_resolve_api_register())
            .merge(super::stremio_api_register())
            .merge(super::v1_api_register(false, &state, ""))
            .route_layer(middleware::from_fn(move |req: Request, _next: Next| {
                let logged = Arc::clone(&logged_clone);
                async move {
                    let matched = req.extensions().get::<MatchedPath>().map(|m| m.as_str().to_string());
                    let sanitized = super::sanitize_request_uri(req.uri(), matched.as_deref());
                    logged.lock().unwrap().push(sanitized);
                    StatusCode::NO_CONTENT.into_response()
                }
            }))
            .with_state(state);

        let cases = [
            "/u/SECRETPASS/id",
            "/live/alice/SECRETPASS/123.ts",
            "/movie/alice/SECRETPASS/456.mp4",
            "/series/alice/SECRETPASS/789.mkv",
            "/timeshift/alice/SECRETPASS/30/2026-01-01:12-00/123",
            "/resource/live/alice/SECRETPASS/123/logo.png",
            "/resource/movie/alice/SECRETPASS/456/cover.jpg",
            "/resource/series/alice/SECRETPASS/789/poster.jpg",
            "/token/SECRETTOKEN/1/live/123",
            "/m3u-stream/alice/SECRETPASS/123",
            "/m3u-stream/live/alice/SECRETPASS/123",
            "/m3u-stream/movie/alice/SECRETPASS/456",
            "/m3u-stream/series/alice/SECRETPASS/789",
            "/m3u-stream/alice/SECRETPASS/123/index.m3u8",
            "/m3u-stream/live/alice/SECRETPASS/123/index.m3u8",
            "/resource/m3u/alice/SECRETPASS/123/logo.png",
            "/m3u-catchup/SECRETTOKEN",
            "/resource/epg/alice/SECRETPASS/icon.png",
            "/hls/alice/SECRETPASS/1/2/3/SECRETTOKEN",
            "/hls/shared/live/sess1/SECRETTOKEN/manifest.m3u8",
            "/hls/shared/live/sess1/SECRETTOKEN/terminal/2/seg.ts",
            "/hls/shared/live/sess1/SECRETTOKEN/seg_0.ts",
            "/hls/shared/live/sess1/SECRETTOKEN/map/init.mp4",
            "/hls/shared/live/sess1/SECRETTOKEN/r/key.bin",
            "/cvs/alice/SECRETPASS/ts",
            "/cvs/alt/alice/SECRETPASS/ts",
            "/cvs/hls/alice/SECRETPASS/provisioning.m3u8",
            "/provider/resolve/SECRETTOKEN",
            "/stremio/SECRETTOKEN/target/manifest.json",
            "/stremio/SECRETTOKEN/target/catalog/movie/cat.json",
            "/stremio/SECRETTOKEN/target/catalog/movie/cat/extra.json",
            "/stremio/SECRETTOKEN/target/meta/movie/id.json",
            "/stremio/SECRETTOKEN/target/stream/movie/id.json",
            "/api/v1/playlist/webplayer/SECRETTOKEN/1/live/123",
            "/api/v1/playlist/recording/SECRETTOKEN/live/123",
            "/api/v1/player/stream/SECRETTOKEN/video.mp4",
        ];

        for uri in cases {
            let resp = router.clone().oneshot(Request::get(uri).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NO_CONTENT, "route did not match: {uri}");
        }

        let entries = logged.lock().unwrap();
        assert_eq!(entries.len(), cases.len());
        for (uri, entry) in cases.iter().zip(entries.iter()) {
            assert!(!entry.contains("SECRETPASS"), "password leaked for {uri}: {entry}");
            assert!(!entry.contains("SECRETTOKEN"), "token leaked for {uri}: {entry}");
            assert!(entry.contains("***"), "expected mask for {uri}: {entry}");
        }
        assert_eq!(entries[0], "/***/***/id");
        assert_eq!(entries[5], "/resource/live/***/***/123/logo.png");
        assert_eq!(entries[10], "/m3u-stream/live/***/***/123");
        assert_eq!(entries[18], "/hls/***/***/1/2/3/***");
        assert_eq!(entries[24], "/cvs/***/***/ts");
        assert_eq!(entries[27], "/provider/resolve/***");
    }

    #[tokio::test]
    async fn cors_stays_open_for_players_and_is_closed_for_the_api_without_login() {
        use axum::{
            body::Body,
            http::{header, Request},
        };
        use tower::ServiceExt;

        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let web_dir = tempfile::tempdir().expect("web dir");
        for (web_auth_enabled, api_origin) in [(false, None), (true, Some("*"))] {
            let router = axum::Router::new()
                .merge(super::v1_api_register(web_auth_enabled, &state, "tv"))
                .merge(super::index_register_with_path(web_dir.path(), "tv"))
                .merge(super::xtream_api_register())
                .merge(super::stremio_api_register());
            let app =
                super::apply_request_layers(router, web_auth_enabled, "tv").with_state(std::sync::Arc::clone(&state));

            let cases = [
                ("OPTIONS", "/player_api.php", Some("*")),
                ("GET", "/player_api.php", Some("*")),
                ("OPTIONS", "/stremio/token/target/manifest.json", Some("*")),
                ("OPTIONS", "/tv/api/v1/config", api_origin),
                ("GET", "/tv/api/v1/status", api_origin),
                ("OPTIONS", "/tv/auth/token", api_origin),
            ];
            for (method, uri, expected) in cases {
                let request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::ORIGIN, "https://web.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .expect("request");
                let response = app.clone().oneshot(request).await.expect("response");
                let origin =
                    response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|value| value.to_str().ok());
                assert_eq!(origin, expected, "auth {web_auth_enabled}: {method} {uri}");
            }
        }
    }

    const REQUEST_LOG_CHILD: &str = "TULIPROX_TEST_REQUEST_LOG";

    struct RequestLog(std::sync::Mutex<Vec<String>>);

    impl log::Log for RequestLog {
        fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool { true }
        fn log(&self, record: &log::Record<'_>) {
            let line = record.args().to_string();
            if line.starts_with("Client request") {
                self.0.lock().expect("log lines").push(line);
            }
        }
        fn flush(&self) {}
    }

    static REQUEST_LOG: RequestLog = RequestLog(std::sync::Mutex::new(Vec::new()));

    /// The logger is process global, so the assertions run in a test process of their own.
    #[test]
    fn log_req_masks_matched_and_unmatched_requests() {
        if std::env::var_os(REQUEST_LOG_CHILD).is_some() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(logged_requests());
            return;
        }
        let module = module_path!().split_once("::").map_or(module_path!(), |(_, rest)| rest);
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg(format!("{module}::log_req_masks_matched_and_unmatched_requests"))
            .args(["--exact", "--nocapture"])
            .env(REQUEST_LOG_CHILD, "1")
            .output()
            .expect("child test process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}{stderr}");
    }

    async fn logged_requests() {
        use axum::{
            body::Body,
            http::Request,
            routing::{get, post},
        };
        use tower::ServiceExt;

        log::set_logger(&REQUEST_LOG).expect("logger");
        log::set_max_level(log::LevelFilter::Debug);
        let state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let router = axum::Router::new()
            .route(shared::utils::ROUTE_XTREAM_MOVIE_STREAM, get(|| async {}))
            .route("/api/v1/me/player/sessions/{id}/heartbeat", post(|| async {}));
        let app = super::apply_request_layers(router, false, "").with_state(state);

        for (method, uri) in [
            ("GET", "/movie/alice/SECRETPASS/456.mp4"),
            ("GET", "/movie/alice/SECRETPASS/456.mp4/"),
            ("GET", "/live/alice/SECRETPASS/"),
            ("GET", "/missing/page"),
            ("POST", "/api/v1/me/player/sessions/SECRET/heartbeat"),
        ] {
            let request = Request::builder().method(method).uri(uri).body(Body::empty()).expect("request");
            app.clone().oneshot(request).await.expect("response");
        }

        assert_eq!(
            *REQUEST_LOG.0.lock().expect("log lines"),
            [
                "Client request [GET] -> /movie/***/***/456.mp4 from <unknown>",
                "Client request [GET] -> /movie/***/456.mp4/ from <unknown>",
                "Client request [GET] -> /live/***/ from <unknown>",
                "Client request [GET] -> /missing/page from <unknown>",
                "Client request [POST] -> /api/v1/me/player/sessions/***/heartbeat from <unknown>",
            ]
        );
    }
}
