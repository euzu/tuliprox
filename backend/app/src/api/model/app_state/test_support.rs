use super::{AppState, AuthState, CancelTokens, HlsState, PlaylistUpdateControl};
use crate::{
    api::model::{
        ActiveProviderManager, ActiveUserManager, ConnectionManager, EventManager, PlaylistStorageState,
        RecordingQueue, SharedStreamManager,
    },
    model::{AppConfig, Config, SourcesConfig},
    repository::GeoIp,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use std::sync::Arc;
use tuliprox_hls::api::HlsProxyManager;
use tuliprox_metadata::manager::MetadataUpdateManager;

static SANITIZE_FLAG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Holds the process-global sanitization setting for one test and restores it on drop.
pub struct SanitizeFlagTestGuard {
    previous: bool,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Drop for SanitizeFlagTestGuard {
    fn drop(&mut self) { shared::utils::set_sanitize_sensitive_info(self.previous); }
}

/// Serializes tests that set or depend on the sanitization setting and sets it to `enabled`.
pub fn lock_sanitize_flag(enabled: bool) -> SanitizeFlagTestGuard {
    let lock = SANITIZE_FLAG_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let previous = shared::utils::is_sanitize_sensitive_info_enabled();
    shared::utils::set_sanitize_sensitive_info(enabled);
    SanitizeFlagTestGuard { previous, _lock: lock }
}

/// A current-thread runtime and a count of the threads it has started. It has no
/// worker threads, so each one is a blocking-pool thread: a test sees that code
/// ran `spawn_blocking` when the count grows.
///
/// # Panics
/// When the runtime cannot be built.
pub fn counting_runtime() -> (tokio::runtime::Runtime, Arc<std::sync::atomic::AtomicUsize>) {
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&started);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .build()
        .expect("test runtime");
    (runtime, started)
}

/// A plugin system holding the UI-only plugin `demo`, whose settings schema
/// `config-schema.json` is a file in the package.
///
/// # Panics
/// When the package cannot be written or the plugin system does not load.
#[cfg(feature = "plugins")]
pub fn create_test_plugin_system(root: &std::path::Path) -> tuliprox_plugins::PluginSystem {
    let dir = root.join("plugins").join("demo");
    std::fs::create_dir_all(&dir).expect("plugin dir");
    std::fs::write(
        dir.join("manifest.yml"),
        "id: demo\nname: Demo\nversion: 1.0.0\napi_version: 1\nui:\n  config_section:\n    schema: config-schema.json\n",
    )
    .expect("manifest");
    std::fs::write(dir.join("config-schema.json"), r#"{"type":"object"}"#).expect("schema");
    let config = tuliprox_core::model::PluginsConfig {
        enabled: true,
        directory: root.join("plugins").to_string_lossy().to_string(),
        ..tuliprox_core::model::PluginsConfig::default()
    };
    let services = tuliprox_plugins::PluginServices::new(reqwest::Client::new(), root.join("data"));
    tuliprox_plugins::PluginSystem::load(&config, services).expect("load").expect("plugins are enabled")
}

/// A `job.changed` event for one waiting playlist update, for tests that need a
/// sample of every event kind.
pub fn sample_job_changed_event() -> crate::api::model::EventMessage {
    use shared::model::{JobChange, JobEventDto};
    crate::api::model::EventMessage::JobChanged(Arc::new(JobEventDto {
        change: JobChange::Queued,
        job: sample_job_changed_event_job(),
    }))
}

/// One waiting playlist update job, for tests that need a `JobDto`.
pub fn sample_job_changed_event_job() -> shared::model::JobDto {
    use shared::model::{JobDto, JobPriority, JobSourceDto, JobSourceKind, JobState, JOB_LANE_PLAYLIST_UPDATE};
    JobDto {
        id: "job-1".to_string(),
        lane: JOB_LANE_PLAYLIST_UPDATE.to_string(),
        state: JobState::Queued,
        source: JobSourceDto::new(JobSourceKind::Api),
        priority: JobPriority::Normal,
        summary: "Update news".to_string(),
        resources: vec!["target:news".to_string()],
        exclusive: false,
        position: Some(1),
        queued_at: 0,
        started_at: None,
        finished_at: None,
        expires_at: None,
        wait_ms: None,
        run_ms: None,
        cancel_requested: false,
        cancellable: true,
        merged_requests: 0,
        requested_by: Vec::new(),
        attempt: 1,
        retry_at: None,
        timed_out: false,
        retries_exhausted: false,
        retryable: false,
        progress: None,
        error: None,
        result: None,
    }
}

/// A job that waited too long, for the event taxonomy tests.
pub fn sample_job_alert() -> shared::model::JobAlertDto {
    shared::model::JobAlertDto {
        reason: shared::model::JobAlertReason::WaitedTooLong,
        lane: shared::model::JOB_LANE_PLAYLIST_UPDATE.to_string(),
        job_id: "job-1".to_string(),
        summary: "Update news".to_string(),
        attempt: 1,
        after_secs: 600,
        error: None,
    }
}

pub fn create_test_app_state(config: Config) -> Arc<AppState> {
    create_test_app_state_with_playlist_updates(
        config,
        PlaylistUpdateControl::for_tests(),
        super::AppPlugins::default(),
    )
}

pub fn create_test_app_state_with_plugins(config: Config, plugins: super::AppPlugins) -> Arc<AppState> {
    create_test_app_state_with_playlist_updates(config, PlaylistUpdateControl::for_tests(), plugins)
}

/// Like [`create_test_app_state`], with a manual update channel whose receiver the test keeps.
pub fn create_test_app_state_with_manual_update_sender(
    config: Config,
    manual_update_sender: tokio::sync::mpsc::Sender<super::PlaylistUpdateJob>,
) -> Arc<AppState> {
    create_test_app_state_with_playlist_updates(
        config,
        PlaylistUpdateControl::for_tests_with_sender(manual_update_sender),
        super::AppPlugins::default(),
    )
}

/// `Config::update_runtime` points the process-wide temp dir at the storage dir of the loaded config. A test that
/// reloads the config would leave every later `tempfile` of the test process pointing into its own, already removed,
/// storage dir. Every test state is created through this module, so the override is switched off before the first one.
fn disable_temp_dir_override() {
    static DISABLED: std::sync::Once = std::sync::Once::new();
    DISABLED.call_once(|| std::env::set_var("TULIPROX_DISABLE_TEMP_DIR_OVERRIDE", "1"));
}

/// Like [`create_test_app_state`], with the maintenance lanes (library scan,
/// `GeoIP`, `IMDb`, plugin tasks) running and bound to the state, so an endpoint
/// that hands its work to one of them gets it done.
pub async fn create_test_app_state_with_unbound_system_jobs(config: Config) -> (Arc<AppState>, super::AppStateBinding) {
    disable_temp_dir_override();
    let app_config = test_app_config(config);
    let event_manager = Arc::new(EventManager::new());
    let binding = super::AppStateBinding::default();
    let system_jobs = super::SystemJobs::start(&app_config, &event_manager, &binding).await;
    let app_state = build_test_app_state(
        app_config,
        event_manager,
        PlaylistUpdateControl::for_tests(),
        super::AppPlugins::default(),
        system_jobs,
    );
    app_state.system_jobs.register(&app_state.jobs);
    (app_state, binding)
}

pub async fn create_test_app_state_with_system_jobs(config: Config) -> Arc<AppState> {
    let (app_state, binding) = create_test_app_state_with_unbound_system_jobs(config).await;
    binding.bind(&app_state);
    app_state
}

/// A test state whose playlist update lane really runs updates: `sources` are the configured
/// sources, and the lane starts with the settings of `config.jobs.playlist_update`. Returns the
/// lane's queue too, for tests that cancel or inspect jobs.
pub async fn create_test_app_state_with_playlist_lane(
    config: Config,
    sources: SourcesConfig,
) -> (Arc<AppState>, Arc<super::PlaylistUpdateQueue>) {
    disable_temp_dir_override();
    let app_config = test_app_config(config);
    app_config.sources.store(Arc::new(sources));
    let event_manager = Arc::new(EventManager::new());
    let binding = super::AppStateBinding::default();
    let forced_targets = Arc::new(ArcSwap::from_pointee(tuliprox_core::model::ProcessTargets {
        enabled: false,
        inputs: Vec::new(),
        targets: Vec::new(),
        target_names: Vec::new(),
    }));
    let queue =
        Arc::new(super::start_playlist_update_lane(&app_config, &event_manager, &binding, &forced_targets).await);
    let submit: Arc<dyn super::PlaylistUpdateSubmit> = queue.clone();
    let app_state = build_test_app_state(
        app_config,
        event_manager,
        PlaylistUpdateControl::new(forced_targets, submit),
        super::AppPlugins::default(),
        super::SystemJobs::unavailable(),
    );
    binding.bind(&app_state);
    (app_state, queue)
}

pub fn create_test_app_state_with_playlist_updates(
    config: Config,
    playlist_updates: PlaylistUpdateControl,
    plugins: super::AppPlugins,
) -> Arc<AppState> {
    disable_temp_dir_override();
    build_test_app_state(
        test_app_config(config),
        Arc::new(EventManager::new()),
        playlist_updates,
        plugins,
        super::SystemJobs::unavailable(),
    )
}

fn test_app_config(mut config: Config) -> Arc<AppConfig> {
    if config.storage_dir.trim().is_empty() {
        config.storage_dir = test_storage_dir();
    }
    Arc::new(AppConfig {
        config: Arc::new(ArcSwap::from_pointee(config)),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(crate::utils::FileLockManager::default()),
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
        custom_stream_response: Arc::new(ArcSwapOption::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: Arc::new(crate::model::MediaToolCapabilities::new()),
        failover: Arc::default(),
    })
}

fn build_test_app_state(
    app_config: Arc<AppConfig>,
    event_manager: Arc<EventManager>,
    playlist_updates: PlaylistUpdateControl,
    plugins: super::AppPlugins,
    system_jobs: super::SystemJobs,
) -> Arc<AppState> {
    let provider_account_info = Arc::new(tuliprox_repository::ProviderAccountInfoStore::open_or_in_memory(
        &app_config.config.load().storage_dir,
    ));
    if let Err(err) = provider_account_info.prune_for_sources(&app_config.sources) {
        log::warn!("Could not prune provider account info store in test setup: {err}");
    }
    let active_provider = Arc::new(ActiveProviderManager::new(&app_config, &event_manager));
    active_provider.bind_event_manager(&event_manager);
    active_provider.bind_provider_account_info(&provider_account_info, &app_config);
    let shared_stream_manager = Arc::new(SharedStreamManager::new(Arc::clone(&active_provider)));
    active_provider.set_shared_stream_manager(&shared_stream_manager);

    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let loaded_config = app_config.config.load();
    let active_users = Arc::new(ActiveUserManager::new(&loaded_config, &geoip, &event_manager));
    active_users.set_shared_stream_manager(&shared_stream_manager);
    shared_stream_manager.set_user_manager(&active_users);
    let cleanup_capacity = loaded_config
        .reverse_proxy
        .as_ref()
        .and_then(|reverse_proxy| reverse_proxy.stream.as_ref())
        .map_or_else(shared::defaults::default_cleanup_queue_capacity, |stream| stream.cleanup_queue_capacity);
    drop(loaded_config);
    let connection_manager = Arc::new(ConnectionManager::new_with_capacity(
        &active_users,
        &active_provider,
        &shared_stream_manager,
        &event_manager,
        None,
        cleanup_capacity,
    ));
    let tokens = CancelTokens::default();
    let metadata_manager = Arc::new(MetadataUpdateManager::new(tokens.metadata.clone()));

    let maintenance = super::create_test_maintenance(&app_config.config.load().storage_dir);
    let subsonic_users = crate::api::model::SubsonicUserState::for_app_config(&app_config, None);
    Arc::new(AppState {
        app_config,
        http_clients: Arc::new(crate::model::HttpClients::unconfigured().expect("unconfigured http clients")),
        cache: Arc::new(ArcSwapOption::default()),
        shared_stream_manager,
        hls: HlsState::new(Arc::new(HlsProxyManager::new())),
        stalker_resolve_coordinator: crate::api::model::StalkerResolveCoordinator::default(),
        series_loads: Arc::new(crate::api::model::SeriesLoadCoordinator::default()),
        epg_scans: crate::api::model::EpgScanCoordinator::default(),
        active_users,
        recording: crate::api::model::RecordingState::new(
            Arc::new(RecordingQueue::new()),
            crate::api::model::recording_runtime::ProviderCapacityAdapter::new(
                Arc::clone(&active_provider),
                Arc::clone(&connection_manager),
                Arc::clone(&maintenance),
            ),
        ),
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
        provider_account_info,
        auth: AuthState::for_tests(),
        playlist_updates,
        jobs: tuliprox_jobs::JobRegistry::new(),
        system_jobs,
        overrides: crate::api::model::OverrideState::default(),
        maintenance,
        member_health: Arc::new(tuliprox_session::MemberHealthIndex::default()),
        failover_switch_registry: Arc::default(),
        plugins,
        shutdown_once: tokio::sync::OnceCell::new(),
        list_etag: crate::api::endpoints::list_etag::ListEtagState::default(),
    })
}

/// A fresh storage directory for one test state. The directory
/// lives in the system temp area and stays alive for the process,
/// so a test store can never write below the repository when its
/// config carries no storage dir.
///
/// # Panics
/// When the temp directory cannot be created.
pub fn test_storage_dir() -> String {
    let dir = tempfile::TempDir::new().expect("test storage dir");
    let path = dir.path().to_string_lossy().into_owned();
    std::mem::forget(dir);
    path
}

/// A maintenance registry for tests: persisted under the configured storage dir,
/// or in memory only, so a test never writes into the working directory.
pub fn create_test_maintenance(storage_dir: &str) -> Arc<crate::model::MaintenanceRegistry> {
    if storage_dir.is_empty() {
        return Arc::new(crate::model::MaintenanceRegistry::in_memory());
    }
    Arc::new(crate::model::MaintenanceRegistry::new(
        std::path::PathBuf::from(storage_dir).join(crate::model::MAINTENANCE_FILE),
    ))
}
