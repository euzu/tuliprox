use crate::{
    api::{
        api_utils::failover_group_hot_apply::try_hot_apply,
        model::{
            update_app_state_config, update_app_state_config_with_sources, update_app_state_sources,
            update_app_state_sources_with_proxy_reload, AppState, EventMessage,
        },
    },
    config_loader::{prepare_sources_batch, read_sources_file_with_revision, resolve_failover_source},
    model::{CompiledMappings, Config, ProcessTargets, SourcesConfig},
    utils,
    utils::read_mappings_file_with_templates,
};
use log::{debug, error, info, warn};
use shared::{
    error::TuliproxError,
    model::{ConfigPaths, ConfigType, PatternTemplate},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
#[cfg(test)]
use tuliprox_core::model::ApiProxyConfig;
use tuliprox_core::{
    model::{ConfigFilters, FailoverOverrides},
    utils::FailoverSource,
};
use tuliprox_repository::{load_failover_snapshot, reload_failover_snapshot};

/// One lock for the main config save, the sources save and the
/// watcher reloads that publish a config or sources snapshot: each
/// validates against the other's persisted candidate, so they must
/// not interleave.
pub(crate) const CONFIG_SOURCES_SAVE_LOCK: &str = "config:sources:save";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfigFile {
    Config,
    ApiProxy,
    Mapping,
    Template,
    Sources,
    SourceFile,
    Failover,
}

#[derive(Debug)]
struct PreparedMappingsReload {
    mapping_file_path: String,
    mapping_files: Vec<PathBuf>,
    mappings: CompiledMappings,
}

/// Fully prepared sources + mappings data, ready to apply without any I/O or fallible work.
struct PreparedSourcesReload {
    sources: SourcesConfig,
    mapping: Option<PreparedMappingsReload>,
    sources_file: String,
    templates: Option<Vec<PatternTemplate>>,
    /// The filters of the main config, compiled with `templates`.
    filters: ConfigFilters,
    loaded_revisions: Vec<(PathBuf, blake3::Hash)>,
}

/// What dependent reload (if any) was prepared alongside a config change.
enum PreparedFollowUp {
    Unchanged,
    Sources(Box<PreparedSourcesReload>),
}

impl PreparedFollowUp {
    fn prepared_sources(&self) -> Option<&SourcesConfig> {
        match self {
            Self::Sources(prepared) => Some(&prepared.sources),
            Self::Unchanged => None,
        }
    }
}

/// A failover snapshot published ahead of the config update that moved the failover location.
struct PublishedFailover {
    previous: Arc<FailoverOverrides>,
    next: Arc<FailoverOverrides>,
}

impl PublishedFailover {
    fn publish(app_state: &Arc<AppState>, next: FailoverOverrides) -> Self {
        let next = Arc::new(next);
        Self { previous: app_state.app_config.failover.swap(Arc::clone(&next)), next }
    }

    fn restore(&self, app_state: &Arc<AppState>) { app_state.app_config.failover.store(Arc::clone(&self.previous)); }
}

/// All usernames of one published api-proxy config, in config order.
#[cfg(test)]
fn published_usernames(api_proxy: &ApiProxyConfig) -> Vec<String> {
    api_proxy.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.clone())).collect()
}

/// Targets whose failover section was added, removed or edited (different etag) between two snapshots, sorted.
fn changed_override_targets(previous: &FailoverOverrides, next: &FailoverOverrides) -> Vec<String> {
    let mut changed: Vec<&str> = next
        .sections
        .iter()
        .filter(|(target, entry)| previous.sections.get(*target).is_none_or(|old| old.etag != entry.etag))
        .map(|(target, _)| target.as_ref())
        .chain(previous.sections.keys().filter(|target| !next.sections.contains_key(*target)).map(AsRef::as_ref))
        .collect();
    // The two halves are disjoint (present in `next` vs. only in `previous`), so sorting is enough.
    changed.sort_unstable();
    changed.into_iter().map(str::to_string).collect()
}

/// Refreshes CLI-forced target IDs against an incoming `SourcesConfig`.
///
/// IDs are positional and can shift when source ordering changes. Targets that no
/// longer exist are warned about and dropped; the remaining ones are re-validated to
/// obtain their new IDs. The reload proceeds regardless — only the stale entries are
/// removed from the filter.
fn refresh_forced_targets(current: Arc<ProcessTargets>, sources: &SourcesConfig) -> Arc<ProcessTargets> {
    if !current.enabled || current.target_names.is_empty() {
        return current;
    }

    let (still_valid, missing): (Vec<String>, Vec<String>) = current
        .target_names
        .iter()
        .cloned()
        .partition(|name| sources.validate_targets(Some(&vec![name.clone()])).is_ok());

    if !missing.is_empty() {
        warn!("CLI-forced target(s) {missing:?} no longer exist in the updated sources and will be ignored.");
    }

    if still_valid.is_empty() {
        // Every forced target was removed — disable the filter so nothing is blocked.
        warn!("All CLI-forced targets have been removed from the updated sources; disabling target filter.");
        match sources.validate_targets(None) {
            Ok(disabled) => Arc::new(disabled),
            Err(_) => current,
        }
    } else {
        match sources.validate_targets(Some(&still_valid)) {
            Ok(refreshed) => Arc::new(refreshed),
            Err(err) => {
                warn!(
                    "Failed to re-validate remaining CLI-forced targets {still_valid:?}: {err}. Keeping previous IDs."
                );
                current
            }
        }
    }
}

/// Rejects a configuration that assigns a provider, input or alias that the new sources do not have.
fn validate_proxy_assignments(
    app_state: &AppState,
    follow_up: &PreparedFollowUp,
    config: &Config,
) -> Result<(), TuliproxError> {
    let current_sources;
    let sources = if let PreparedFollowUp::Sources(prepared) = follow_up {
        &prepared.sources
    } else {
        current_sources = app_state.app_config.sources.load();
        current_sources.as_ref()
    };
    crate::model::ProxyAssignments::from_config(config, sources, true)?;
    Ok(())
}

/// A mapping reload error with every resolved env value of the mapping, template and source files
/// replaced by its reference, computed like the mapping file API does.
fn redacted_mapping_error(err: &TuliproxError, mapping_file_path: &str, paths: &ConfigPaths) -> String {
    let mut texts: Vec<String> = tuliprox_core::utils::list_mapping_files(mapping_file_path)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, path)| std::fs::read_to_string(path).ok())
        .collect();
    texts.extend(crate::api::endpoints::v1_api_mapping_files::related_texts(
        &paths.sources_file_path,
        paths.template_file_path.as_deref().unwrap_or_default(),
    ));
    crate::api::endpoints::v1_api_mapping_files::redact_env_values(&err.to_string(), &texts)
}

impl ConfigFile {
    // -----------------------------------------------------------------
    // Template helpers
    // -----------------------------------------------------------------

    /// Load and merge global templates using the current app state.
    async fn load_prepared_global_templates(
        app_state: &Arc<AppState>,
    ) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        Self::load_prepared_global_templates_with_config(&paths, &config).await
    }

    /// Load and merge global templates using explicitly-provided config/paths.
    /// Used in the prepare phase when the new config has not yet been applied to `app_state`.
    pub(in crate::api) async fn load_prepared_global_templates_with_config(
        paths: &ConfigPaths,
        config: &Config,
    ) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
        crate::config_loader::load_prepared_global_templates(paths, config).await.map_err(|err| {
            // This reads the mapping files too, so a broken one already fails here.
            let (template_path, mapping_path) = crate::config_loader::resolve_template_and_mapping_paths(
                paths,
                config.template_path.as_deref(),
                config.mapping_path.as_deref(),
            );
            let paths = ConfigPaths { template_file_path: Some(template_path), ..paths.clone() };
            TuliproxError::Config(redacted_mapping_error(&err, &mapping_path, &paths))
        })
    }

    // -----------------------------------------------------------------
    // Mapping prepare / apply
    // -----------------------------------------------------------------

    fn prepare_mapping_reload(
        paths: &ConfigPaths,
        prepared_templates: Option<&[PatternTemplate]>,
    ) -> Result<Option<PreparedMappingsReload>, TuliproxError> {
        let Some(mapping_file_path) = paths.mapping_file_path.as_deref() else {
            return Ok(None);
        };

        let prepared = match read_mappings_file_with_templates(mapping_file_path, true, prepared_templates) {
            Ok(Some((mapping_files, mappings_cfg))) => CompiledMappings::try_from(&mappings_cfg).map(|mappings| {
                Some(PreparedMappingsReload {
                    mapping_file_path: mapping_file_path.to_string(),
                    mapping_files,
                    mappings,
                })
            }),
            Ok(None) => {
                info!("No mapping file loaded {mapping_file_path}");
                Ok(None)
            }
            Err(err) => Err(err),
        };
        match prepared {
            Ok(prepared) => Ok(prepared),
            Err(err) => {
                // The error can quote env-resolved mapping text, so it is redacted like the mapping file API does.
                let message = redacted_mapping_error(&err, mapping_file_path, paths);
                error!("Failed to load mapping file {message}");
                Err(TuliproxError::Config(message))
            }
        }
    }

    fn apply_mapping_reload(app_state: &Arc<AppState>, prepared_mapping: Option<PreparedMappingsReload>) {
        if let Some(prepared_mapping) = prepared_mapping {
            app_state.app_config.set_mappings(prepared_mapping.mapping_file_path.as_str(), &prepared_mapping.mappings);
            for mapping_file in prepared_mapping.mapping_files {
                info!("Loaded mapping file {}", mapping_file.display());
            }
        }
    }

    fn apply_user_filter_templates(
        app_state: &Arc<AppState>,
        templates: Option<Vec<PatternTemplate>>,
    ) -> Result<(), TuliproxError> {
        if let Some(current) = app_state.app_config.api_proxy.load_full() {
            let mut config = (*current).clone();
            config.set_templates(templates.map(Arc::from));
            // Only the templates change here; a duplicate music password
            // carried over from startup must not fail the reload.
            app_state.app_config.set_api_proxy_at_startup(config)?;
        }
        Ok(())
    }

    fn apply_filters(app_state: &Arc<AppState>, filters: ConfigFilters) {
        let live = app_state.app_config.config.load_full();
        if live.has_filters() {
            app_state.connection_manager.set_history_filter(filters.history.clone());
            let mut config = (*live).clone();
            config.set_filters(filters);
            app_state.app_config.config.store(Arc::new(config));
        }
    }

    fn load_mapping_with_templates(
        app_state: &Arc<AppState>,
        prepared_templates: Option<&[PatternTemplate]>,
    ) -> Result<(), TuliproxError> {
        let paths = app_state.app_config.paths.load();
        let prepared_mapping = Self::prepare_mapping_reload(&paths, prepared_templates)?;
        Self::apply_mapping_reload(app_state, prepared_mapping);
        Ok(())
    }

    /// Loads the mappings and, when templates exist or existed before, the sources with them.
    /// The `bool` tells the caller whether the sources were reloaded too, so it can announce
    /// both changes through [`Self::announce_mapping_load`].
    pub(crate) async fn load_mapping(app_state: &Arc<AppState>) -> Result<bool, TuliproxError> {
        let prepared_templates = Self::load_prepared_global_templates(app_state).await?;
        // A mapping file can define templates that the filters of the sources use. Those filters are compiled when
        // the sources load, so they have to be loaded again as soon as templates exist or existed before.
        if prepared_templates.is_some() || app_state.app_config.sources.load().templates.is_some() {
            Self::load_sources(app_state).await?;
            return Ok(true);
        }
        Self::load_mapping_with_templates(app_state, prepared_templates.as_deref())?;
        Self::apply_user_filter_templates(app_state, prepared_templates)?;
        Ok(false)
    }

    /// Announces a finished mapping load: the mapping change, and the sources change when the
    /// load reloaded the sources as well.
    pub(crate) fn announce_mapping_load(app_state: &Arc<AppState>, sources_reloaded: bool) {
        app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Mapping));
        if sources_reloaded {
            app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Sources));
        }
    }

    // -----------------------------------------------------------------
    // Sources prepare / apply
    // -----------------------------------------------------------------

    /// Prepare sources + mappings using explicitly-provided config/paths (prepare phase only — no state changes).
    async fn prepare_sources_reload_with_config(
        config: &Config,
        paths: &ConfigPaths,
    ) -> Result<PreparedSourcesReload, TuliproxError> {
        let sources_file = paths.sources_file_path.clone();
        let prepared_templates = Self::load_prepared_global_templates_with_config(paths, config).await?;
        let (mut sources_dto, source_revision) = read_sources_file_with_revision(
            &PathBuf::from(sources_file.as_str()),
            true,
            true,
            config.get_hdhr_device_overview().as_ref(),
            prepared_templates.as_deref(),
        )
        .await?;
        let mut loaded_revisions = crate::config_loader::capture_batch_revisions(&sources_dto).await;
        loaded_revisions.push((PathBuf::from(&sources_file), source_revision));
        prepare_sources_batch(&mut sources_dto, true).await?;
        let mut sources: SourcesConfig = SourcesConfig::try_from(sources_dto)?;
        // The live sources carry the merged templates, not only the inline ones
        // of source.yml that the DTO conversion brought along.
        sources.templates.clone_from(&prepared_templates);
        let filters = config.compile_filters(prepared_templates.as_deref())?;
        let prepared_mapping = Self::prepare_mapping_reload(paths, prepared_templates.as_deref())?;
        // Attached before the sources go live, so no playlist run sees a target without its mappings.
        if let Some(prepared_mapping) = &prepared_mapping {
            sources.attach_mappings(&prepared_mapping.mappings);
        }
        Ok(PreparedSourcesReload {
            sources,
            mapping: prepared_mapping,
            sources_file,
            templates: prepared_templates,
            filters,
            loaded_revisions,
        })
    }

    /// Apply a fully-prepared sources reload to app state (infallible under normal conditions).
    async fn apply_sources_reload(
        app_state: &Arc<AppState>,
        prepared: PreparedSourcesReload,
        reload_proxies: bool,
    ) -> Result<(), TuliproxError> {
        let current_forced = app_state.playlist_updates.forced_targets.load_full();
        let validated_forced = refresh_forced_targets(current_forced, &prepared.sources);

        update_app_state_sources_with_proxy_reload(app_state, prepared.sources, Some(validated_forced), reload_proxies)
            .await?;
        Self::apply_mapping_reload(app_state, prepared.mapping);
        Self::apply_user_filter_templates(app_state, prepared.templates)?;
        Self::apply_filters(app_state, prepared.filters);
        for (path, revision) in prepared.loaded_revisions {
            app_state.app_config.file_locks.record_loaded_revision(&path, revision).await;
        }
        info!("Loaded sources file {}", prepared.sources_file);
        Ok(())
    }

    /// Public entry-point for Sources / Template file-watch events.
    /// Reads config from current app state (config itself has not changed).
    pub async fn load_sources(app_state: &Arc<AppState>) -> Result<(), TuliproxError> {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        // PREPARE — no state mutations
        let prepared = Self::prepare_sources_reload_with_config(&config, &paths).await?;
        // APPLY — only reached when preparation fully succeeded
        Self::apply_sources_reload(app_state, prepared, true).await
    }

    // -----------------------------------------------------------------
    // API proxy
    // -----------------------------------------------------------------

    async fn load_api_proxy(app_state: &Arc<AppState>) -> Result<(), TuliproxError> {
        // The read, the publication and the music account sync run
        // under the same api-proxy mutation lock the user endpoints
        // use, so a reload cannot interleave with a user save or
        // delete between reading the file and publishing it.
        let api_proxy_file_path = {
            let paths = app_state.app_config.paths.load();
            paths.api_proxy_file_path.clone()
        };
        let _lock = app_state.app_config.file_locks.write_lock(Path::new(&api_proxy_file_path)).await;
        match crate::config_loader::read_api_proxy_config(&app_state.app_config, true).await {
            Ok(Some(api_proxy)) => {
                // Validate before anything changes, so a rejected
                // candidate leaves the live config and music state
                // untouched.
                app_state.app_config.validate_api_proxy_candidate(&api_proxy)?;
                app_state.app_config.set_api_proxy(api_proxy)?;
                // Point the music state store at the published
                // accounts: kept keys keep their state (also across
                // a password change or a rename with the same music
                // id), removed keys fail closed, a removed legacy
                // account has its file moved aside, and a new account
                // under an old name reads only its own key. Nothing
                // is deleted on a reload.
                app_state.subsonic_users.sync_from_config(&app_state.app_config);
                crate::api::api_utils::sync_tp_bindings_with_config(app_state).await;
                let paths = app_state.app_config.paths.load();
                info!("Loaded Api Proxy File: {:?}", paths.api_proxy_file_path);
            }
            Ok(None) => {
                let paths = app_state.app_config.paths.load();
                info!("Could not load Api Proxy File: {:?}", paths.api_proxy_file_path);
            }
            Err(err) => {
                error!("Failed to load api-proxy file {err}");
                return Err(err);
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // Failover override files
    // -----------------------------------------------------------------

    /// Reads the failover files of `source` under the failover mutation lock. The live snapshot stays untouched,
    /// so a failing read keeps the last good state active.
    async fn prepare_failover_reload(
        app_state: &Arc<AppState>,
        source: &FailoverSource,
    ) -> Result<FailoverOverrides, TuliproxError> {
        load_failover_snapshot(&app_state.app_config, source)
            .await
            .inspect_err(|err| error!("Failed to load failover overrides: {err}"))
    }

    /// Hot-applies the targets whose section changed between two snapshots and tells listeners which targets
    /// those are. Nothing is emitted when no section changed.
    async fn announce_failover_change(
        app_state: &Arc<AppState>,
        previous: &FailoverOverrides,
        next: &FailoverOverrides,
    ) {
        let changed = changed_override_targets(previous, next);
        if changed.is_empty() {
            return;
        }
        for target in &changed {
            // A removed section is structural and waits for the next playlist update.
            if let Some(entry) = next.sections.get(target.as_str()) {
                let applied = try_hot_apply(app_state, target, entry).await;
                debug!("Failover overrides of target {target}: hot applied = {applied}");
            }
        }
        info!("Loaded failover overrides, changed targets: {}", changed.join(", "));
        app_state.event_manager.send_event(EventMessage::FailoverOverridesChanged { targets: changed });
    }

    /// Entry-point for failover file-watch events; the source is resolved from the live config and paths.
    /// The files are read and the snapshot is swapped under the failover mutation lock, so a reload never
    /// overwrites a concurrent Web UI save with older content.
    pub(crate) async fn load_failover(app_state: &Arc<AppState>) -> Result<(), TuliproxError> {
        let source = {
            let paths = app_state.app_config.paths.load();
            let config = app_state.app_config.config.load();
            resolve_failover_source(&paths, &config, true)
        };
        let (previous, next) = reload_failover_snapshot(&app_state.app_config, &source)
            .await
            .inspect_err(|err| error!("Failed to load failover overrides: {err}"))?;
        Self::announce_failover_change(app_state, &previous, &next).await;
        Ok(())
    }

    // -----------------------------------------------------------------
    // Main config (config.yml) — full prepare-then-apply
    // -----------------------------------------------------------------

    async fn load_config(app_state: &Arc<AppState>) -> Result<(), TuliproxError> {
        let paths = app_state.app_config.paths.load();
        let config_file = paths.config_file_path.clone();

        // ── Parse ────────────────────────────────────────────────────
        let config_dto = crate::config_loader::read_config_file_with_options(
            config_file.as_str(),
            crate::config_loader::ReadConfigOptions::resolve_and_compute(),
        )?;

        let current_mapping_path = paths
            .mapping_file_path
            .clone()
            .unwrap_or_else(|| utils::resolve_mapping_file_path(paths.config_path.as_str(), None));
        let next_mapping_path =
            utils::resolve_mapping_file_path(paths.config_path.as_str(), config_dto.mapping_path.as_deref());
        let mapping_changed = current_mapping_path != next_mapping_path;

        let current_template_path = paths
            .template_file_path
            .clone()
            .unwrap_or_else(|| utils::resolve_template_file_path(paths.config_path.as_str(), None));
        let next_template_path =
            utils::resolve_template_file_path(paths.config_path.as_str(), config_dto.template_path.as_deref());
        let template_changed = current_template_path != next_template_path;

        let mut config: Config = Config::from(config_dto);
        config.prepare(paths.config_path.as_str(), paths.home_path.as_str())?;

        // Resolve the paths that will be active if this configuration is applied.
        let mut effective_paths = paths.as_ref().clone();
        effective_paths.mapping_file_path = Some(next_mapping_path.clone());
        effective_paths.template_file_path = Some(next_template_path.clone());

        // A broken filter refuses this reload and the running config stays in place.
        if config.has_filters() {
            let templates = Self::load_prepared_global_templates_with_config(&effective_paths, &config).await?;
            let filters = config.compile_filters(templates.as_deref())?;
            config.set_filters(filters);
        }

        // Load and validate dependent data without changing live state.
        let follow_up: PreparedFollowUp = if template_changed || mapping_changed {
            // Target filters use the templates of both files, so either path reloads the sources.
            let prepared = Self::prepare_sources_reload_with_config(&config, &effective_paths).await?;
            PreparedFollowUp::Sources(Box::new(prepared))
        } else {
            PreparedFollowUp::Unchanged
        };

        // A changed failover location is read before anything is applied, so an unreadable one rejects the reload.
        let next_failover_source = resolve_failover_source(&effective_paths, &config, true);
        let prepared_failover = if app_state.app_config.failover.load().source.as_ref() == Some(&next_failover_source) {
            None
        } else {
            Some(Self::prepare_failover_reload(app_state, &next_failover_source).await?)
        };

        validate_proxy_assignments(app_state, &follow_up, &config)?;

        let previous_config: Config = (*app_state.app_config.config.load_full()).clone();
        let previous_sources: SourcesConfig = (*app_state.app_config.sources.load_full()).clone();
        let previous_forced_targets = app_state.playlist_updates.forced_targets.load_full();

        // The config watcher restarted by the config update reads the failover location from the snapshot, so a
        // changed location is published first. A failed reload puts the previous snapshot back.
        let failover_swap = prepared_failover.map(|next| PublishedFailover::publish(app_state, next));
        let restore_failover = || failover_swap.iter().for_each(|swap| swap.restore(app_state));

        // Update live state only after every dependent value has been prepared.
        if let Err(err) = update_app_state_config_with_sources(app_state, config, follow_up.prepared_sources()).await {
            error!("Failed to apply config reload: {err}. Attempting config rollback.");
            restore_failover();
            if let Err(rollback_err) = update_app_state_config(app_state, previous_config).await {
                error!("Failed to rollback config after reload failure: {rollback_err}");
                error!(
                    "Config reload and rollback both failed; runtime state may be inconsistent. Please restart the service."
                );
            }
            return Err(err);
        }

        let sources_reloaded = matches!(follow_up, PreparedFollowUp::Sources(_));
        let follow_up_result: Result<(), TuliproxError> = match follow_up {
            PreparedFollowUp::Unchanged => Ok(()),
            PreparedFollowUp::Sources(prepared) => Self::apply_sources_reload(app_state, *prepared, false).await,
        };

        if let Err(err) = follow_up_result {
            error!("Failed to apply dependent reload after config update: {err}. Attempting rollback.");
            restore_failover();

            if let Err(rollback_err) =
                update_app_state_config_with_sources(app_state, previous_config, Some(&previous_sources)).await
            {
                error!("Failed to rollback config after dependent reload failure: {rollback_err}");
                error!(
                    "Dependent reload and config rollback both failed; runtime state may be inconsistent. Please restart the service."
                );
            }

            if let Err(rollback_err) =
                update_app_state_sources(app_state, previous_sources, Some(previous_forced_targets)).await
            {
                error!("Failed to rollback sources after dependent reload failure: {rollback_err}");
                error!(
                    "Source rollback failed after dependent reload error; runtime state may be inconsistent. Please restart the service."
                );
            }

            return Err(err);
        }

        if let Some(swap) = &failover_swap {
            Self::announce_failover_change(app_state, &swap.previous, &swap.next).await;
        }

        if sources_reloaded {
            app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Sources));
        }
        info!("Loaded config file {config_file}");
        Ok(())
    }

    // -----------------------------------------------------------------
    // Reload dispatcher
    // -----------------------------------------------------------------

    async fn reload_source_file(app_state: &Arc<AppState>) -> Result<(), TuliproxError> {
        // TODO selective update and not complete sources update ?
        ConfigFile::load_sources(app_state).await
    }

    pub(crate) async fn reload(&self, file_path: &Path, app_state: &Arc<AppState>) -> Result<(), TuliproxError> {
        debug!("File change detected {}", file_path.display());
        // Channels and templates are built once and cached, so an edited
        // token, URL or template would otherwise not take effect until a
        // restart.
        tuliprox_messaging::channels::invalidate();
        tuliprox_messaging::render::invalidate_cache();
        // A reload that publishes a config, sources or mapping snapshot takes
        // the same lock as the saves of these files, so a save
        // (and its rollback) never interleaves with a newer watcher
        // publication. The save handlers call the load functions
        // directly while holding the lock, so they do not pass here.
        let _save_lock = if matches!(
            self,
            ConfigFile::Config
                | ConfigFile::Template
                | ConfigFile::Sources
                | ConfigFile::SourceFile
                | ConfigFile::Mapping
        ) {
            Some(app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await)
        } else {
            None
        };
        match self {
            ConfigFile::ApiProxy => {
                ConfigFile::load_api_proxy(app_state).await?;
                app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::ApiProxy));
            }
            ConfigFile::Mapping => {
                let sources_reloaded = ConfigFile::load_mapping(app_state).await?;
                ConfigFile::announce_mapping_load(app_state, sources_reloaded);
            }
            ConfigFile::Template | ConfigFile::Sources => {
                ConfigFile::load_sources(app_state).await?;
                let event_type =
                    if matches!(self, ConfigFile::Template) { ConfigType::Template } else { ConfigType::Sources };
                app_state.event_manager.send_event(EventMessage::ConfigChange(event_type));
            }
            ConfigFile::Config => {
                Box::pin(ConfigFile::load_config(app_state)).await?;
                app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Config));
            }
            ConfigFile::SourceFile => {
                ConfigFile::reload_source_file(app_state).await?;
                app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Sources));
            }
            ConfigFile::Failover => ConfigFile::load_failover(app_state).await?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{changed_override_targets, published_usernames, refresh_forced_targets, ConfigFile};
    use crate::{
        api::model::{create_test_app_state, AppState, EventMessage},
        model::{Config, ConfigSource, ConfigTarget, ProcessTargets, SourcesConfig},
    };
    use shared::model::ProcessingOrder;
    use std::{path::Path, sync::Arc};
    use tuliprox_core::{
        model::{FailoverOverrides, ProxyClientSet, ProxySelection, TargetOverridesEntry},
        utils::FailoverSource,
    };

    /// Client set of `selection`, read from the snapshot the clients belong to.
    fn clients_for(
        http_clients: &crate::model::HttpClients,
        selection: &ProxySelection,
    ) -> Result<Arc<ProxyClientSet>, shared::error::TuliproxError> {
        http_clients.proxy_manager.snapshot().route(selection.clone()).map(|route| route.clients)
    }

    fn section_yaml(target: &str, stream_ids: &[&str]) -> String {
        let excluded = stream_ids
            .iter()
            .map(|id| format!("      - {{ input: a, stream_id: \"{id}\" }}\n"))
            .collect::<Vec<_>>()
            .concat();
        format!("version: 1\ntargets:\n  - target: {target}\n    excluded:\n{excluded}")
    }

    fn app_state_in(config_dir: &Path) -> Arc<AppState> {
        let app_state = create_test_app_state(Config::default());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.config_path = config_dir.to_string_lossy().into_owned();
        paths.config_file_path = config_dir.join("config.yml").to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        app_state
    }

    /// Mirrors the start-up load so the snapshot carries the source a reload compares against.
    fn load_initial_failover(app_state: &Arc<AppState>) {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        let source = crate::config_loader::resolve_failover_source(&paths, &config, true);
        let overrides = tuliprox_repository::load_failover_overrides(&source).expect("initial failover load");
        app_state.app_config.failover.store(Arc::new(overrides));
    }

    fn drain_overrides_events(events: &mut tokio::sync::broadcast::Receiver<EventMessage>) -> Vec<Vec<String>> {
        let mut changed = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EventMessage::FailoverOverridesChanged { targets } = event {
                changed.push(targets);
            }
        }
        changed
    }

    fn entry(etag: &str) -> Arc<TargetOverridesEntry> {
        Arc::new(TargetOverridesEntry {
            overrides: shared::model::TargetFailoverOverridesDto::new("t"),
            file: std::path::PathBuf::from("failover.yml"),
            etag: Arc::from(etag),
            findings: Vec::new(),
        })
    }

    fn snapshot(sections: &[(&str, &str)]) -> FailoverOverrides {
        FailoverOverrides {
            sections: sections.iter().map(|(target, etag)| (Arc::from(*target), entry(etag))).collect(),
            ..FailoverOverrides::default()
        }
    }

    #[test]
    fn changed_targets_are_edited_added_and_removed_sections_sorted() {
        let previous = snapshot(&[("b", "1"), ("same", "9"), ("gone", "1"), ("a", "1")]);
        let next = snapshot(&[("b", "2"), ("same", "9"), ("new", "1"), ("a", "2")]);

        assert_eq!(changed_override_targets(&previous, &next), vec!["a", "b", "gone", "new"]);
        assert_eq!(changed_override_targets(&next, &next).len(), 0);
    }

    #[tokio::test]
    async fn failover_change_swaps_snapshot_and_emits_event() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("failover.yml");
        std::fs::write(&file, section_yaml("Main", &["1"]))?;
        let app_state = app_state_in(dir.path());
        load_initial_failover(&app_state);
        let old_etag = Arc::clone(&app_state.app_config.failover.load().sections["Main"].etag);
        let mut events = app_state.event_manager.get_event_channel();

        std::fs::write(&file, section_yaml("Main", &["1", "2"]))?;
        ConfigFile::Failover.reload(&file, &app_state).await?;

        let snapshot = app_state.app_config.failover.load_full();
        assert_ne!(snapshot.sections["Main"].etag, old_etag);
        assert_eq!(snapshot.source, Some(FailoverSource::File(file.clone())));
        assert_eq!(drain_overrides_events(&mut events), vec![vec!["Main".to_string()]]);

        // Same content again: swapped, but no section changed, so nothing is announced.
        ConfigFile::Failover.reload(&file, &app_state).await?;
        assert_eq!(drain_overrides_events(&mut events).len(), 0);

        // A section added in a second target and the first one removed are both reported, sorted.
        std::fs::write(&file, section_yaml("Other", &["1"]))?;
        ConfigFile::Failover.reload(&file, &app_state).await?;
        assert_eq!(drain_overrides_events(&mut events), vec![vec!["Main".to_string(), "Other".to_string()]]);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_failover_change_keeps_previous_snapshot() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("failover.yml");
        std::fs::write(&file, section_yaml("Main", &["1"]))?;
        let app_state = app_state_in(dir.path());
        load_initial_failover(&app_state);
        let before = app_state.app_config.failover.load_full();
        let mut events = app_state.event_manager.get_event_channel();

        std::fs::write(&file, "version: 9\ntargets: []\n")?;
        let result = ConfigFile::Failover.reload(&file, &app_state).await;

        assert!(result.is_err(), "an unsupported version must fail the reload");
        let after = app_state.app_config.failover.load_full();
        assert!(Arc::ptr_eq(&before, &after), "the previous snapshot must stay active");
        assert!(after.error.is_none());
        assert!(after.sections.contains_key("Main"));
        assert_eq!(drain_overrides_events(&mut events).len(), 0);
        Ok(())
    }

    const MINIMAL_CONFIG: &str = "api:\n  host: localhost\n  port: 8901\n  web_root: ./web\n";

    #[tokio::test]
    async fn config_failover_path_change_reloads_failover() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("failover.yml"), section_yaml("Main", &["1"]))?;
        std::fs::write(dir.path().join("other.yml"), section_yaml("Other", &["1"]))?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let config_text = |extra: &str| format!("{MINIMAL_CONFIG}storage_dir: {}\n{extra}", storage.display());
        std::fs::write(&config_yml, config_text(""))?;
        let app_state = app_state_in(dir.path());
        load_initial_failover(&app_state);
        assert!(app_state.app_config.failover.load().sections.contains_key("Main"));
        let mut events = app_state.event_manager.get_event_channel();

        // Unchanged location: the failover snapshot is not touched.
        let before = app_state.app_config.failover.load_full();
        ConfigFile::Config.reload(&config_yml, &app_state).await?;
        assert!(Arc::ptr_eq(&before, &app_state.app_config.failover.load_full()));

        std::fs::write(&config_yml, config_text("failover_path: other.yml\n"))?;
        ConfigFile::Config.reload(&config_yml, &app_state).await?;

        let snapshot = app_state.app_config.failover.load_full();
        assert_eq!(snapshot.source, Some(FailoverSource::File(dir.path().join("other.yml"))));
        assert!(snapshot.sections.contains_key("Other") && !snapshot.sections.contains_key("Main"));
        assert_eq!(drain_overrides_events(&mut events), vec![vec!["Main".to_string(), "Other".to_string()]]);

        // An unreadable new location rejects the whole reload and keeps config and snapshot.
        std::fs::write(dir.path().join("broken.yml"), "version: 9\ntargets: []\n")?;
        std::fs::write(&config_yml, config_text("failover_path: broken.yml\n"))?;
        assert!(ConfigFile::Config.reload(&config_yml, &app_state).await.is_err());
        assert_eq!(
            app_state.app_config.failover.load().source,
            Some(FailoverSource::File(dir.path().join("other.yml")))
        );
        assert_eq!(app_state.app_config.config.load().failover_path.as_deref(), Some("other.yml"));
        Ok(())
    }

    #[tokio::test]
    async fn failover_path_change_watches_new_source() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("failover.yml"), section_yaml("Main", &["1"]))?;
        let other = dir.path().join("other.yml");
        std::fs::write(&other, section_yaml("Other", &["1"]))?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let config_text = |extra: &str| {
            format!("{MINIMAL_CONFIG}storage_dir: {}\nconfig_hot_reload: true\n{extra}", storage.display())
        };
        std::fs::write(&config_yml, config_text(""))?;
        let app_state = app_state_in(dir.path());
        load_initial_failover(&app_state);

        // The config reload restarts the file watcher; it must already see the new failover location.
        std::fs::write(&config_yml, config_text("failover_path: other.yml\n"))?;
        ConfigFile::Config.reload(&config_yml, &app_state).await?;
        let mut events = app_state.event_manager.get_event_channel();
        drain_overrides_events(&mut events);

        std::fs::write(&other, section_yaml("Other", &["1", "2"]))?;
        let changed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(EventMessage::FailoverOverridesChanged { targets }) => break Some(targets),
                    Ok(_) => {}
                    Err(_) => break None,
                }
            }
        })
        .await;
        app_state.cancel_tokens.load().file_watch.cancel();
        assert_eq!(changed?, Some(vec!["Other".to_string()]));
        Ok(())
    }

    fn target(id: u16, name: &str) -> Arc<ConfigTarget> {
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            id,
            enabled: true,
            name: name.to_string(),
            options: None,
            sort: None,
            filter: crate::model::StagedFilter::default(),
            output: vec![],
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: ProcessingOrder::default(),
            curation: None,
            execution_plan: crate::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        })
    }

    fn sources_with(targets: Vec<Arc<ConfigTarget>>) -> SourcesConfig {
        SourcesConfig { sources: vec![ConfigSource { inputs: vec![], targets }], ..SourcesConfig::default() }
    }

    fn forced(names: &[&str]) -> Arc<ProcessTargets> {
        Arc::new(ProcessTargets {
            enabled: true,
            inputs: vec![],
            targets: vec![],
            target_names: names.iter().map(|name| (*name).to_string()).collect(),
        })
    }

    /// A reload must not invent a target filter for an operator who never
    /// passed `-target`.
    #[test]
    fn a_disabled_filter_survives_a_reload_untouched() {
        let current =
            Arc::new(ProcessTargets { enabled: false, inputs: vec![], targets: vec![], target_names: vec![] });

        let refreshed = refresh_forced_targets(Arc::clone(&current), &sources_with(vec![target(1, "my-target")]));

        assert!(!refreshed.enabled, "a reload must not enable a filter the operator never asked for");
        assert_eq!(refreshed.target_names.len(), 0);
    }

    /// Target ids are positional, so a surviving name must come back with
    /// whatever id it has now rather than the one it had at startup.
    #[test]
    fn a_surviving_forced_target_is_revalidated_to_its_new_id() {
        let refreshed = refresh_forced_targets(forced(&["my-target"]), &sources_with(vec![target(42, "my-target")]));

        assert!(refreshed.enabled);
        assert_eq!(refreshed.target_names, vec!["my-target".to_string()]);
        assert_eq!(refreshed.targets, vec![42], "the filter must carry the id from the incoming sources");
    }

    /// One target disappearing must not take the rest of the filter with it.
    #[test]
    fn a_removed_forced_target_is_dropped_and_the_rest_kept() {
        let refreshed = refresh_forced_targets(forced(&["kept", "gone"]), &sources_with(vec![target(1, "kept")]));

        assert!(refreshed.enabled);
        assert_eq!(refreshed.target_names, vec!["kept".to_string()]);
        assert_eq!(refreshed.targets, vec![1]);
    }

    /// With every forced target gone the filter would block everything, so it
    /// is disabled instead.
    #[test]
    fn losing_every_forced_target_disables_the_filter_rather_than_blocking_all() {
        let refreshed = refresh_forced_targets(forced(&["gone"]), &sources_with(vec![target(1, "other")]));

        assert!(!refreshed.enabled, "an empty filter must not be left enabled: it would process nothing");
        assert_eq!(refreshed.target_names.len(), 0);
    }

    #[tokio::test]
    async fn config_reload_with_template_change_validates_proxies_against_prepared_sources(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let sources_yml = dir.path().join("source.yml");
        let template_a = dir.path().join("template_a.yml");
        let template_b = dir.path().join("template_b.yml");

        std::fs::write(&template_a, "templates: []\n")?;
        std::fs::write(&template_b, "templates: []\n")?;
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: old_input\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - old_input\n    targets:\n      - name: Main\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n",
        )?;
        let initial_config =
            format!("{MINIMAL_CONFIG}storage_dir: {}\ntemplate_path: template_a.yml\n", storage.display());
        std::fs::write(&config_yml, initial_config)?;

        let app_state = app_state_in(dir.path());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        // Seed initial state with old_input.
        ConfigFile::load_sources(&app_state).await?;
        assert!(app_state.app_config.get_input_by_name(&shared::utils::Internable::intern("old_input")).is_some());

        // Update source.yml to introduce new_input and reload config.yml with template_changed = true.
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: new_input\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - new_input\n    targets:\n      - name: Main\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n",
        )?;
        let updated_config = format!(
            "{MINIMAL_CONFIG}storage_dir: {}\ntemplate_path: template_b.yml\nproxies:\n  - name: proxy_new\n    url: http://127.0.0.1:9001\n    inputs:\n      - new_input\n",
            storage.display()
        );
        std::fs::write(&config_yml, updated_config)?;

        ConfigFile::Config.reload(&config_yml, &app_state).await?;

        let new_input = app_state
            .app_config
            .get_input_by_name(&shared::utils::Internable::intern("new_input"))
            .expect("new_input must be loaded from template_b");
        assert_eq!(
            app_state.route_for_account(&new_input, None)?.selection,
            crate::model::ProxySelection::Named(Arc::from("proxy_new"))
        );
        assert!(
            clients_for(&app_state.http_clients, &crate::model::ProxySelection::Named(Arc::from("proxy_new"))).is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_template_path_reaches_the_sources_on_every_config_reload(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let sources_yml = dir.path().join("source.yml");
        for (name, group) in [("template_a.yml", "Sport"), ("template_b.yml", "News")] {
            std::fs::write(
                dir.path().join(name),
                format!("templates:\n  - name: WANTED\n    value: 'Group ~ \"{group}\"'\n"),
            )?;
        }
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: input_a\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - input_a\n    targets:\n      - name: Main\n        filter: '!WANTED!'\n        output:\n          - type: m3u\n",
        )?;
        let app_state = app_state_in(dir.path());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));

        for (template, group) in [("template_a.yml", "Sport"), ("template_b.yml", "News"), ("template_a.yml", "Sport")]
        {
            std::fs::write(
                &config_yml,
                format!("{MINIMAL_CONFIG}storage_dir: {}\ntemplate_path: {template}\n", storage.display()),
            )?;
            ConfigFile::Config.reload(&config_yml, &app_state).await?;
            let filter = app_state.app_config.sources.load().sources[0].targets[0]
                .filter
                .processing
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(filter.contains(group), "{template} must be applied, the filter is {filter}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_history_filter_follows_its_text_and_the_templates() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let sources_yml = dir.path().join("source.yml");
        let template = |name: &str, group: &str| {
            std::fs::write(dir.path().join(name), format!("templates:\n  - name: WANTED\n    value: '{group}'\n"))
        };
        template("template_a.yml", "Sport")?;
        template("template_b.yml", "News")?;
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: input_a\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - input_a\n    targets:\n      - name: Main\n        output:\n          - type: m3u\n",
        )?;
        let app_state = app_state_in(dir.path());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        let write_config = |template: &str, filter: &str| {
            std::fs::write(
                &config_yml,
                format!(
                    "{MINIMAL_CONFIG}storage_dir: {}\ntemplate_path: {template}\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  stream_history:\n    stream_history_enabled: true\n    filter: '{filter}'\nweb_player:\n  progress_filter: '{filter}'\n",
                    storage.display()
                ),
            )
        };
        let live = || {
            let config = app_state.app_config.config.load_full();
            let history = config.reverse_proxy.as_ref().and_then(|proxy| proxy.stream_history.as_ref());
            let configured = history.and_then(|history| history.filter.as_ref()).map(ToString::to_string);
            let running = app_state.connection_manager.history_filter().map(|filter| filter.to_string());
            assert_eq!(configured, running, "running streams use what is configured");
            let progress = config.web_player.as_ref().and_then(|player| player.progress_filter.as_ref());
            assert_eq!(progress.map(ToString::to_string), running, "both filters follow the config and the templates");
            running.unwrap_or_default()
        };

        write_config("template_a.yml", "Group = \"!WANTED!\"")?;
        ConfigFile::Config.reload(&config_yml, &app_state).await?;
        assert!(live().contains("Sport"), "{}", live());

        write_config("template_b.yml", "Group = \"!WANTED!\"")?;
        ConfigFile::Config.reload(&config_yml, &app_state).await?;
        assert!(live().contains("News"), "the new template file counts: {}", live());

        template("template_b.yml", "Movies")?;
        ConfigFile::Template.reload(&dir.path().join("template_b.yml"), &app_state).await?;
        assert!(live().contains("Movies"), "a changed template reaches the filter: {}", live());

        write_config("template_b.yml", "Group = ")?;
        assert!(ConfigFile::Config.reload(&config_yml, &app_state).await.is_err());
        assert!(live().contains("Movies"), "a broken filter leaves the running one: {}", live());
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_mapping_path_reaches_the_targets_on_a_config_reload() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let sources_yml = dir.path().join("source.yml");
        for name in ["one", "two"] {
            std::fs::write(
                dir.path().join(format!("mapping_{name}.yml")),
                format!("mappings:\n  mapping:\n    - id: {name}\n      mapper:\n        - filter: 'Group ~ \".*\"'\n          script: '@Group = \"News\"'\n"),
            )?;
        }
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: input_a\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - input_a\n    targets:\n      - name: Main\n        filter: 'Group ~ \".*\"'\n        mapping:\n          - two\n        output:\n          - type: m3u\n",
        )?;
        let app_state = app_state_in(dir.path());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));

        for (name, applied) in [("one", false), ("two", true), ("one", false)] {
            std::fs::write(
                &config_yml,
                format!("{MINIMAL_CONFIG}storage_dir: {}\nmapping_path: mapping_{name}.yml\n", storage.display()),
            )?;
            let mut events = app_state.event_manager.get_event_channel();
            ConfigFile::Config.reload(&config_yml, &app_state).await?;
            let announced = std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, EventMessage::ConfigChange(shared::model::ConfigType::Sources)));
            assert!(announced, "the web UI reloads the sources");
            let has_mapping = app_state.app_config.sources.load().sources[0].targets[0].mapping.load().is_some();
            assert_eq!(has_mapping, applied, "mapping_{name}.yml must be the one in use");
        }
        Ok(())
    }

    #[tokio::test]
    async fn reloaded_sources_carry_their_mappings_before_they_go_live() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let sources_yml = dir.path().join("source.yml");
        let mapping_yml = dir.path().join("mapping.yml");
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: input_a\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - input_a\n    targets:\n      - name: Main\n        filter: 'Group ~ \".*\"'\n        mapping:\n          - rename\n        output:\n          - type: m3u\n",
        )?;
        std::fs::write(
            &mapping_yml,
            "mappings:\n  mapping:\n    - id: rename\n      match_as_ascii: true\n      mapper:\n        - filter: 'Group ~ \".*\"'\n          script: '@Group = \"News\"'\n",
        )?;
        let app_state = app_state_in(dir.path());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
        paths.mapping_file_path = Some(mapping_yml.to_string_lossy().into_owned());
        let config = app_state.app_config.config.load_full();

        let prepared = ConfigFile::prepare_sources_reload_with_config(&config, &paths).await?;

        assert!(prepared.mapping.is_some(), "the mapping file is read");
        let target = &prepared.sources.sources[0].targets[0];
        assert!(target.mapping.load().is_some(), "a playlist run must never see the target without its mapping");
        Ok(())
    }

    #[tokio::test]
    async fn config_reload_rollback_validates_previous_config_against_previous_sources(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        let config_yml = dir.path().join("config.yml");
        let sources_yml = dir.path().join("source.yml");
        let api_proxy_yml = dir.path().join("api-proxy.yml");
        let template_a = dir.path().join("template_a.yml");
        let template_b = dir.path().join("template_b.yml");

        std::fs::write(&template_a, "templates:\n  - name: ALLOW_ALL\n    value: 'Group ~ \".*\"'\n")?;
        std::fs::write(&template_b, "templates: []\n")?;
        std::fs::write(
            &api_proxy_yml,
            "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: Main\n    credentials:\n      - username: u1\n        password: p1\n        filter: '!ALLOW_ALL!'\n",
        )?;
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: old_input\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - old_input\n    targets:\n      - name: Main\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n",
        )?;
        let initial_config = format!(
            "{MINIMAL_CONFIG}storage_dir: {}\ntemplate_path: template_a.yml\nproxies:\n  - name: proxy_old\n    url: http://127.0.0.1:9001\n    inputs:\n      - old_input\n",
            storage.display()
        );
        std::fs::write(&config_yml, initial_config)?;

        let app_state = app_state_in(dir.path());
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
        paths.api_proxy_file_path = api_proxy_yml.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        ConfigFile::Config.reload(&config_yml, &app_state).await?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;
        std::fs::write(
            &sources_yml,
            "inputs:\n  - name: new_input\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - new_input\n    targets:\n      - name: Other\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n          - type: strm\n            directory: /tmp/tuliprox-strm\n            username: ghost\n",
        )?;
        let broken_config = format!(
            "{MINIMAL_CONFIG}storage_dir: {}\ntemplate_path: template_b.yml\nproxies:\n  - name: proxy_new\n    url: http://127.0.0.1:9002\n    inputs:\n      - new_input\n",
            storage.display()
        );
        std::fs::write(&config_yml, broken_config)?;

        let err = ConfigFile::Config
            .reload(&config_yml, &app_state)
            .await
            .expect_err("a failing dependent reload must be reported");
        assert_ne!(err.to_string(), "");

        let rolled_back_proxies: Vec<String> =
            app_state.app_config.config.load().proxies.iter().map(|p| p.name.to_string()).collect();
        assert_eq!(rolled_back_proxies, vec!["proxy_old"]);
        let old_input = app_state
            .app_config
            .get_input_by_name(&shared::utils::Internable::intern("old_input"))
            .expect("old_input must be restored");
        assert_eq!(
            app_state.route_for_account(&old_input, None)?.selection,
            crate::model::ProxySelection::Named(Arc::from("proxy_old"))
        );
        assert!(
            clients_for(&app_state.http_clients, &crate::model::ProxySelection::Named(Arc::from("proxy_old"))).is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn api_proxy_reload_removes_deleted_users_and_added_music_id_user_starts_empty(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&storage)?;
        let api_proxy_yml = dir.path().join("api-proxy.yml");
        let sources_yml = dir.path().join("source.yml");
        std::fs::write(&sources_yml, "inputs: []\nsources: []\n")?;
        let server_yaml =
            "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\n";
        std::fs::write(
            &api_proxy_yml,
            format!(
                "{server_yaml}user:\n  - target: Main\n    credentials:\n      - username: alice\n        password: p1\n        music_id: alice-id-1\n      - username: bob\n        password: p2\n        music_id: bob-id-1\n"
            ),
        )?;

        let app_state = create_test_app_state(Config {
            storage_dir: storage.to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        });
        {
            let mut paths = (*app_state.app_config.paths.load_full()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.config_file_path = dir.path().join("config.yml").to_string_lossy().into_owned();
            paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_yml.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;

        for key in ["music:alice-id-1", "music:bob-id-1"] {
            app_state
                .subsonic_users
                .update(key, |data| {
                    data.set_starred("song-1".to_string(), 100);
                    Ok(())
                })
                .await?;
            app_state.subsonic_users.flush_user(key).await?;
        }
        // Bob was deleted through the API (sync drops his entry and
        // the endpoint deletes his state file) while the published
        // config still lists him, and Carol is a name with no
        // configured account yet.
        app_state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id-1"))]);
        app_state.subsonic_users.delete_state_for_key("music:bob-id-1").await;
        let bob_file = storage
            .join("subsonic")
            .join("users")
            .join(format!("{}.db", hex::encode(blake3::hash(b"music:bob-id-1").as_bytes())));
        assert!(!bob_file.exists(), "the API delete simulation removed bob state file");
        // Stale state of an earlier account with Carol's name sits on disk.
        let carol_file = storage
            .join("subsonic")
            .join("users")
            .join(format!("{}.db", hex::encode(blake3::hash(b"carol").as_bytes())));
        if let Some(parent) = carol_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let stale_carol = crate::api::model::UserStateData {
            username: "carol".to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            listenbrainz_token: Some("lb-old".to_string()),
            lastfm: Some(crate::api::model::LastFmSessionData {
                session_key: "lf-old".to_string(),
                username: "lfcarol".to_string(),
            }),
            ..crate::api::model::UserStateData::default()
        };
        crate::api::model::write_state_db_for_test(&carol_file, &stale_carol);
        let alice_file = storage
            .join("subsonic")
            .join("users")
            .join(format!("{}.db", hex::encode(blake3::hash(b"music:alice-id-1").as_bytes())));
        assert!(alice_file.exists(), "alice state file written");

        // Alice leaves the file, Bob stays with a new password, Carol arrives.
        std::fs::write(
            &api_proxy_yml,
            format!(
                "{server_yaml}user:\n  - target: Main\n    credentials:\n      - username: bob\n        password: p2new\n        music_id: bob-id-1\n      - username: carol\n        password: p3\n        music_id: carol-id-1\n"
            ),
        )?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;

        assert!(
            app_state.subsonic_users.snapshot("music:alice-id-1").await.is_err(),
            "removed user is unconfigured after the reload"
        );
        assert!(alice_file.exists(), "the removed account id-keyed file stays on disk");
        let bob = app_state.subsonic_users.snapshot("music:bob-id-1").await?;
        assert!(bob.starred.is_empty(), "the deleted user state file is gone, so bob restarts empty");
        assert!(carol_file.exists(), "the stale username-keyed carol file stays on disk, unreachable at the reload");
        let carol = app_state.subsonic_users.snapshot("music:carol-id-1").await?;
        assert!(carol.starred.is_empty(), "added user starts with empty state");
        assert_eq!(carol.listenbrainz_token, None, "added user sees no stale ListenBrainz token");
        assert!(carol.lastfm.is_none(), "added user sees no stale Last.fm session");

        // Alice returns under the same music id: her retained state
        // file loads again, because removal never deletes files.
        std::fs::write(
            &api_proxy_yml,
            format!(
                "{server_yaml}user:\n  - target: Main\n    credentials:\n      - username: alice\n        password: p1new\n        music_id: alice-id-1\n      - username: bob\n        password: p2new\n        music_id: bob-id-1\n      - username: carol\n        password: p3\n        music_id: carol-id-1\n"
            ),
        )?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;
        let alice = app_state.subsonic_users.snapshot("music:alice-id-1").await?;
        assert_eq!(alice.starred.get("song-1"), Some(&100), "re-added user with the same id keeps retained state");
        assert_eq!(alice.listenbrainz_token, None, "re-added user sees no stale token");
        Ok(())
    }

    const RELOAD_SERVER_YAML: &str =
        "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\n";

    fn reload_users_yaml(names: &[&str]) -> String {
        use std::fmt::Write as _;
        let mut yaml = format!("{RELOAD_SERVER_YAML}user:\n  - target: Main\n    credentials:\n");
        for name in names {
            let _ =
                write!(yaml, "      - username: {name}\n        password: pw-{name}\n        music_id: {name}-id-1\n");
        }
        yaml
    }

    fn reload_users_yaml_without_ids(names: &[&str]) -> String {
        use std::fmt::Write as _;
        let mut yaml = format!("{RELOAD_SERVER_YAML}user:\n  - target: Main\n    credentials:\n");
        for name in names {
            let _ = write!(yaml, "      - username: {name}\n        password: pw-{name}\n");
        }
        yaml
    }

    fn reload_test_app_state(
        dir: &tempfile::TempDir,
        storage: &Path,
        api_proxy_yml: &Path,
        sources_yml: &Path,
    ) -> Arc<AppState> {
        let app_state = create_test_app_state(Config {
            storage_dir: storage.to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        });
        {
            let mut paths = (*app_state.app_config.paths.load_full()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.config_file_path = dir.path().join("config.yml").to_string_lossy().into_owned();
            paths.sources_file_path = sources_yml.to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_yml.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        app_state
    }

    fn reload_state_file(storage: &Path, key: &str) -> std::path::PathBuf {
        storage
            .join("subsonic")
            .join("users")
            .join(format!("{}.db", hex::encode(blake3::hash(key.as_bytes()).as_bytes())))
    }

    fn write_stale_state(path: &Path, username: &str) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let stale = crate::api::model::UserStateData {
            username: username.to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            listenbrainz_token: Some("lb-old".to_string()),
            ..crate::api::model::UserStateData::default()
        };
        crate::api::model::write_state_db_for_test(path, &stale);
        Ok(())
    }

    #[tokio::test]
    async fn api_proxy_reload_added_music_id_user_starts_empty() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&storage)?;
        let api_proxy_yml = dir.path().join("api-proxy.yml");
        let sources_yml = dir.path().join("source.yml");
        std::fs::write(&sources_yml, "inputs: []\nsources: []\n")?;
        std::fs::write(&api_proxy_yml, reload_users_yaml(&["alice", "bob"]))?;
        let app_state = reload_test_app_state(&dir, &storage, &api_proxy_yml, &sources_yml);
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;
        app_state
            .subsonic_users
            .update("music:alice-id-1", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("music:alice-id-1").await?;
        let alice_file = reload_state_file(&storage, "music:alice-id-1");
        let carol_file = reload_state_file(&storage, "carol");
        write_stale_state(&carol_file, "carol")?;

        let mut with_carol = reload_users_yaml(&["bob"]);
        with_carol.push_str("      - username: carol\n        password: pw-carol\n        music_id: carol-id-1\n");
        std::fs::write(&api_proxy_yml, with_carol)?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;

        assert!(app_state.subsonic_users.snapshot("music:alice-id-1").await.is_err(), "removed user is unconfigured");
        assert!(alice_file.exists(), "the removed account file stays on disk at the reload");
        assert!(carol_file.exists(), "the stale username-keyed carol file stays on disk at the reload");
        let carol = app_state.subsonic_users.snapshot("music:carol-id-1").await?;
        assert!(carol.starred.is_empty(), "added music id user starts empty: {:?}", carol.starred);
        assert_eq!(carol.listenbrainz_token, None, "added music id user sees no stale token");
        app_state
            .subsonic_users
            .update("music:carol-id-1", |data| {
                data.set_starred("song-new".to_string(), 100);
                Ok(())
            })
            .await?;
        let carol = app_state.subsonic_users.snapshot("music:carol-id-1").await?;
        assert_eq!(carol.starred.get("song-new"), Some(&100), "a write after the reload survives");
        Ok(())
    }

    #[tokio::test]
    async fn api_proxy_reload_never_sweeps_an_unconfigured_username_path() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&storage)?;
        let api_proxy_yml = dir.path().join("api-proxy.yml");
        let sources_yml = dir.path().join("source.yml");
        std::fs::write(&sources_yml, "inputs: []\nsources: []\n")?;
        std::fs::write(&api_proxy_yml, reload_users_yaml(&["alice", "bob"]))?;
        let app_state = reload_test_app_state(&dir, &storage, &api_proxy_yml, &sources_yml);
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;

        // Carol arrives with her own music id. A directory sits at
        // her unconfigured username-keyed path: the reload publishes her,
        // serves her id-keyed state, and leaves the obstruction
        // exactly where it is. A reload never sweeps files.
        let carol_file = reload_state_file(&storage, "carol");
        std::fs::create_dir_all(&carol_file)?;
        let mut with_carol = reload_users_yaml(&["alice", "bob"]);
        with_carol.push_str("      - username: carol\n        password: pw-carol\n        music_id: carol-id-1\n");
        std::fs::write(&api_proxy_yml, with_carol)?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;
        let published = app_state.app_config.api_proxy.load();
        let names = published.as_ref().map_or_else(Vec::new, |proxy| published_usernames(proxy));
        assert_eq!(
            names,
            vec!["alice".to_string(), "bob".to_string(), "carol".to_string()],
            "the reload publishes carol"
        );
        assert!(carol_file.is_dir(), "the unconfigured username-keyed path is untouched by the reload");
        let carol = app_state.subsonic_users.snapshot("music:carol-id-1").await?;
        assert!(carol.starred.is_empty(), "carol serves her own id-keyed state: {:?}", carol.starred);

        // Clearing the obstruction and reloading again still
        // deletes nothing: a stale file at the username-keyed path remains.
        std::fs::remove_dir_all(&carol_file)?;
        std::fs::write(&carol_file, b"{}")?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;
        assert!(carol_file.exists(), "a later reload still sweeps nothing");
        Ok(())
    }

    #[tokio::test]
    async fn api_proxy_reload_added_users_without_music_id_have_no_music_state(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&storage)?;
        let api_proxy_yml = dir.path().join("api-proxy.yml");
        let sources_yml = dir.path().join("source.yml");
        std::fs::write(&sources_yml, "inputs: []\nsources: []\n")?;
        std::fs::write(&api_proxy_yml, reload_users_yaml_without_ids(&["alice"]))?;
        let app_state = reload_test_app_state(&dir, &storage, &api_proxy_yml, &sources_yml);
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;

        // Files keyed by username alone sit on disk for the accounts
        // added below. Hand-written accounts without a music id publish
        // on reload but get no music state access, and the reload moves
        // no music state files.
        let mut bob_file = None;
        for name in ["bob", "dave"] {
            let path = reload_state_file(&storage, name);
            write_stale_state(&path, name)?;
            if name == "bob" {
                bob_file = Some(path);
            }
        }
        let carol_file = reload_state_file(&storage, "carol");
        std::fs::create_dir_all(&carol_file)?;
        std::fs::write(&api_proxy_yml, reload_users_yaml_without_ids(&["alice", "bob", "carol", "dave"]))?;
        ConfigFile::ApiProxy.reload(&api_proxy_yml, &app_state).await?;
        let published = app_state.app_config.api_proxy.load();
        let names = published.as_ref().map_or_else(Vec::new, |proxy| published_usernames(proxy));
        assert_eq!(
            names,
            vec!["alice".to_string(), "bob".to_string(), "carol".to_string(), "dave".to_string()],
            "the reload publishes every added user"
        );
        for name in ["alice", "bob", "carol", "dave"] {
            assert_eq!(
                app_state.subsonic_users.key_for_username(name),
                None,
                "added user {name} has no music state key without a music id"
            );
            assert!(
                app_state.subsonic_users.snapshot(name).await.is_err(),
                "added user {name} loads no music state without a music id"
            );
        }
        let listing = app_state.subsonic_users.disk_snapshots().await;
        assert!(listing.is_empty(), "username-keyed files stay out of the listing: {listing:?}");
        assert!(bob_file.expect("bob file path").exists(), "the reload leaves the username-keyed file on disk");
        assert!(carol_file.is_dir(), "the directory at the username path is untouched by the reload");
        Ok(())
    }

    fn state_with_template_files(dir: &Path) -> Arc<AppState> {
        std::fs::write(
            dir.join("source.yml"),
            "templates:\n  - name: inline_group\n    value: Sports\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        output:\n          - type: m3u\n",
        )
        .expect("source file");
        std::fs::write(dir.join("template.yml"), "templates:\n  - name: file_group\n    value: News\n")
            .expect("template file");
        std::fs::write(
            dir.join("mapping.yml"),
            "mappings:\n  templates:\n    - name: mapping_group\n      value: Docs\n  mapping:\n    - id: sports\n",
        )
        .expect("mapping file");
        let app_state = app_state_in(dir);
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.sources_file_path = dir.join("source.yml").to_string_lossy().into_owned();
        paths.mapping_file_path = Some(dir.join("mapping.yml").to_string_lossy().into_owned());
        paths.template_file_path = Some(dir.join("template.yml").to_string_lossy().into_owned());
        app_state.app_config.paths.store(Arc::new(paths));
        app_state
    }

    #[tokio::test]
    async fn sources_reload_loads_the_merged_templates() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let app_state = state_with_template_files(dir.path());
        let paths = (*app_state.app_config.paths.load_full()).clone();
        let config = app_state.app_config.config.load_full();

        let prepared = ConfigFile::prepare_sources_reload_with_config(&config, &paths).await?;

        let mut names: Vec<String> = prepared
            .sources
            .templates
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|template| template.name.clone())
            .collect();
        names.sort();
        assert_eq!(names, ["file_group", "inline_group", "mapping_group"]);
        Ok(())
    }

    #[tokio::test]
    async fn mapping_reload_with_templates_also_announces_sources() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let app_state = state_with_template_files(dir.path());
        let mapping_path = dir.path().join("mapping.yml");
        let mut events = app_state.event_manager.get_event_channel();

        ConfigFile::Mapping.reload(&mapping_path, &app_state).await?;

        let mut types = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EventMessage::ConfigChange(kind) = event {
                types.push(kind);
            }
        }
        assert_eq!(types, [shared::model::ConfigType::Mapping, shared::model::ConfigType::Sources]);
        Ok(())
    }

    #[tokio::test]
    async fn a_reload_of_a_broken_mapping_or_template_file_shows_no_env_value() -> Result<(), Box<dyn std::error::Error>>
    {
        std::env::set_var("TULIPROX_TEST_B4_SECRET", "b4secretvalue");
        for (file, broken) in [
            ("mapping.yml", "mappings:\n  mapping:\n    - id: \"${env:TULIPROX_TEST_B4_SECRET}\n"),
            ("template.yml", "templates:\n  - name: \"${env:TULIPROX_TEST_B4_SECRET}\n"),
        ] {
            let dir = tempfile::tempdir()?;
            let app_state = state_with_template_files(dir.path());
            std::fs::write(dir.path().join(file), broken)?;
            for changed in [ConfigFile::Mapping, ConfigFile::Sources] {
                let err = changed.reload(&dir.path().join(file), &app_state).await.expect_err("the file is broken");
                assert!(!err.to_string().contains("b4secretvalue"), "secret of {file} in the error: {err}");
            }
        }
        std::env::remove_var("TULIPROX_TEST_B4_SECRET");
        Ok(())
    }

    #[test]
    fn mapping_reload_error_is_redacted() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("TULIPROX_TEST_B3_SECRET", "b3secretvalue");
        let path = dir.path().join("mapping.yml");
        std::fs::write(&path, "mappings:\n  mapping:\n    - id: \"${env:TULIPROX_TEST_B3_SECRET}\n")
            .expect("mapping file");

        let paths = shared::model::ConfigPaths {
            mapping_file_path: Some(path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let err = ConfigFile::prepare_mapping_reload(&paths, None).expect_err("the broken mapping file must fail");
        assert!(!err.to_string().contains("b3secretvalue"), "secret in the error: {err}");
        std::env::remove_var("TULIPROX_TEST_B3_SECRET");
    }
}
