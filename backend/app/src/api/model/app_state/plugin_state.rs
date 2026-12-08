//! The plugin host the playlist pipeline runs with.

#[cfg(feature = "plugins")]
use super::create_plugin_http_client_no_redirect;
#[cfg(feature = "plugins")]
use crate::model::{ProcessTargets, SourcesConfig};
use crate::{api::model::PlaylistUpdateSubmit, model::AppConfig};
use arc_swap::ArcSwapOption;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tuliprox_core::utils::LRUResourceCache;

/// Make the plugins that export `send-notification` messaging channels
/// (`Channel::Plugin`), and drop
/// messaging's cached channel set on every registry reload so an enabled,
/// disabled or reconfigured plugin channel shows up on the next send.
#[cfg(feature = "plugins")]
pub fn register_plugin_notifier(plugins: &AppPlugins, cancel_token: &CancellationToken) {
    let Some(plugins) = plugins.clone() else {
        return;
    };
    let mut changes = plugins.changes();
    tuliprox_messaging::channels::set_plugin_notifier(Some(Arc::new(plugins)));
    let cancel_token = cancel_token.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel_token.cancelled() => break,
                reloaded = changes.changed() => {
                    if reloaded.is_err() {
                        break;
                    }
                }
            }
            tuliprox_messaging::channels::invalidate();
        }
    });
}

/// Built without the `plugins` feature: there are no plugin channels.
#[cfg(not(feature = "plugins"))]
pub fn register_plugin_notifier(_plugins: &AppPlugins, _cancel_token: &CancellationToken) {}

/// Migrate the stored settings of plugins whose package moved to a newer
/// settings schema: once now (the boot load has
/// already happened), then after every registry reload, whatever caused it (a
/// config reload, an approval, an update, a directory change). Each pass is a
/// no-op unless some enabled plugin is due, and a failed migration is not
/// retried until the package or the stored version changes.
#[cfg(feature = "plugins")]
pub fn spawn_settings_migration(plugins: &AppPlugins, app_config: &Arc<AppConfig>, cancel_token: &CancellationToken) {
    let Some(system) = plugins.as_ref() else {
        return;
    };
    let mut changes = system.changes();
    let plugins = plugins.clone();
    let app_config = Arc::clone(app_config);
    let cancel_token = cancel_token.clone();
    tokio::spawn(async move {
        loop {
            crate::api::endpoints::plugins_settings_api::migrate_stored_settings(&plugins, &app_config).await;
            tokio::select! {
                () = cancel_token.cancelled() => break,
                reloaded = changes.changed() => {
                    if reloaded.is_err() {
                        break;
                    }
                }
            }
        }
    });
}

/// A one-shot (CLI) run: migrate stored settings that are behind their
/// plugin's settings schema for this run only, in memory, and say so. A CLI
/// run must not write `config.yml` (it may share it with a running server),
/// so the migration is persisted by the next server start or settings save.
#[cfg(feature = "plugins")]
pub async fn migrate_settings_for_run(plugins: &AppPlugins, app_config: &AppConfig) {
    let (Some(system), Some(current)) = (plugins.as_ref(), app_config.plugins.load_full()) else {
        return;
    };
    if !system.settings_migration_pending(&current) {
        return;
    }
    let written: std::collections::HashMap<String, serde_json::Map<String, serde_json::Value>> =
        match crate::api::endpoints::plugins_settings_api::written_plugins_config(app_config).await {
            Ok(written) => written.plugins.into_iter().map(|entry| (entry.id, entry.settings)).collect(),
            Err(err) => {
                log::error!("Cannot read config.yml for the plugin settings migration, not migrating: {err}");
                return;
            }
        };
    let migrated = system.migrate_settings_as_written(&current, &written).await;
    if migrated.is_empty() {
        return;
    }
    let mut next = (*current).clone();
    for item in &migrated {
        if let Some(entry) = next.plugins.iter_mut().find(|entry| entry.id == item.id) {
            entry.settings.clone_from(&item.settings);
            entry.settings_version = item.version;
        }
        log::warn!(
            "plugin `{}`: settings migrated to version {} for this run only; config.yml is not changed by a CLI run \
             (the next server start persists the migration)",
            item.id,
            item.version
        );
    }
    app_config.plugins.store(Some(Arc::new(next)));
    reload_plugins(plugins, app_config).await;
}

/// Built without the `plugins` feature: there are no settings to migrate.
#[cfg(not(feature = "plugins"))]
#[allow(clippy::unused_async, reason = "Same signature as the `plugins` build.")]
pub async fn migrate_settings_for_run(_plugins: &AppPlugins, _app_config: &AppConfig) {}

/// Built without the `plugins` feature: there are no settings to migrate.
#[cfg(not(feature = "plugins"))]
pub fn spawn_settings_migration(
    _plugins: &AppPlugins,
    _app_config: &Arc<AppConfig>,
    _cancel_token: &CancellationToken,
) {
}

/// `AppState.cache`: the resource cache `cache-image` stores into. `None`
/// inside means it is disabled.
pub type ResourceCacheHandle = Arc<ArcSwapOption<RwLock<LRUResourceCache>>>;

/// Chosen at startup from `plugins.enabled`. `None` costs one branch per hook
/// site per input; the hook itself never runs.
#[cfg(feature = "plugins")]
pub type AppPlugins = Option<tuliprox_plugins::PluginSystem>;

/// Built without the `plugins` feature: every hook site compiles away.
#[cfg(not(feature = "plugins"))]
pub type AppPlugins = shared::model::NoPlugins;

/// A handle for one processing run. Works in both builds: `PluginSystem` is a
/// cheap `Arc` clone, and `NoPlugins` is `Copy`.
#[allow(clippy::clone_on_copy, reason = "`AppPlugins` is `Copy` only without the `plugins` feature")]
pub fn share_plugins(plugins: &AppPlugins) -> AppPlugins { plugins.clone() }

/// Freezes the plugins' `now-unix` at this Unix time (seconds), so two runs on
/// the same input can be compared byte for byte. A
/// test knob, not configuration: unset in normal operation. Host-side timing
/// (the metrics throttle, header TTLs, log stamps) keeps the wall clock.
#[cfg(feature = "plugins")]
pub const ENV_PLUGIN_FROZEN_CLOCK: &str = "TULIPROX_PLUGIN_FROZEN_CLOCK";

#[cfg(feature = "plugins")]
fn frozen_plugin_clock() -> Option<u64> {
    std::env::var(ENV_PLUGIN_FROZEN_CLOCK).ok().and_then(|value| value.trim().parse().ok())
}

/// Say loudly that the activation crash knob is set: the process aborts in
/// the middle of the next plugin update.
#[cfg(feature = "plugins")]
fn warn_crash_knob() {
    let Ok(value) = std::env::var(tuliprox_plugins::ENV_PLUGIN_TEST_CRASH_AT) else {
        return;
    };
    match tuliprox_plugins::crash_knob() {
        Some(stage) => log::warn!(
            "{}={stage}: the server aborts at this stage of the next plugin activation; for crash tests only",
            tuliprox_plugins::ENV_PLUGIN_TEST_CRASH_AT
        ),
        None => log::warn!(
            "{}={value:?} names no activation stage and is ignored; stages: {}",
            tuliprox_plugins::ENV_PLUGIN_TEST_CRASH_AT,
            tuliprox_plugins::ActivationStage::ALL.map(tuliprox_plugins::ActivationStage::as_str).join(", ")
        ),
    }
}

/// The app's `request-playlist-update`: resolve the requested targets against the current sources
/// and enqueue one manual update.
#[cfg(feature = "plugins")]
fn playlist_update_handler(
    queue: Arc<dyn PlaylistUpdateSubmit>,
    app_config: Arc<AppConfig>,
) -> tuliprox_plugins::RequestPlaylistUpdate {
    Arc::new(move |request: tuliprox_plugins::PlaylistUpdateRequest| {
        let sources = app_config.sources.load_full();
        enqueue_plugin_playlist_update(&sources, queue.as_ref(), &request)
    })
}

/// Resolve the request against one sources snapshot and enqueue it pinned to that snapshot's scope.
///
/// The scope pin makes a config reload between resolution and the run reject the run instead of
/// updating the targets that now own the resolved ids.
#[cfg(feature = "plugins")]
pub(super) fn enqueue_plugin_playlist_update(
    sources: &SourcesConfig,
    queue: &dyn PlaylistUpdateSubmit,
    request: &tuliprox_plugins::PlaylistUpdateRequest,
) -> Result<String, tuliprox_plugins::PlaylistUpdateRequestError> {
    // `request-playlist-update` (host-v1-2) has one answer for every refusal of
    // the queue: a full queue and a used-up plugin share both mean "try again later".
    submit_plugin_playlist_update(sources, queue, request).map_err(|error| match error {
        PluginPlaylistUpdateError::Resolve(error) => error,
        PluginPlaylistUpdateError::Queue(rejection) if rejection.reason == shared::model::JobRejectReason::Closed => {
            tuliprox_plugins::PlaylistUpdateRequestError::Unavailable
        }
        PluginPlaylistUpdateError::Queue(_) => tuliprox_plugins::PlaylistUpdateRequestError::Busy,
    })
}

/// Why a plugin's playlist update was not queued.
#[cfg(feature = "plugins")]
pub(super) enum PluginPlaylistUpdateError {
    /// The targets did not resolve, or the plugin may not update them.
    Resolve(tuliprox_plugins::PlaylistUpdateRequestError),
    /// The queue refused it; `host-v1-3` reports the reason as is.
    Queue(tuliprox_jobs::JobRejection),
}

/// Resolves a plugin's playlist update against one sources snapshot and queues it pinned to that snapshot.
#[cfg(feature = "plugins")]
pub(super) fn submit_plugin_playlist_update(
    sources: &SourcesConfig,
    queue: &dyn PlaylistUpdateSubmit,
    request: &tuliprox_plugins::PlaylistUpdateRequest,
) -> Result<String, PluginPlaylistUpdateError> {
    use crate::api::endpoints::v1_api_playlist::{enqueue_manual_playlist_update, ManualUpdateEnqueueError};
    let targets = resolve_plugin_update_targets(sources, &request.plugin_id, &request.targets)
        .map_err(PluginPlaylistUpdateError::Resolve)?;
    let source = shared::model::JobSourceDto::with_id(shared::model::JobSourceKind::Plugin, request.plugin_id.as_ref());
    let scope = Some(sources.playlist_update_scope());
    if request.stored_inputs {
        // Same job as a manual update, but every input loads its stored playlist (EPG still runs normally).
        let mut job = super::PlaylistUpdateJob::new(Arc::new(targets.clone())).resolved_against(sources);
        job.expected_scope = scope;
        job.pre_processed_inputs = Some(stored_input_names(sources, &targets));
        return queue
            .submit(source, job)
            .map(|accepted| shared::model::PlaylistUpdateRunId::from(accepted.id).to_string())
            .map_err(PluginPlaylistUpdateError::Queue);
    }
    enqueue_manual_playlist_update(queue, source, Arc::new(targets), sources, None, scope, false)
        .map(|run_id| run_id.to_string())
        .map_err(|ManualUpdateEnqueueError::Rejected(rejection)| PluginPlaylistUpdateError::Queue(rejection))
}

/// Every input (and input alias) the selected targets read, by name.
#[cfg(feature = "plugins")]
fn stored_input_names(sources: &SourcesConfig, targets: &ProcessTargets) -> std::collections::HashSet<Arc<str>> {
    let mut names = std::collections::HashSet::new();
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

/// Named targets go through the manual-update resolver; an empty list resolves
/// to the targets bound to this plugin, directly or through an input binding.
/// Disabled targets and inputs are skipped: a name that resolves only to a
/// disabled target is reported as unknown.
#[cfg(feature = "plugins")]
fn resolve_plugin_update_targets(
    sources: &SourcesConfig,
    plugin_id: &str,
    targets: &[String],
) -> Result<ProcessTargets, tuliprox_plugins::PlaylistUpdateRequestError> {
    use crate::api::endpoints::v1_api_playlist::resolve_manual_playlist_update_targets;
    use shared::model::PlaylistUpdateRequestDto;

    let mut resolved = if targets.is_empty() {
        managed_binding_targets(sources, plugin_id)?
    } else {
        // A disabled target is not updated through a plugin request. The
        // manual-update resolver accepts it by name, so refuse it here and
        // report it like a name the config does not know.
        if let Some(unknown) = targets.iter().find(|name| !has_enabled_target_named(sources, name)) {
            return Err(tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget(unknown.clone()));
        }
        let request = PlaylistUpdateRequestDto { targets: targets.to_vec(), ..PlaylistUpdateRequestDto::default() };
        let mut resolved = resolve_manual_playlist_update_targets(sources, &request).map_err(|_| {
            let unknown = targets.iter().find(|name| !has_target_named(sources, name)).cloned();
            unknown.map_or(
                tuliprox_plugins::PlaylistUpdateRequestError::Forbidden,
                tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget,
            )
        })?;
        // A name can match an enabled and a disabled target; keep only the enabled ones.
        resolved.targets.retain(|id| is_enabled_target(sources, *id));
        resolved.target_names = resolved.targets.iter().filter_map(|id| target_name(sources, *id)).collect();
        resolved
    };
    // Both resolvers list every configured input; a plugin request refreshes only what its targets read.
    resolved.inputs = inputs_read_by(sources, &resolved.targets);
    Ok(resolved)
}

/// Ids of the inputs that the sources of the given targets read.
#[cfg(feature = "plugins")]
fn inputs_read_by(sources: &SourcesConfig, target_ids: &[u16]) -> Vec<u16> {
    let mut ids = Vec::new();
    for source in &sources.sources {
        if !source.targets.iter().any(|target| target_ids.contains(&target.id)) {
            continue;
        }
        for name in &source.inputs {
            if let Some(input) = sources.inputs.iter().find(|input| input.enabled && &input.name == name) {
                if !ids.contains(&input.id) {
                    ids.push(input.id);
                }
            }
        }
    }
    ids
}

#[cfg(feature = "plugins")]
fn has_target_named(sources: &SourcesConfig, name: &str) -> bool {
    sources.sources.iter().flat_map(|source| &source.targets).any(|target| target.name.eq_ignore_ascii_case(name))
}

#[cfg(feature = "plugins")]
fn has_enabled_target_named(sources: &SourcesConfig, name: &str) -> bool {
    sources
        .sources
        .iter()
        .flat_map(|source| &source.targets)
        .any(|target| target.enabled && target.name.eq_ignore_ascii_case(name))
}

#[cfg(feature = "plugins")]
fn is_enabled_target(sources: &SourcesConfig, id: u16) -> bool {
    sources.sources.iter().flat_map(|source| &source.targets).any(|target| target.enabled && target.id == id)
}

#[cfg(feature = "plugins")]
fn target_name(sources: &SourcesConfig, id: u16) -> Option<String> {
    sources
        .sources
        .iter()
        .flat_map(|source| &source.targets)
        .find(|target| target.id == id)
        .map(|target| target.name.clone())
}

#[cfg(feature = "plugins")]
fn managed_binding_targets(
    sources: &SourcesConfig,
    plugin_id: &str,
) -> Result<ProcessTargets, tuliprox_plugins::PlaylistUpdateRequestError> {
    use std::collections::HashSet;
    let bound_inputs: HashSet<&str> = sources
        .inputs
        .iter()
        .filter(|input| input.enabled)
        .filter(|input| input.managed_channels.iter().any(|reference| reference.id() == plugin_id))
        .map(|input| input.name.as_ref())
        .collect();
    let mut target_ids = Vec::new();
    let mut target_names = Vec::new();
    for source in &sources.sources {
        let consumes_bound_input = source.inputs.iter().any(|name| bound_inputs.contains(name.as_ref()));
        for target in &source.targets {
            if !target.enabled {
                continue;
            }
            let bound = target.managed_channels.iter().any(|binding| binding.plugin.id() == plugin_id);
            if (bound || consumes_bound_input) && !target_ids.contains(&target.id) {
                target_ids.push(target.id);
                target_names.push(target.name.clone());
            }
        }
    }
    if target_ids.is_empty() {
        return Err(tuliprox_plugins::PlaylistUpdateRequestError::Forbidden);
    }
    Ok(ProcessTargets {
        enabled: true,
        inputs: sources.inputs.iter().map(|input| input.id).collect(),
        targets: target_ids,
        target_names,
    })
}

/// Load the configured plugins.
///
/// Compiling components is CPU-bound, so it runs on the blocking pool. A
/// failure is logged and the server runs without plugins: plugins fail open.
/// Plugins get their own HTTP client (no redirects, no resource destination
/// resolver); when it cannot be built they stay off rather than fall
/// back to another client. Before the scan, activation journals left by a
/// kill are recovered ([`tuliprox_plugins::recover_activations`]).
///
/// `resource_cache` is the server's resource cache; the CLI passes `None`, and
/// `cache-image` then returns `Err`. `playlist_update_queue` is the server's
/// manual playlist update queue; `None` (a CLI run) makes
/// `request-playlist-update` return `unavailable`. `jobs` hands the job lanes to
/// `host-v1-3`; `None` makes its calls `unavailable` too.
#[cfg(feature = "plugins")]
pub async fn load_plugins(
    app_config: &Arc<AppConfig>,
    resource_cache: Option<&ResourceCacheHandle>,
    playlist_update_queue: Option<Arc<dyn PlaylistUpdateSubmit>>,
    jobs: Option<&super::AppStateBinding>,
) -> AppPlugins {
    let config = app_config.plugins.load_full()?;
    let config = (*config).clone();
    let client = match create_plugin_http_client_no_redirect(app_config) {
        Ok(client) => client,
        Err(err) => {
            log::error!("Plugins disabled: {err}");
            return None;
        }
    };
    let (storage_dir, web_ui_path) = {
        let cfg = app_config.config.load();
        let web_ui_path = cfg.web_ui.as_ref().and_then(|web_ui| web_ui.path.clone()).unwrap_or_default();
        (cfg.storage_dir.clone(), web_ui_path)
    };
    let data_dir = std::path::PathBuf::from(storage_dir).join("plugins");
    let mut services = tuliprox_plugins::PluginServices::new(client, data_dir.clone());
    if let Some(cache) = resource_cache {
        let secret = app_config.get_encrypt_secret();
        let resource_url = shared::utils::concat_path_leading_slash(&web_ui_path, "api/v1/playlist/resource");
        let seal: tuliprox_plugins::SealResourceUrl = Arc::new(move |url: &str| {
            shared::utils::concat_path(&resource_url, &shared::utils::seal_web_ui_resource_url(&secret, url))
        });
        services = services.with_resource_cache(Arc::clone(cache), seal);
    }
    if let Some(queue) = playlist_update_queue {
        services = services.with_request_playlist_update(playlist_update_handler(queue, Arc::clone(app_config)));
    }
    if let Some(binding) = jobs {
        services = services.with_jobs(Arc::new(super::AppPluginJobs::new(binding.clone())));
    } else {
        // CLI one-shot runs have no job bridge; run background playlist.loaded hooks inline
        // so managed-channel acquisition sees fresh plugin outputs.
        services = services.with_inline_background_loaded(true);
    }
    if tuliprox_core::model::marketplace_allow_http() {
        log::warn!(
            "{}=1: plugin marketplace catalogs and packages may use http:// and local destinations; for local testing only",
            shared::model::ENV_PLUGIN_MARKETPLACE_ALLOW_HTTP
        );
    }
    if let Some(now_secs) = frozen_plugin_clock() {
        log::warn!("Plugin clock frozen at {now_secs} ({ENV_PLUGIN_FROZEN_CLOCK}); for determinism checks only");
        services = services.with_clock(tuliprox_plugins::HostClock::Frozen(tuliprox_core::utils::ManualClock::new(
            now_secs.saturating_mul(1000),
        )));
    }
    warn_crash_knob();
    let loaded = tokio::task::spawn_blocking(move || {
        if config.enabled {
            // Before the first scan: an activation a kill interrupted is settled
            // first, so the scan sees a consistent package and pin.
            let recovered = tuliprox_plugins::recover_activations(&data_dir, std::path::Path::new(&config.directory));
            tuliprox_plugins::record_recovered(&data_dir, &recovered);
        }
        tuliprox_plugins::PluginSystem::load(&config, services)
    });
    match loaded.await {
        Ok(Ok(plugins)) => plugins,
        Ok(Err(err)) => {
            log::error!("Plugins disabled: {err}");
            None
        }
        Err(err) => {
            log::error!("Plugins disabled, the loader failed: {err}");
            None
        }
    }
}

#[cfg(not(feature = "plugins"))]
#[allow(clippy::unused_async, reason = "Same signature as the `plugins` build.")]
pub async fn load_plugins(
    _app_config: &Arc<AppConfig>,
    _resource_cache: Option<&ResourceCacheHandle>,
    _playlist_update_queue: Option<Arc<dyn PlaylistUpdateSubmit>>,
    _jobs: Option<&super::AppStateBinding>,
) -> AppPlugins {
    shared::model::NoPlugins
}

/// Apply a changed `plugins:` section (config hot reload) on the blocking pool.
/// Turning plugins on or off needs a restart: the engine exists only when they
/// were enabled at startup.
#[cfg(feature = "plugins")]
pub async fn reload_plugins(plugins: &AppPlugins, app_config: &AppConfig) {
    let config = app_config.plugins.load_full();
    let enabled = config.as_ref().is_some_and(|config| config.enabled);
    match (plugins, config) {
        (Some(system), Some(config)) if enabled => {
            let system = system.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || system.reload(&config)).await {
                log::error!("Plugin reload failed: {err}");
            }
        }
        (Some(_), _) => log::warn!("plugins were disabled in the config; this takes effect after a restart"),
        (None, _) if enabled => log::warn!("plugins were enabled in the config; this takes effect after a restart"),
        (None, _) => {}
    }
}

#[cfg(not(feature = "plugins"))]
#[allow(clippy::unused_async, reason = "Same signature as the `plugins` build.")]
pub async fn reload_plugins(_plugins: &AppPlugins, _app_config: &AppConfig) {}

/// [`load_plugins`], then report every plugin reference the loaded plugins cannot
/// satisfy.
///
/// Startup never fails for one. A plugin can be uninstalled, disabled or simply
/// not installed yet while a `source.yml` entry still names it, and that must not
/// keep the server down: the reference is logged and then ignored, and it fails on
/// its own at the point of use (the input's fetch, the output's render, the
/// scheduled task's run), so everything else keeps working. A `source.yml` reload
/// rejects only a reference it *introduces* ([`validate_new_plugin_refs`]): one
/// that was already unsatisfied is logged again and carried over, so a deleted
/// plugin never blocks an unrelated edit.
pub async fn load_validated_plugins(
    app_config: &Arc<AppConfig>,
    resource_cache: Option<&ResourceCacheHandle>,
    playlist_update_queue: Option<Arc<dyn PlaylistUpdateSubmit>>,
    jobs: Option<&super::AppStateBinding>,
) -> AppPlugins {
    let plugins = load_plugins(app_config, resource_cache, playlist_update_queue, jobs).await;
    report_unsatisfied_plugin_refs(
        &plugins,
        app_config.sources.load().as_ref(),
        app_config.config.load().schedules.as_deref().unwrap_or_default(),
    );
    plugins
}

/// Logs every plugin reference the loaded plugins cannot satisfy, one line per set
/// of problems. Never fails: see [`load_validated_plugins`].
pub fn report_unsatisfied_plugin_refs(
    plugins: &AppPlugins,
    sources: &tuliprox_core::model::SourcesConfig,
    schedules: &[tuliprox_core::model::ScheduleConfig],
) {
    if let Err(err) = validate_plugin_refs(plugins, sources) {
        log::error!(
            "{err}. Every input, target and output that names a missing plugin is inactive; everything else runs."
        );
    }
    if let Err(err) = validate_plugin_schedules(plugins, schedules) {
        log::error!("{err}. The affected plugin tasks do not run.");
    }
}

/// Checks the `type: plugin_task` schedules: such an entry names both `plugin` and `task`, the fields appear on
/// no other type, and, with plugins on, the plugin is installed and declares
/// the task. With plugins off only the shape is checked; the scheduler skips
/// plugin tasks then.
pub fn validate_plugin_schedules(
    plugins: &AppPlugins,
    schedules: &[tuliprox_core::model::ScheduleConfig],
) -> Result<(), shared::error::TuliproxError> {
    use shared::model::ScheduleTaskType;
    let mut problems = Vec::new();
    for schedule in schedules {
        let is_task = schedule.task_type == ScheduleTaskType::PluginTask;
        // The scheduler skips a plugin task whose expression does not parse (it never ends the process for
        // one), so the operator hears about it here.
        if is_task {
            if let Err(err) = <cron::Schedule as std::str::FromStr>::from_str(&schedule.schedule) {
                problems.push(format!("schedule `{}`: invalid cron expression: {err}", schedule.schedule));
            }
        }
        match (is_task, schedule.plugin.as_deref(), schedule.task.as_deref()) {
            (true, Some(plugin), Some(task)) => {
                #[cfg(feature = "plugins")]
                if let Some(system) = plugins {
                    if system.task_respects_maintenance(plugin, task).is_none() {
                        problems.push(format!(
                            "schedule `{}`: plugin `{plugin}` is not installed or declares no task `{task}`",
                            schedule.schedule
                        ));
                    }
                }
                #[cfg(not(feature = "plugins"))]
                let _ = (plugin, task, plugins);
            }
            (true, _, _) => problems
                .push(format!("schedule `{}`: `type: plugin_task` needs both `plugin` and `task`", schedule.schedule)),
            (false, None, None) => {}
            (false, _, _) => problems.push(format!(
                "schedule `{}`: `plugin` and `task` are only valid with `type: plugin_task`",
                schedule.schedule
            )),
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(shared::error::TuliproxError::Plugin(format!("invalid plugin schedules: {}", problems.join("; "))))
    }
}

/// Checks every target's plugin references against the loaded plugins: the strategy refs (`plugin:<id>`) and the
/// `plugin.<id>.<fn>(…)` terms of the processing filter must name a loaded
/// plugin that provides the hook. The function name is not checked; the
/// manifest does not declare it.
///
/// With plugins disabled nothing provides anything, so any reference fails.
pub fn validate_plugin_refs<P: shared::model::PluginHost>(
    plugins: &P,
    sources: &tuliprox_core::model::SourcesConfig,
) -> Result<(), shared::error::TuliproxError> {
    invalid_plugin_refs_error(&plugin_ref_problems(plugins, sources))
}

/// The `source.yml` reload check: `next` may keep every plugin reference that the
/// running `current` sources already could not satisfy — a plugin that was
/// uninstalled or disabled must not block an unrelated edit — but may not add one.
/// The carried-over references are logged; they fail on their own at the point of
/// use, exactly as at startup ([`load_validated_plugins`]).
///
/// Both sides are checked against the same loaded plugins, so a reference counts
/// as carried over only when the same input or target names the same plugin in
/// the same way; renaming such an input or target makes it a new reference.
pub fn validate_new_plugin_refs<P: shared::model::PluginHost>(
    plugins: &P,
    current: &tuliprox_core::model::SourcesConfig,
    next: &tuliprox_core::model::SourcesConfig,
) -> Result<(), shared::error::TuliproxError> {
    let existing: std::collections::HashSet<String> = plugin_ref_problems(plugins, current).into_iter().collect();
    let (carried, introduced): (Vec<String>, Vec<String>) =
        plugin_ref_problems(plugins, next).into_iter().partition(|problem| existing.contains(problem));
    if !carried.is_empty() {
        log::warn!(
            "still unsatisfied plugin references (inactive until the plugin is installed and enabled, or the \
             reference is removed): {}",
            carried.join("; ")
        );
    }
    invalid_plugin_refs_error(&introduced)
}

fn invalid_plugin_refs_error(problems: &[String]) -> Result<(), shared::error::TuliproxError> {
    if problems.is_empty() {
        Ok(())
    } else {
        Err(shared::error::TuliproxError::ConfigSource(format!("invalid plugin references: {}", problems.join("; "))))
    }
}

/// One line per plugin reference in `sources` that the loaded `plugins` cannot satisfy.
fn plugin_ref_problems<P: shared::model::PluginHost>(
    plugins: &P,
    sources: &tuliprox_core::model::SourcesConfig,
) -> Vec<String> {
    use shared::model::PluginHook;
    let mut problems = Vec::new();
    // `type: plugin` inputs: with plugins off nothing provides
    // `fetch-input`, so they are rejected here.
    for input in &sources.inputs {
        for plugin in input.managed_channels.iter().filter(|_| input.enabled) {
            if !plugins.provides(PluginHook::ManagedChannels, plugin.id()) {
                problems.push(format!(
                    "input {}: no loaded plugin {} provides managed-channels",
                    input.name,
                    plugin.id()
                ));
            }
        }
        if let Some((hook, plugin)) = input.plugin_ref() {
            let satisfied = plugins.provides(hook, plugin) || plugins.provides(PluginHook::MediaFetch, plugin);
            if !satisfied {
                problems.push(format!("input {}: no loaded plugin {plugin} provides {}", input.name, hook.as_str()));
            }
        }
    }
    for target in sources.sources.iter().flat_map(|source| source.targets.iter()) {
        for (hook, plugin) in target.plugin_refs() {
            if !plugins.provides(hook, plugin) {
                problems.push(format!("target {}: no loaded plugin {plugin} provides {}", target.name, hook.as_str()));
            }
        }
        for output in target.plugin_outputs() {
            if let Some(format) = output.format.as_deref() {
                match plugins.output_format(&output.plugin) {
                    Some(provided) => {
                        if provided != format {
                            problems.push(format!(
                                "target {}: plugin {} renders `{provided}`, not `{format}`",
                                target.name, output.plugin
                            ));
                        }
                    }
                    None => {
                        if plugins.provides(PluginHook::RenderOutput, &output.plugin) {
                            problems.push(format!(
                                "target {}: plugin {} declares no output format, but output asks for `{format}`",
                                target.name, output.plugin
                            ));
                        }
                    }
                }
            }
        }
        if let Some(filter) = target.filter.processing.as_ref() {
            for call in filter.plugin_calls() {
                if !plugins.provides(PluginHook::FilterEval, call.plugin) {
                    problems.push(format!(
                        "target {}: filter term plugin.{}.{} names no loaded filter plugin",
                        target.name, call.plugin, call.func
                    ));
                }
            }
        }
    }
    problems
}

/// Everything in `sources` and `schedules` that names plugin `id`, for the
/// uninstall confirmation (`GET /api/v1/plugins/{id}/usage`). Disabled inputs are
/// listed too: they would fail once enabled again.
pub fn plugin_references(
    id: &str,
    sources: &tuliprox_core::model::SourcesConfig,
    schedules: &[tuliprox_core::model::ScheduleConfig],
) -> Vec<shared::model::PluginReferenceDto> {
    use shared::model::{PluginHook, PluginReferenceDto, PluginReferenceKind, ScheduleTaskType};
    let mut usage: Vec<PluginReferenceDto> = Vec::new();
    let mut push = |kind: PluginReferenceKind, name: String| {
        let entry = PluginReferenceDto { kind, name };
        if !usage.contains(&entry) {
            usage.push(entry);
        }
    };
    for input in &sources.inputs {
        if input.input_type.is_plugin() && input.plugin.as_deref() == Some(id) {
            push(PluginReferenceKind::Input, input.name.to_string());
        }
        if input.managed_channels.iter().any(|plugin| plugin.id() == id) {
            push(PluginReferenceKind::InputManagedChannels, input.name.to_string());
        }
    }
    for target in sources.sources.iter().flat_map(|source| source.targets.iter()) {
        for (hook, plugin) in target.plugin_refs() {
            if plugin == id {
                let kind = if hook == PluginHook::RenderOutput {
                    PluginReferenceKind::TargetOutput
                } else if hook == PluginHook::ManagedChannels {
                    PluginReferenceKind::TargetManagedChannels
                } else {
                    PluginReferenceKind::TargetStrategy
                };
                push(kind, target.name.clone());
            }
        }
        if let Some(filter) = target.filter.processing.as_ref() {
            if filter.plugin_calls().any(|call| call.plugin == id) {
                push(PluginReferenceKind::TargetFilter, target.name.clone());
            }
        }
    }
    for schedule in schedules {
        if schedule.task_type == ScheduleTaskType::PluginTask && schedule.plugin.as_deref() == Some(id) {
            let task = schedule.task.as_deref().unwrap_or_default();
            push(PluginReferenceKind::Schedule, format!("{task} ({})", schedule.schedule));
        }
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{PluginHook, PluginHost};
    use tuliprox_core::model::{ConfigSource, ConfigTarget, PluginTargetOutput, SourcesConfig, TargetOutput};

    #[cfg(feature = "plugins")]
    #[test]
    fn plugin_update_targets_resolve_names_unknown_names_and_managed_bindings() {
        use shared::model::{ManagedChannelBinding, ManagedChannelStage, PluginRef};

        let reference = PluginRef::new("sports").expect("plugin id");
        let bound_input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            id: 7,
            name: "provider".into(),
            enabled: true,
            managed_channels: vec![reference.clone()],
            ..Default::default()
        });
        let mut direct = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        direct.id = 1;
        direct.name = "Direct".into();
        direct.managed_channels =
            vec![ManagedChannelBinding { plugin: reference.clone(), stage: ManagedChannelStage::default() }];
        let mut via_input = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        via_input.id = 2;
        via_input.name = "Via Input".into();
        let mut unrelated = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        unrelated.id = 3;
        unrelated.name = "Other".into();
        let sources = SourcesConfig {
            inputs: vec![bound_input],
            sources: vec![
                ConfigSource { inputs: vec!["provider".into()], targets: vec![direct.into(), via_input.into()] },
                ConfigSource { inputs: vec![], targets: vec![unrelated.into()] },
            ],
            ..Default::default()
        };

        let bound = resolve_plugin_update_targets(&sources, "sports", &[]).expect("managed bindings resolve");
        assert_eq!(bound.targets, [1, 2], "a target binding and a target consuming a bound input");
        assert_eq!(bound.target_names, ["Direct", "Via Input"]);

        let named = resolve_plugin_update_targets(&sources, "sports", &["via input".to_string()])
            .expect("a target name resolves case-insensitively");
        assert_eq!(named.targets, [2]);

        assert_eq!(
            resolve_plugin_update_targets(&sources, "sports", &["nope".to_string()]).unwrap_err(),
            tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget("nope".to_string())
        );
        assert_eq!(
            resolve_plugin_update_targets(&sources, "absent", &[]).unwrap_err(),
            tuliprox_plugins::PlaylistUpdateRequestError::Forbidden,
            "no binding means no update rather than an empty target"
        );
    }

    /// One plugin-bound target, one input it reads and one input it does not read.
    #[cfg(feature = "plugins")]
    fn plugin_update_sources() -> SourcesConfig {
        use shared::model::{ManagedChannelBinding, ManagedChannelStage, PluginRef};

        let reference = PluginRef::new("sports").expect("plugin id");
        let bound_input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            id: 7,
            name: "provider".into(),
            enabled: true,
            managed_channels: vec![reference.clone()],
            ..Default::default()
        });
        let unread_input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            id: 9,
            name: "other".into(),
            ..Default::default()
        });
        let mut direct = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        direct.id = 1;
        direct.name = "Direct".into();
        direct.managed_channels =
            vec![ManagedChannelBinding { plugin: reference, stage: ManagedChannelStage::default() }];
        SourcesConfig {
            inputs: vec![bound_input, unread_input],
            sources: vec![ConfigSource { inputs: vec!["provider".into()], targets: vec![direct.into()] }],
            ..Default::default()
        }
    }

    #[cfg(feature = "plugins")]
    #[tokio::test]
    async fn plugin_update_requests_pin_the_scope_and_refresh_only_their_inputs() {
        use shared::model::PlaylistUpdateScopeDto;

        let sources = plugin_update_sources();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let request = tuliprox_plugins::PlaylistUpdateRequest {
            plugin_id: "sports".into(),
            targets: vec![],
            stored_inputs: false,
        };

        let queue = crate::api::model::ChannelSubmit(sender);
        let run_id = enqueue_plugin_playlist_update(&sources, &queue, &request).expect("binding resolves");
        let queued = receiver.recv().await.expect("request queued");

        assert_eq!(queued.targets.targets, [1]);
        assert_eq!(queued.targets.inputs, [7], "only the input the target reads is refreshed");
        assert_eq!(
            queued.expected_scope.as_ref().map(PlaylistUpdateScopeDto::revision),
            Some(sources.playlist_update_scope().revision()),
            "the run is pinned to the resolved sources snapshot"
        );
        assert_eq!(queued.run_id.to_string(), run_id);
        assert_eq!(queued.pre_processed_inputs, None, "a plain request asks the providers");
    }

    #[cfg(feature = "plugins")]
    #[tokio::test]
    async fn a_stored_inputs_request_loads_every_input_it_reads_from_storage() {
        let sources = plugin_update_sources();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let request = tuliprox_plugins::PlaylistUpdateRequest {
            plugin_id: "sports".into(),
            targets: vec![],
            stored_inputs: true,
        };

        let queue = crate::api::model::ChannelSubmit(sender);
        let run_id = enqueue_plugin_playlist_update(&sources, &queue, &request).expect("binding resolves");
        let queued = receiver.recv().await.expect("request queued");

        assert_eq!(queued.targets.targets, [1]);
        let stored: Vec<String> =
            queued.pre_processed_inputs.iter().flatten().map(std::string::ToString::to_string).collect();
        assert_eq!(stored, ["provider"], "the input the target reads loads its stored playlist");
        assert!(queued.expected_scope.is_some(), "the run is still pinned to the resolved sources");
        assert_eq!(queued.run_id.to_string(), run_id);
    }

    #[cfg(feature = "plugins")]
    #[test]
    fn named_plugin_update_targets_refresh_only_their_inputs() {
        let sources = plugin_update_sources();
        let named =
            resolve_plugin_update_targets(&sources, "sports", &["direct".to_string()]).expect("a target name resolves");
        assert_eq!(named.targets, [1]);
        assert_eq!(named.inputs, [7]);
        assert_eq!(resolve_plugin_update_targets(&sources, "sports", &[]).expect("bindings").inputs, [7]);
    }

    #[cfg(feature = "plugins")]
    #[test]
    fn plugin_update_targets_skip_disabled_inputs_and_targets_and_reject_named_disabled_targets() {
        use shared::model::{ManagedChannelBinding, ManagedChannelStage, PluginRef};

        let sports = PluginRef::new("sports").expect("plugin id");
        let only_disabled = PluginRef::new("only-disabled").expect("plugin id");

        let enabled_bound_input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            id: 7,
            name: "enabled-provider".into(),
            enabled: true,
            managed_channels: vec![sports.clone()],
            ..Default::default()
        });
        let disabled_bound_input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            id: 8,
            name: "disabled-provider".into(),
            enabled: false,
            managed_channels: vec![sports.clone(), only_disabled.clone()],
            ..Default::default()
        });
        let disabled_extra_input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            id: 9,
            name: "disabled-extra".into(),
            enabled: false,
            ..Default::default()
        });

        let mut enabled_direct = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        enabled_direct.id = 1;
        enabled_direct.name = "Enabled Direct".into();
        enabled_direct.enabled = true;
        enabled_direct.managed_channels =
            vec![ManagedChannelBinding { plugin: sports.clone(), stage: ManagedChannelStage::default() }];

        let mut disabled_direct = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        disabled_direct.id = 2;
        disabled_direct.name = "Disabled Direct".into();
        disabled_direct.enabled = false;
        disabled_direct.managed_channels = vec![
            ManagedChannelBinding { plugin: sports, stage: ManagedChannelStage::default() },
            ManagedChannelBinding { plugin: only_disabled, stage: ManagedChannelStage::default() },
        ];

        let mut enabled_via_disabled_input = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        enabled_via_disabled_input.id = 3;
        enabled_via_disabled_input.name = "Enabled Via Disabled Input".into();
        enabled_via_disabled_input.enabled = true;

        let mut disabled_via_enabled_input = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        disabled_via_enabled_input.id = 4;
        disabled_via_enabled_input.name = "Disabled Via Enabled Input".into();
        disabled_via_enabled_input.enabled = false;

        let sources = SourcesConfig {
            inputs: vec![enabled_bound_input, disabled_bound_input, disabled_extra_input],
            sources: vec![
                ConfigSource {
                    inputs: vec!["enabled-provider".into(), "disabled-extra".into()],
                    targets: vec![enabled_direct.into(), disabled_direct.into(), disabled_via_enabled_input.into()],
                },
                ConfigSource {
                    inputs: vec!["disabled-provider".into()],
                    targets: vec![enabled_via_disabled_input.into()],
                },
            ],
            ..Default::default()
        };

        let bound = resolve_plugin_update_targets(&sources, "sports", &[]).expect("enabled binding resolves");
        assert_eq!(bound.targets, [1]);
        assert_eq!(bound.target_names, ["Enabled Direct"]);
        assert_eq!(bound.inputs, [7]);

        assert_eq!(
            resolve_plugin_update_targets(&sources, "only-disabled", &[]).unwrap_err(),
            tuliprox_plugins::PlaylistUpdateRequestError::Forbidden,
        );

        assert_eq!(
            resolve_plugin_update_targets(&sources, "sports", &["Disabled Direct".to_string()]).unwrap_err(),
            tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget("Disabled Direct".to_string()),
        );
        assert_eq!(
            resolve_plugin_update_targets(
                &sources,
                "sports",
                &["Enabled Direct".to_string(), "disabled direct".to_string()],
            )
            .unwrap_err(),
            tuliprox_plugins::PlaylistUpdateRequestError::UnknownTarget("disabled direct".to_string()),
        );

        let named = resolve_plugin_update_targets(&sources, "sports", &["Enabled Direct".to_string()])
            .expect("enabled named target resolves");
        assert_eq!(named.targets, [1]);
        assert_eq!(named.inputs, [7]);
    }

    #[derive(Clone)]
    struct ManagedHost;
    impl PluginHost for ManagedHost {
        fn provides(&self, hook: PluginHook, plugin: &str) -> bool {
            hook == PluginHook::ManagedChannels && plugin == "sports-bridge"
        }
    }
    #[test]
    fn managed_bindings_are_validated_and_reported_for_uninstall() {
        use shared::model::{ManagedChannelBinding, PluginRef, PluginReferenceKind};
        let reference = PluginRef::new("sports-bridge").unwrap();
        let input = std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            enabled: true,
            name: "provider".into(),
            managed_channels: vec![reference.clone()],
            ..Default::default()
        });
        let mut target = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        target.name = "TV".into();
        target.managed_channels =
            vec![ManagedChannelBinding { plugin: reference, stage: shared::model::ManagedChannelStage::default() }];
        let sources = SourcesConfig {
            inputs: vec![input.clone()],
            sources: vec![ConfigSource { inputs: vec![input.name.clone()], targets: vec![target.into()] }],
            ..Default::default()
        };
        assert!(validate_plugin_refs(&ManagedHost, &sources).is_ok());
        let error = validate_plugin_refs(&shared::model::NoPlugins, &sources).unwrap_err().to_string();
        assert!(error.contains("input provider"));
        assert!(error.contains("target TV"));
        let usage = plugin_references("sports-bridge", &sources, &[]);
        assert!(usage
            .iter()
            .any(|entry| entry.kind == PluginReferenceKind::InputManagedChannels && entry.name == "provider"));
        assert!(usage
            .iter()
            .any(|entry| entry.kind == PluginReferenceKind::TargetManagedChannels && entry.name == "TV"));
    }

    #[derive(Clone)]
    struct TestHost {
        output_format: Option<String>,
    }

    impl PluginHost for TestHost {
        fn provides(&self, hook: PluginHook, plugin: &str) -> bool {
            hook == PluginHook::RenderOutput && plugin == "custom-out"
        }

        fn output_format(&self, plugin: &str) -> Option<String> {
            if plugin == "custom-out" {
                self.output_format.clone()
            } else {
                None
            }
        }
    }

    fn sources_with_output(format: Option<&str>) -> SourcesConfig {
        let mut target = ConfigTarget::from(&shared::model::ConfigTargetDto::default());
        target.name = "t1".into();
        target.output = vec![TargetOutput::Plugin(PluginTargetOutput {
            plugin: "custom-out".into(),
            format: format.map(String::from),
            filename: None,
            plugin_config: serde_json::Map::new(),
            filter: None,
        })];
        SourcesConfig {
            sources: vec![ConfigSource { inputs: vec![], targets: vec![target.into()] }],
            ..SourcesConfig::default()
        }
    }

    fn plugin_task_schedule(expression: &str) -> tuliprox_core::model::ScheduleConfig {
        tuliprox_core::model::ScheduleConfig {
            schedule: expression.to_string(),
            task_type: shared::model::ScheduleTaskType::PluginTask,
            targets: None,
            plugin: Some("sports".to_string()),
            task: Some("refresh".to_string()),
        }
    }

    #[test]
    fn validate_plugin_schedules_rejects_an_invalid_cron_expression_with_a_clear_message() {
        // No plugin host: only the shape and the expression are checked.
        let plugins = AppPlugins::default();
        let err = validate_plugin_schedules(&plugins, &[plugin_task_schedule("every day at noon")])
            .expect_err("an unparsable expression is a config error");
        let message = err.to_string();
        assert!(message.contains("schedule `every day at noon`: invalid cron expression"), "{message}");
        validate_plugin_schedules(&plugins, &[plugin_task_schedule("0 0 4 * * * *")]).expect("a valid expression");
    }

    /// Starting must survive a reference to a plugin that is gone. The problems are still found —
    /// `validate_plugin_refs` reports them — but the boot path only logs them, so the server comes up
    /// and every other input and target keeps running.
    #[test]
    fn a_missing_plugin_never_keeps_the_server_down() {
        let plugins = AppPlugins::default();
        let sources = SourcesConfig {
            inputs: vec![std::sync::Arc::new(tuliprox_core::model::ConfigInput {
                name: "youtbepl".into(),
                input_type: shared::model::InputType::Plugin,
                plugin: Some("youtube-input".into()),
                // A disabled input never runs, so it needs no plugin.
                enabled: true,
                ..tuliprox_core::model::ConfigInput::default()
            })],
            ..SourcesConfig::default()
        };
        let schedules = [plugin_task_schedule("0 0 4 * * * *")];

        // Still detected, so the log names what is ignored. (The schedule check needs a loaded
        // plugin system to know which tasks exist; without one it checks the shape only.)
        assert!(validate_plugin_refs(&plugins, &sources).is_err());

        // And reported without failing: the boot path calls exactly this and returns the plugins.
        report_unsatisfied_plugin_refs(&plugins, &sources, &schedules);
    }

    fn plugin_input(name: &str, plugin: &str) -> std::sync::Arc<tuliprox_core::model::ConfigInput> {
        std::sync::Arc::new(tuliprox_core::model::ConfigInput {
            name: name.into(),
            input_type: shared::model::InputType::Plugin,
            plugin: Some(plugin.into()),
            enabled: true,
            ..tuliprox_core::model::ConfigInput::default()
        })
    }

    /// A reload keeps a reference a deleted plugin already broke (so an unrelated edit still applies),
    /// but a reference it adds is rejected — and the error names only the new one.
    #[test]
    fn a_reload_rejects_only_the_plugin_references_it_introduces() {
        let plugins = AppPlugins::default();
        let current =
            SourcesConfig { inputs: vec![plugin_input("youtbepl", "youtube-input")], ..SourcesConfig::default() };

        validate_new_plugin_refs(&plugins, &current, &current.clone()).expect("a carried-over reference is kept");

        let next = SourcesConfig {
            inputs: vec![plugin_input("youtbepl", "youtube-input"), plugin_input("other", "not-installed")],
            ..SourcesConfig::default()
        };
        let message = validate_new_plugin_refs(&plugins, &current, &next).expect_err("a new one is not").to_string();
        assert!(message.contains("input other: no loaded plugin not-installed"), "{message}");
        assert!(!message.contains("youtbepl"), "the carried-over reference is not blamed: {message}");
    }

    #[test]
    fn plugin_references_lists_inputs_outputs_filters_and_schedules_naming_the_plugin() {
        use shared::model::{PluginReferenceDto, PluginReferenceKind};
        let mut sources = sources_with_output(None);
        let disabled =
            tuliprox_core::model::ConfigInput { enabled: false, ..(*plugin_input("off", "custom-out")).clone() };
        sources.inputs =
            vec![plugin_input("on", "custom-out"), std::sync::Arc::new(disabled), plugin_input("unrelated", "other")];
        let schedule = tuliprox_core::model::ScheduleConfig {
            plugin: Some("custom-out".to_string()),
            ..plugin_task_schedule("0 0 4 * * * *")
        };

        let found = plugin_references("custom-out", &sources, &[schedule, plugin_task_schedule("0 0 5 * * * *")]);

        let entry = |kind, name: &str| PluginReferenceDto { kind, name: name.to_string() };
        assert_eq!(
            found,
            [
                entry(PluginReferenceKind::Input, "on"),
                entry(PluginReferenceKind::Input, "off"),
                entry(PluginReferenceKind::TargetOutput, "t1"),
                entry(PluginReferenceKind::Schedule, "refresh (0 0 4 * * * *)"),
            ]
        );
        assert_eq!(plugin_references("nobody", &sources, &[]), []);
    }

    #[test]
    fn validate_plugin_refs_rejects_target_format_when_plugin_declares_none() {
        let host = TestHost { output_format: None };
        let sources = sources_with_output(Some("csv"));
        let err = validate_plugin_refs(&host, &sources).expect_err("should reject format when plugin declares none");
        assert!(err.to_string().contains("target t1: plugin custom-out"));
    }

    #[test]
    fn validate_plugin_refs_allows_target_to_omit_format() {
        let host = TestHost { output_format: Some("tsv".into()) };
        let sources = sources_with_output(None);
        assert!(validate_plugin_refs(&host, &sources).is_ok());
    }

    #[test]
    fn validate_plugin_refs_rejects_mismatched_target_format() {
        let host = TestHost { output_format: Some("tsv".into()) };
        let sources = sources_with_output(Some("csv"));
        let err = validate_plugin_refs(&host, &sources).expect_err("should reject mismatched format");
        assert!(err.to_string().contains("plugin custom-out renders `tsv`, not `csv`"));
    }

    #[derive(Clone, Default)]
    struct MediaFetchTestHost {
        plugin_id: String,
    }

    impl PluginHost for MediaFetchTestHost {
        fn provides(&self, hook: PluginHook, plugin: &str) -> bool {
            hook == PluginHook::MediaFetch && plugin == self.plugin_id
        }
    }

    #[test]
    fn validate_plugin_refs_accepts_media_fetch_plugin_for_input() {
        let host = MediaFetchTestHost { plugin_id: "media-provider".into() };
        let sources =
            SourcesConfig { inputs: vec![plugin_input("movies", "media-provider")], ..SourcesConfig::default() };
        assert!(validate_plugin_refs(&host, &sources).is_ok());

        let missing =
            SourcesConfig { inputs: vec![plugin_input("movies", "unknown-plugin")], ..SourcesConfig::default() };
        assert!(validate_plugin_refs(&host, &missing).is_err());
    }
}
