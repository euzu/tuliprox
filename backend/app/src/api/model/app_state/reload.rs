use super::{
    change_detection::{TargetCacheState, TargetChanges, TargetStatus, UpdateChanges, UpdateChangesFlags},
    create_cache, reload_http_clients_with_sources, reload_proxy_assignments, AppState, CancelTokens,
};
use crate::{
    api::{
        model::{load_target_into_memory_cache, recording_rule_scheduler::spawn_recording_rule_scheduler},
        tasks::{exec_config_watch, exec_scheduler},
    },
    model::{Config, ProcessTargets, SourcesConfig},
    repository::{get_geoip_path, get_imdb_ratings_path, GeoIp},
    utils::reload_logger,
};
use log::{error, info};
use shared::{error::TuliproxError, model::WebAuthConfigDto};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use tuliprox_dvr::recording::recording_transfer::{resume_recording_worker_if_needed, spawn_recording_services};
use tuliprox_session::{
    provider_dns_manager::exec_provider_dns, qos_aggregation_manager::exec_qos_aggregation_with_listener,
};

macro_rules! cancel_service {
    ($field: ident, $flag:expr, $changes:expr, $cancel_tokens:expr) => {
        if $changes.flags.contains($flag) {
            $cancel_tokens.$field.cancel();
            CancellationToken::default()
        } else {
            $cancel_tokens.$field.clone()
        }
    };
}

async fn update_target_caches(app_state: &Arc<AppState>, target_changes: Option<&HashMap<String, TargetChanges>>) {
    if let Some(target_changes) = target_changes {
        let mut to_remove = Vec::new();
        for target in target_changes.values() {
            match target.status {
                TargetStatus::Old => {
                    app_state.music_target_catalogs.remove(&target.name);
                    app_state.music_views.remove(&target.name);
                    to_remove.push(target.name.clone());
                }
                TargetStatus::New // Normally, a new target shouldn't require any updates, but attempting to load it does no harm.
                | TargetStatus::Keep => {
                    // A kept target that lost its music output or
                    // input keeps no cached catalog or view: the
                    // empty-view path never overwrites its entry.
                    if !app_state.app_config.target_has_music(&target.name) {
                        app_state.music_target_catalogs.remove(&target.name);
                        app_state.music_views.remove(&target.name);
                    }
                    match target.cache_status {
                        TargetCacheState::UnchangedFalse | TargetCacheState::UnchangedTrue => {} // skip this
                        TargetCacheState::ChangedToTrue => {
                            load_target_into_memory_cache(&app_state.app_config, &app_state.playlists, &target.target).await;
                        }
                        TargetCacheState::ChangedToFalse => {
                            to_remove.push(target.name.clone());
                        }
                    }
                }
            }
        }
        if !to_remove.is_empty() {
            for name in to_remove {
                app_state.playlists.remove_target(&name).await;
            }
        }
    }
}

pub async fn update_app_state_config(app_state: &Arc<AppState>, config: Config) -> Result<(), TuliproxError> {
    update_app_state_config_with_sources(app_state, config, None).await
}

pub async fn update_app_state_config_with_sources(
    app_state: &Arc<AppState>,
    config: Config,
    sources_override: Option<&SourcesConfig>,
) -> Result<(), TuliproxError> {
    let updates = app_state.set_config_with_sources(config, sources_override).await?;
    apply_job_settings(app_state);
    app_state.radio.sync(app_state).await;
    app_state.radio.bind_app_state(app_state).await;
    if tuliprox_core::model::TV_CHANNELS_ENABLED {
        app_state.tv.sync(app_state).await;
        app_state.tv.bind_app_state(app_state).await;
    }
    restart_services(app_state, &updates);
    if updates.flags.contains(UpdateChangesFlags::MusicIndex) {
        app_state.spawn_music_index_rebuild();
    }
    Ok(())
}

/// Hands every job lane its settings from the current config. Takes effect at
/// once: a higher parallel limit starts waiting jobs, a smaller queue refuses
/// new ones, and no waiting or running job is dropped.
fn apply_job_settings(app_state: &AppState) {
    let config = app_state.app_config.config.load_full();
    for (name, lane_config) in config.jobs.lanes() {
        if let Some(lane) = app_state.jobs.lane(name) {
            let settings = super::effective_lane_settings(&config, name, lane_config);
            if lane.settings() != settings {
                log::info!("Applying new settings to job lane {name}: {settings:?}");
                lane.reconfigure(settings);
            }
        }
    }
}

pub async fn update_app_state_sources(
    app_state: &Arc<AppState>,
    sources: SourcesConfig,
    prevalidated_targets: Option<Arc<ProcessTargets>>,
) -> Result<(), TuliproxError> {
    update_app_state_sources_with_proxy_reload(app_state, sources, prevalidated_targets, true).await
}

pub async fn update_app_state_sources_with_proxy_reload(
    app_state: &Arc<AppState>,
    sources: SourcesConfig,
    prevalidated_targets: Option<Arc<ProcessTargets>>,
    reload_proxies: bool,
) -> Result<(), TuliproxError> {
    // Before any state changes, so a rejected reload leaves everything as it was. Only references this
    // reload introduces are rejected; one a deleted or disabled plugin already broke is carried over.
    crate::api::model::validate_new_plugin_refs(&app_state.plugins, &app_state.app_config.sources.load(), &sources)?;
    let targets = if let Some(prevalidated) = prevalidated_targets {
        prevalidated
    } else {
        let targets = sources.validate_targets(Some(&app_state.playlist_updates.forced_targets.load().target_names))?;
        Arc::new(targets)
    };
    app_state.playlist_updates.forced_targets.store(targets);
    let updates = app_state.set_sources_with_proxy_reload(sources, reload_proxies)?;
    app_state.playlist_updates.queue.sources_changed();
    let known = app_state.known_input_names();
    let known: Vec<&str> = known.iter().map(AsRef::as_ref).collect();
    if let Err(err) = app_state.publish_maintenance(app_state.maintenance.retain_known(&known).await) {
        // The reload itself succeeded; a stale entry only matches an input that no longer exists.
        error!("Could not persist pruned maintenance state: {err}");
    }
    update_target_caches(app_state, updates.targets.as_ref()).await;
    app_state.radio.sync(app_state).await;
    app_state.radio.bind_app_state(app_state).await;
    if tuliprox_core::model::TV_CHANNELS_ENABLED {
        app_state.tv.sync(app_state).await;
        app_state.tv.bind_app_state(app_state).await;
    }
    restart_services(app_state, &updates);
    if updates.flags.contains(UpdateChangesFlags::MusicIndex) {
        app_state.spawn_music_index_rebuild();
    }
    Ok(())
}

fn restart_services(app_state: &Arc<AppState>, changes: &UpdateChanges) {
    if !changes.modified() {
        return;
    }
    cancel_services(app_state, changes);
    start_services(app_state, changes);
}

fn cancel_services(app_state: &Arc<AppState>, changes: &UpdateChanges) {
    if !changes.modified() {
        return;
    }
    if changes.flags.contains(UpdateChangesFlags::Downloads) {
        app_state.recording.queue.request_worker_restart();
    }
    let cancel_tokens = app_state.cancel_tokens.load();

    let scheduler = cancel_service!(scheduler, UpdateChangesFlags::Scheduler, changes, cancel_tokens);
    let hdhomerun = cancel_service!(hdhomerun, UpdateChangesFlags::Hdhomerun, changes, cancel_tokens);
    let file_watch = cancel_service!(file_watch, UpdateChangesFlags::FileWatch, changes, cancel_tokens);
    let provider_dns = cancel_service!(provider_dns, UpdateChangesFlags::ProviderDns, changes, cancel_tokens);
    let metadata = if changes.flags.contains(UpdateChangesFlags::Metadata) {
        let token = CancellationToken::new();
        app_state.metadata_manager.rotate_cancel_token(token.clone());
        token
    } else {
        cancel_tokens.metadata.clone()
    };
    let qos_aggregation = cancel_service!(qos_aggregation, UpdateChangesFlags::QosAggregation, changes, cancel_tokens);
    let recordings = cancel_service!(recordings, UpdateChangesFlags::Downloads, changes, cancel_tokens);

    let tokens = CancelTokens {
        scheduler,
        hdhomerun,
        file_watch,
        provider_dns,
        metadata,
        qos_aggregation,
        recordings,
        hls_cache: cancel_tokens.hls_cache.clone(),
        failover_groups: cancel_tokens.failover_groups.clone(),
        subsonic: cancel_tokens.subsonic.clone(),
    };

    app_state.cancel_tokens.store(Arc::new(tokens));
}

fn start_services(app_state: &Arc<AppState>, changes: &UpdateChanges) {
    if !changes.modified() {
        return;
    }
    if changes.flags.contains(UpdateChangesFlags::Scheduler) {
        exec_scheduler(app_state, &app_state.cancel_tokens.load().scheduler);
    }

    if changes.flags.contains(UpdateChangesFlags::Hdhomerun) && app_state.app_config.api_proxy.load().is_some() {
        let mut infos = Vec::new();
        crate::api::main_api::start_hdhomerun(
            &app_state.app_config,
            app_state,
            &mut infos,
            &app_state.cancel_tokens.load().hdhomerun,
        );
    }

    if changes.flags.contains(UpdateChangesFlags::FileWatch) {
        exec_config_watch(app_state, &app_state.cancel_tokens.load().file_watch);
    }

    if changes.flags.contains(UpdateChangesFlags::ProviderDns) {
        exec_provider_dns(&app_state.app_config, &app_state.cancel_tokens.load().provider_dns);
    }
    if changes.flags.contains(UpdateChangesFlags::QosAggregation) {
        exec_qos_aggregation_with_listener(
            &app_state.app_config,
            &app_state.cancel_tokens.load().qos_aggregation,
            Some(Arc::new(super::AppQosAggregationListener { member_health: Arc::clone(&app_state.member_health) })),
        );
        let history_cfg =
            app_state.app_config.config.load().reverse_proxy.as_ref().and_then(|rp| rp.stream_history.clone());
        let connection_manager = Arc::clone(&app_state.connection_manager);
        tokio::spawn(async move {
            connection_manager.reload_history_writer(history_cfg.as_ref()).await;
        });
    }
    if changes.flags.contains(UpdateChangesFlags::Downloads) {
        spawn_recording_services(&app_state.recording_ctx(), &app_state.cancel_tokens.load().recordings);
        spawn_recording_rule_scheduler(&app_state.recording_ctx(), &app_state.cancel_tokens.load().recordings);
        let config = app_state.app_config.config.load();
        if let Some(download_cfg) = config.recording().cloned() {
            let app_state = Arc::clone(app_state);
            tokio::spawn(async move {
                for _ in 0..50 {
                    if !app_state.recording.queue.workers_running().await {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if let Err(err) = resume_recording_worker_if_needed(&app_state.recording_ctx(), &download_cfg).await {
                    error!("Failed to resume recordings after hot reload: {err}");
                }
            });
        }
    }
}

impl AppState {
    #[cfg(test)]
    pub(in crate::api::model) async fn set_config(&self, config: Config) -> Result<UpdateChanges, TuliproxError> {
        self.set_config_with_sources(config, None).await
    }

    pub(in crate::api::model) async fn set_config_with_sources(
        &self,
        config: Config,
        sources_override: Option<&SourcesConfig>,
    ) -> Result<UpdateChanges, TuliproxError> {
        let current_config = self.app_config.config.load();
        let current_web_auth =
            current_config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).map(WebAuthConfigDto::from);
        let new_web_auth = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).map(WebAuthConfigDto::from);
        if current_web_auth != new_web_auth {
            return Err(TuliproxError::ConfigWebUi("web auth changes require a server restart".to_string()));
        }
        let old_storage_dir = current_config.storage_dir.clone();
        let old_imdb_url = current_config.metadata_update.as_ref().map(|m| m.imdb.url.clone());
        let new_imdb_url = config.metadata_update.as_ref().map(|m| m.imdb.url.clone());
        let imdb_url_changed = old_imdb_url != new_imdb_url;
        drop(current_config);
        let changes = self.detect_changes_for_config(&config);
        let log_dto = config.log.as_ref().map(shared::model::LogConfigDto::from);
        config.update_runtime();

        let use_geoip = config.is_geoip_enabled();
        let use_imdb = config.is_imdb_enabled();
        let storage_dir = config.storage_dir.clone();

        self.active_users.update_config(&config);
        self.member_health
            .set_policy(tuliprox_session::failover_group::CircuitPolicy::from(&config.failover_groups.circuit));
        let history_filter = config
            .reverse_proxy
            .as_ref()
            .and_then(|reverse_proxy| reverse_proxy.stream_history.as_ref())
            .and_then(|history| history.filter.clone());
        self.app_config.set_config(config)?;
        self.connection_manager.set_history_filter(history_filter);
        reload_logger(log_dto.as_ref());
        if old_storage_dir != storage_dir {
            if let Err(err) = self.provider_account_info.reopen(&storage_dir) {
                error!("Could not reopen provider account info store at '{storage_dir}': {err}");
            } else if let Err(err) = self.provider_account_info.prune_for_sources(&self.app_config.sources) {
                error!("Could not prune reopened provider account info store: {err}");
            }
        }
        self.active_provider.update_config(&self.app_config);
        self.hls.proxy.update_config(&self.app_config).await;
        self.update_config(sources_override).await?;
        crate::api::model::reload_plugins(&self.plugins, &self.app_config).await;
        // The plugin config is applied by now and has no rollback, so a target
        // that lost its plugin is reported, and fails open at its hook sites.
        if let Err(err) = crate::api::model::validate_plugin_refs(&self.plugins, &self.app_config.sources.load()) {
            error!("{err}");
        }
        if let Err(err) = crate::api::model::validate_plugin_schedules(
            &self.plugins,
            self.app_config.config.load().schedules.as_deref().unwrap_or_default(),
        ) {
            error!("{err}");
        }

        if old_storage_dir != storage_dir {
            // A derived index describes the playlist files of the previous storage directory.
            self.playlists.clear_item_indexes();
            // The Subsonic user state store stays bound to the directory
            // it started with; its files move to the new one only after
            // a restart.
            log::warn!(
                "Storage directory changed from {old_storage_dir} to {storage_dir}: Subsonic music state stays in the old directory until the next restart"
            );
        }
        let geoip_reload_needed =
            changes.flags.contains(UpdateChangesFlags::Geoip) || (use_geoip && old_storage_dir != storage_dir);
        if geoip_reload_needed {
            let new_geoip = if use_geoip {
                let path = get_geoip_path(&storage_dir);
                let _file_lock = self.app_config.file_locks.read_lock(&path).await;
                GeoIp::load(&path).ok().map(Arc::new)
            } else {
                None
            };

            self.geoip.store(new_geoip);
        }

        if changes.flags.contains(UpdateChangesFlags::Imdb) {
            self.reload_imdb_index(use_imdb, imdb_url_changed, &storage_dir).await;
        }

        shared::model::REGEX_CACHE.sweep();
        Ok(changes)
    }

    async fn update_config(&self, sources_override: Option<&SourcesConfig>) -> Result<(), TuliproxError> {
        // client
        reload_http_clients_with_sources(&self.http_clients, &self.app_config, sources_override)?;

        // cache
        let config = self.app_config.config.load();
        let (enabled, size, cache_dir) = config
            .reverse_proxy
            .as_ref()
            .and_then(|r| r.cache.as_ref())
            .map_or((false, 0, ""), |c| (c.enabled, c.size, c.directory.as_str()));

        if let Some(cache) = self.cache.load().as_ref() {
            if enabled {
                cache.write().await.update_config(size, cache_dir);
            } else {
                self.cache.store(None);
            }
        } else {
            let cache = create_cache(&config);
            self.cache.store(cache);
        }
        Ok(())
    }

    pub(in crate::api::model) fn set_sources_with_proxy_reload(
        &self,
        sources: SourcesConfig,
        reload_proxies: bool,
    ) -> Result<UpdateChanges, TuliproxError> {
        let changes = self.detect_changes_for_sources(&sources);
        // Carry over DNS caches from old providers so resolved IPs survive hot-reloads
        // without waiting for the background resolver or the persisted-file seed.
        {
            let old_sources = self.app_config.sources.load();
            for new_provider in &sources.provider {
                if let Some(old_provider) = old_sources.get_provider_by_name(&new_provider.name) {
                    if new_provider.get_dns_config().is_some_and(|cfg| cfg.enabled) {
                        for (host, ips) in old_provider.snapshot_resolved() {
                            if !ips.is_empty() && new_provider.dns_cache.ip_count(&host) == 0 {
                                new_provider.dns_cache.store_resolved(&host, ips);
                            }
                        }
                    }
                }
            }
        }
        // Plugin references were checked by `update_app_state_sources` before anything was stored.
        self.app_config.set_sources(sources)?;
        if let Err(err) = self.provider_account_info.prune_for_sources(&self.app_config.sources) {
            error!("Could not prune provider account info store: {err}");
        }
        self.active_provider.update_config(&self.app_config);
        if reload_proxies {
            // Proxy assignments name inputs and aliases, so a sources reload can change the route.
            // A name that no longer exists is warned about and dropped, never an error here.
            reload_proxy_assignments(&self.http_clients, &self.app_config)?;
        }

        shared::model::REGEX_CACHE.sweep();
        Ok(changes)
    }
}

impl AppState {
    /// Applies a change of the `imdb` config. The table is read only during a
    /// playlist update, so there is nothing to load or drop here: a new URL or a
    /// missing file schedules a download, everything else is a no-op.
    async fn reload_imdb_index(&self, enabled: bool, url_changed: bool, storage_dir: &str) {
        if !enabled {
            return;
        }
        if !url_changed {
            let path = get_imdb_ratings_path(storage_dir);
            if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                return;
            }
            info!("No stored IMDb ratings table; starting a download");
        }
        let source = shared::model::JobSourceDto::new(shared::model::JobSourceKind::System);
        if let Err(rejection) = self.system_jobs.submit_imdb_update(source) {
            log::warn!("The IMDb ratings download was not queued: {}", rejection.message());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::change_detection::{
            TargetCacheState, TargetChanges, TargetStatus, UpdateChanges, UpdateChangesFlags, UpdateChangesFlagsSet,
        },
        cancel_services, update_target_caches,
    };
    use crate::{
        api::model::{create_test_app_state, TargetMusicSet},
        model::{Config, ConfigTarget},
    };

    #[tokio::test]
    async fn cancel_services_keeps_the_subsonic_token() {
        let state = create_test_app_state(Config::default());
        let subsonic_before = state.cancel_tokens.load().subsonic.clone();
        let scheduler_before = state.cancel_tokens.load().scheduler.clone();
        let mut flags = UpdateChangesFlagsSet::new();
        flags.set(UpdateChangesFlags::Scheduler);
        let changes = UpdateChanges { flags, targets: None };
        cancel_services(&state, &changes);
        assert!(scheduler_before.is_cancelled(), "scheduler token rotated");
        assert!(!subsonic_before.is_cancelled(), "subsonic token not cancelled by a scheduler reload");
        subsonic_before.cancel();
        assert!(
            state.cancel_tokens.load().subsonic.is_cancelled(),
            "the loaded subsonic token is the same token as before the reload"
        );
    }

    #[tokio::test]
    async fn update_target_caches_evicts_music_caches_when_keep_target_loses_music() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let state = create_test_app_state(config);
        // The test sources carry no music target, so "main" reads as
        // a kept target without music on the next reload.
        assert!(!state.app_config.target_has_music("main"));
        let index = state.music_index.load();
        let set = std::sync::Arc::new(TargetMusicSet::new(["tr-a".to_string()]));
        state.music_views.get_or_build_async("main", index, set).await;
        assert_eq!(state.music_views.cached_views(), 1, "seeded view cached");
        let loaded_config = state.app_config.config.load_full();
        state.music_target_catalogs.get(&loaded_config, "main").await;
        assert_eq!(state.music_target_catalogs.cached_targets(), 1, "seeded catalog cached");

        let target = std::sync::Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".into(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: Vec::new(),
            rename: None,
            mapping_ids: None,
            mapping: std::sync::Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        let mut changes = std::collections::HashMap::new();
        changes.insert(
            "main".to_string(),
            TargetChanges {
                name: "main".to_string(),
                status: TargetStatus::Keep,
                cache_status: TargetCacheState::UnchangedTrue,
                target,
            },
        );
        update_target_caches(&state, Some(&changes)).await;
        assert_eq!(state.music_views.cached_views(), 0, "kept target without music keeps no view");
        assert_eq!(state.music_target_catalogs.cached_targets(), 0, "kept target without music keeps no catalog");
    }
}
