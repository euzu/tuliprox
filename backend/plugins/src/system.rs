use crate::{
    dispatch::HookDispatcher,
    epg_hooks,
    events::EventQueue,
    filter_batch,
    header_inject::HeaderCache,
    input_provider,
    loaded_spool::{LoadedSpool, SpoolView, MAX_SPOOL_PLUGINS},
    manifest::Capabilities,
    mcp_tools::McpToolCache,
    media_provider,
    metrics::MetricsCache,
    output_provider,
    registry::{Registry, RegistrySnapshot},
    runtime::{Runtime, RuntimeConfig},
    state::{PluginServices, Shared},
    strategy,
    tasks::TaskRunner,
};
use shared::{
    error::TuliproxError,
    model::{
        EpgProgramme, HookCtx, PlaylistGroup, PlaylistItem, PluginAbort, PluginChannelProgrammes, PluginChnoMap,
        PluginDuplicateGroup, PluginEpgChannel, PluginGroupMerge, PluginHook, PluginHost, PluginInputRequest,
        PluginKeepers, PluginMatchRequest, PluginOutputRequest, PluginRunReport, PluginScopes, PluginSortKeys,
    },
};
use std::{borrow::Cow, sync::Arc};
use tuliprox_core::model::PluginsConfig;

struct SpooledLoad {
    snapshot: Arc<RegistrySnapshot>,
    view: SpoolView,
}

struct Inner {
    /// Serializes upload, approve, enable, disable, uninstall and settings saves.
    install: tokio::sync::Mutex<()>,
    registry: Arc<Registry>,
    shared: Arc<Shared>,
    // Per-module state, built once
    // at load; a reload swaps the registry snapshot, never these.
    events: EventQueue,
    metrics: MetricsCache,
    headers: HeaderCache,
    resolve_cache: crate::media_resolve::ResolveCache,
    tasks: TaskRunner,
    managed: crate::managed_channels::ManagedSnapshots,
    /// `playlist.loaded` runs of background plugins, one per plugin and input.
    background_loaded: Arc<crate::background_loaded::BackgroundLoaded<SpooledLoad>>,
    /// Where loads wait for the background `playlist.loaded` plugins.
    spool_dir: std::path::PathBuf,
    /// The MCP tools derived from the registry snapshot.
    mcp_tools: McpToolCache,
    // Declared last: the engine and its epoch ticker go after the registry,
    // which holds compiled components of this engine.
    runtime: Arc<Runtime>,
}

impl Drop for Inner {
    fn drop(&mut self) { crate::loaded_spool::cleanup_instance_spool_dir(&self.spool_dir); }
}

/// The wasm plugin host. Cheap to clone; all clones share one engine, one epoch
/// ticker thread and one registry.
///
/// Every hook invocation runs each plugin in a fresh instance, created lazily
/// (only for plugins that run that hook and whose scope matches an item) and
/// dropped at the end, so no state leaks across runs. There is no
/// target-run scope yet, so an instance lives for one hook call over one input,
/// not for the whole target run.
#[derive(Clone)]
pub struct PluginSystem {
    inner: Arc<Inner>,
}

impl PluginSystem {
    /// Start the plugin system and load the plugins under `config.directory`.
    ///
    /// Returns `None` when plugins are disabled. Plugins that fail to load are
    /// recorded with their reason (`Invalid`, `PendingApproval`) and never stop
    /// the others or the server. Later directory changes are picked up by the
    /// registry's watcher.
    ///
    /// This compiles components, which is CPU-bound and synchronous: call it
    /// from `tokio::task::spawn_blocking`.
    pub fn load(config: &PluginsConfig, services: PluginServices) -> Result<Option<Self>, TuliproxError> {
        if !config.enabled {
            return Ok(None);
        }
        let runtime = Arc::new(Runtime::new(RuntimeConfig::from_config(config))?);
        let shared = Arc::new(Shared::new(services));
        let registry = Arc::new(Registry::load(config, &runtime, &shared));
        let spool_root = shared.data_dir.join(".loaded-spool");
        let spool_dir = crate::loaded_spool::instance_spool_dir(&spool_root);
        crate::loaded_spool::prepare_spool_dir(&spool_root, &spool_dir);
        if let Err(err) = registry.watch() {
            log::warn!("plugins will not hot reload: {err}");
        }
        Ok(Some(Self {
            inner: Arc::new(Inner {
                install: tokio::sync::Mutex::new(()),
                registry,
                managed: crate::managed_channels::ManagedSnapshots::new(shared.data_dir.join(".managed-channels")),
                shared,
                events: EventQueue::new(config),
                metrics: MetricsCache::new(config),
                headers: HeaderCache::new(config),
                resolve_cache: crate::media_resolve::ResolveCache::new(),
                tasks: TaskRunner::new(config),
                background_loaded: Arc::default(),
                spool_dir,
                mcp_tools: McpToolCache::default(),
                runtime,
            }),
        }))
    }

    /// Re-scan with a changed `plugins:` config (config hot reload).
    /// Synchronous like [`PluginSystem::load`].
    pub fn reload(&self, config: &PluginsConfig) {
        self.inner.headers.set_ttl(config);
        self.inner.resolve_cache.clear();
        self.inner.registry.reload(config);
    }

    /// Ids of every plugin directory found, in run order.
    pub fn plugin_ids(&self) -> Vec<String> {
        self.inner.registry.snapshot().plugins.iter().map(|plugin| plugin.id.to_string()).collect()
    }

    pub(crate) fn install_mutex(&self) -> &tokio::sync::Mutex<()> { &self.inner.install }

    pub(crate) fn registry(&self) -> &Arc<Registry> { &self.inner.registry }

    pub(crate) fn runtime(&self) -> &Arc<Runtime> { &self.inner.runtime }

    pub(crate) fn shared(&self) -> &Arc<Shared> { &self.inner.shared }

    /// A receiver that sees a new value after every registry reload (config
    /// reload, settings save, directory change). The event bridge rebuilds
    /// its mask on it, and the app invalidates messaging's channel set.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<u64> { self.inner.registry.changes() }

    pub(crate) fn events(&self) -> &EventQueue { &self.inner.events }

    pub(crate) fn metrics(&self) -> &MetricsCache { &self.inner.metrics }

    pub(crate) fn headers(&self) -> &HeaderCache { &self.inner.headers }

    pub(crate) fn tasks(&self) -> &TaskRunner { &self.inner.tasks }

    pub(crate) fn mcp_tool_cache(&self) -> &McpToolCache { &self.inner.mcp_tools }

    pub async fn fetch_media_catalog_snapshot(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &PluginInputRequest<'_>,
    ) -> Result<tuliprox_media_server::MediaServerCatalogSnapshot, String> {
        media_provider::fetch_media_catalog_snapshot(&self.dispatcher(), plugin, ctx, request).await
    }

    pub async fn resolve_stream(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &shared::model::PluginStreamRequest<'_>,
    ) -> Result<shared::model::PluginStreamTarget, String> {
        crate::media_resolve::resolve_stream(&self.dispatcher(), &self.inner.resolve_cache, plugin, ctx, request).await
    }

    pub async fn resolve_image(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &shared::model::PluginImageRequest<'_>,
    ) -> Result<shared::model::PluginStreamTarget, String> {
        crate::media_resolve::resolve_image(&self.dispatcher(), &self.inner.resolve_cache, plugin, ctx, request).await
    }

    pub fn input_form_secret_paths(&self, plugin_id: &str) -> Option<Vec<String>> {
        let snapshot = self.registry().snapshot();
        let record = snapshot.get(plugin_id)?;
        record.manifest.as_ref()?;
        Some(record.input_form_secret_paths.clone())
    }

    pub fn is_options_rpc(&self, plugin_id: &str, method: &str) -> bool {
        let snapshot = self.registry().snapshot();
        let Some(record) = snapshot.get(plugin_id) else {
            return false;
        };
        record.is_options_rpc(method)
    }
}

impl PluginSystem {
    pub(crate) fn dispatcher(&self) -> HookDispatcher<'_> {
        HookDispatcher::new(&self.inner.runtime, self.inner.registry.snapshot())
    }
}

/// Every hook goes through the [`HookDispatcher`]: scope pre-filter, batching,
/// priority chaining, the sparse merge and stats. Fail-open unless a plugin
/// asks for `fail_mode: abort-target`.
impl PluginHost for PluginSystem {
    fn wants(&self, hook: PluginHook, _target: &str) -> bool { self.dispatcher().wants(hook) }

    fn scope(&self, hook: PluginHook, _ctx: &HookCtx<'_>) -> Option<PluginScopes> { self.dispatcher().scope(hook) }

    async fn on_stage(
        &self,
        hook: PluginHook,
        ctx: &HookCtx<'_>,
        items: &mut Vec<PlaylistItem>,
        report: &mut PluginRunReport,
    ) -> Result<(), PluginAbort> {
        if items.is_empty() {
            return Ok(());
        }
        self.dispatcher().run_playlist_hook(hook, ctx, items, report).await
    }

    async fn on_playlist_loaded(
        &self,
        ctx: &HookCtx<'_>,
        items: &mut Vec<PlaylistItem>,
        report: &mut PluginRunReport,
    ) -> Result<(), PluginAbort> {
        if items.is_empty() {
            return Ok(());
        }
        self.dispatcher().run_playlist_loaded(ctx, items, report).await
    }

    fn background_loaded_scope(&self, _ctx: &HookCtx<'_>) -> Option<PluginScopes> {
        let scopes: Vec<_> = self.dispatcher().background_loaded().into_iter().map(|(_, scope)| scope).collect();
        (!scopes.is_empty()).then_some(PluginScopes(scopes))
    }

    fn observe_playlist_loaded(
        &self,
        ctx: &HookCtx<'_>,
        items: &mut dyn Iterator<Item = Cow<'_, PlaylistItem>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let snapshot = self.inner.registry.snapshot();
        let plugins = HookDispatcher::new(&self.inner.runtime, Arc::clone(&snapshot)).background_loaded();
        if plugins.is_empty() {
            return Box::pin(std::future::ready(()));
        }
        if plugins.len() > MAX_SPOOL_PLUGINS {
            log::warn!(
                "{} plugins run playlist.loaded in the background; only the first {MAX_SPOOL_PLUGINS} are served",
                plugins.len()
            );
        }
        let input: Arc<str> = Arc::from(ctx.input.unwrap_or_default());
        let scopes: Vec<_> = plugins.iter().map(|(_, scope)| Arc::clone(scope)).collect();
        let spool = match LoadedSpool::write(&self.inner.spool_dir, &scopes, items) {
            Ok(spool) => Arc::new(spool),
            Err(err) => {
                log::warn!("playlist.loaded of `{input}`: cannot spool the load for the background plugins: {err}");
                return Box::pin(std::future::ready(()));
            }
        };
        if self.inner.shared.inline_background_loaded {
            let mut runs = Vec::new();
            for (slot, (plugin, _)) in plugins.into_iter().enumerate().take(MAX_SPOOL_PLUGINS) {
                if spool.count(slot) > 0 {
                    runs.push((plugin, SpoolView::new(Arc::clone(&spool), slot)));
                }
            }
            let system = self.clone();
            return Box::pin(async move {
                for (plugin, view) in runs {
                    if !snapshot_valid_for_loaded_pass(&system.inner.registry.snapshot(), &snapshot, &plugin) {
                        continue;
                    }
                    HookDispatcher::new(&system.inner.runtime, Arc::clone(&snapshot))
                        .observe_playlist_loaded(&plugin, &input, view)
                        .await;
                }
            });
        }
        for (slot, (plugin, _)) in plugins.into_iter().enumerate().take(MAX_SPOOL_PLUGINS) {
            if spool.count(slot) == 0 {
                self.inner.background_loaded.discard_waiting(&plugin, &input);
                continue;
            }
            let load = SpooledLoad { snapshot: Arc::clone(&snapshot), view: SpoolView::new(Arc::clone(&spool), slot) };
            let system = self.clone();
            self.inner.background_loaded.submit(plugin, Arc::clone(&input), load, move |plugin, input, load| {
                let system = system.clone();
                async move {
                    if !snapshot_valid_for_loaded_pass(&system.inner.registry.snapshot(), &load.snapshot, &plugin) {
                        return;
                    }
                    HookDispatcher::new(&system.inner.runtime, load.snapshot)
                        .observe_playlist_loaded(&plugin, &input, load.view)
                        .await;
                }
            });
        }
        Box::pin(std::future::ready(()))
    }

    async fn managed_channels(
        &self,
        plugin: &str,
        request: &shared::model::ManagedChannelRequest<'_>,
        report: &mut PluginRunReport,
    ) -> Result<shared::model::ManagedChannelsOutput, PluginAbort> {
        self.inner.managed.reconcile(&self.dispatcher(), plugin, request, report).await
    }

    fn provides(&self, hook: PluginHook, plugin: &str) -> bool { self.dispatcher().named(hook, plugin).is_some() }

    fn fingerprint(&self, hook: PluginHook) -> Option<String> { self.dispatcher().fingerprint(hook) }

    async fn after_sort(
        &self,
        ctx: &HookCtx<'_>,
        items: &[&PlaylistItem],
        report: &mut PluginRunReport,
    ) -> Result<Option<Vec<usize>>, PluginAbort> {
        if items.is_empty() {
            return Ok(None);
        }
        strategy::after_sort(&self.dispatcher(), ctx, items, report).await
    }

    async fn sort_keys(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        items: &[&PlaylistItem],
        report: &mut PluginRunReport,
    ) -> Result<Option<PluginSortKeys>, PluginAbort> {
        strategy::sort_keys(&self.dispatcher(), plugin, ctx, items, report).await
    }

    async fn assign_chno(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        items: &[&PlaylistItem],
        report: &mut PluginRunReport,
    ) -> Result<Option<PluginChnoMap>, PluginAbort> {
        strategy::assign_chno(&self.dispatcher(), plugin, ctx, items, report).await
    }

    async fn resolve_duplicates(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        groups: &[PluginDuplicateGroup<'_>],
        report: &mut PluginRunReport,
    ) -> Result<Option<PluginKeepers>, PluginAbort> {
        strategy::resolve_duplicates(&self.dispatcher(), plugin, ctx, groups, report).await
    }

    async fn merge_groups(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        groups: &[String],
        report: &mut PluginRunReport,
    ) -> Result<Option<PluginGroupMerge>, PluginAbort> {
        strategy::merge_groups(&self.dispatcher(), plugin, ctx, groups, report).await
    }

    async fn eval_filter_batch(
        &self,
        plugin: &str,
        func: &str,
        args: &[String],
        ctx: &HookCtx<'_>,
        items: &[&PlaylistItem],
        report: &mut PluginRunReport,
    ) -> Vec<bool> {
        filter_batch::eval_filter_batch(&self.dispatcher(), plugin, func, args, ctx, items, report).await
    }

    async fn on_epg_loaded(
        &self,
        ctx: &HookCtx<'_>,
        channels: &mut Vec<PluginEpgChannel>,
        report: &mut PluginRunReport,
    ) {
        epg_hooks::on_epg_loaded(&self.dispatcher(), ctx, channels, report).await;
    }

    async fn transform_programmes(
        &self,
        ctx: &HookCtx<'_>,
        programmes: &mut Vec<EpgProgramme>,
        report: &mut PluginRunReport,
    ) {
        epg_hooks::transform_programmes(&self.dispatcher(), ctx, programmes, report).await;
    }

    async fn enrich_programmes(
        &self,
        ctx: &HookCtx<'_>,
        channels: &mut [PluginChannelProgrammes],
        report: &mut PluginRunReport,
    ) {
        epg_hooks::enrich_programmes(&self.dispatcher(), ctx, channels, report).await;
    }

    async fn match_channels(
        &self,
        ctx: &HookCtx<'_>,
        requests: &[PluginMatchRequest<'_>],
        report: &mut PluginRunReport,
    ) -> Vec<Option<String>> {
        epg_hooks::match_channels(&self.dispatcher(), ctx, requests, report).await
    }

    async fn enrich_metadata(
        &self,
        ctx: &HookCtx<'_>,
        item: &PlaylistItem,
        metadata_json: &str,
        report: &mut PluginRunReport,
    ) -> Option<String> {
        epg_hooks::enrich_metadata(&self.dispatcher(), ctx, item, metadata_json, report).await
    }

    async fn fetch_playlist(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &PluginInputRequest<'_>,
    ) -> Result<Vec<PlaylistItem>, String> {
        input_provider::fetch_playlist(&self.dispatcher(), plugin, ctx, request).await
    }

    async fn fetch_media_catalog(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &PluginInputRequest<'_>,
    ) -> Result<Vec<PlaylistGroup>, String> {
        media_provider::fetch_media_catalog(&self.dispatcher(), plugin, ctx, request).await
    }

    async fn resolve_stream(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &shared::model::PluginStreamRequest<'_>,
    ) -> Result<shared::model::PluginStreamTarget, String> {
        self.resolve_stream(plugin, ctx, request).await
    }

    async fn resolve_image(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &shared::model::PluginImageRequest<'_>,
    ) -> Result<shared::model::PluginStreamTarget, String> {
        self.resolve_image(plugin, ctx, request).await
    }

    async fn fetch_epg(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &PluginInputRequest<'_>,
    ) -> Result<Vec<(PluginEpgChannel, Vec<EpgProgramme>)>, String> {
        input_provider::fetch_epg(&self.dispatcher(), plugin, ctx, request).await
    }

    fn output_format(&self, plugin: &str) -> Option<String> {
        output_provider::output_format(&self.dispatcher(), plugin)
    }

    async fn render_output(
        &self,
        plugin: &str,
        ctx: &HookCtx<'_>,
        request: &PluginOutputRequest<'_>,
        items: &[&PlaylistItem],
    ) -> Result<(), String> {
        output_provider::render_output(&self.dispatcher(), plugin, ctx, request, items).await
    }
}

fn snapshot_valid_for_loaded_pass(current: &RegistrySnapshot, queued: &RegistrySnapshot, plugin: &str) -> bool {
    let now = current.get(plugin).filter(|record| record.runs(PluginHook::PlaylistLoaded));
    same_approval(
        now.and_then(|record| record.approval_identity()),
        queued.get(plugin).and_then(|record| record.approval_identity()),
    )
}

/// A queued pass runs only with the code and capabilities the operator approves now.
fn same_approval(current: Option<(&str, Capabilities)>, queued: Option<(&str, Capabilities)>) -> bool {
    current.is_some() && current == queued
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PluginServices;

    #[test]
    fn a_queued_pass_runs_only_while_its_approval_is_the_current_one() {
        let with_process = Capabilities { process: true, ..Capabilities::default() };
        let plain = Capabilities::default();
        assert!(same_approval(Some(("a1", plain)), Some(("a1", plain))), "unchanged approval runs");
        assert!(!same_approval(Some(("a1", plain)), Some(("a1", with_process))), "a revoked capability drops it");
        assert!(!same_approval(Some(("b2", plain)), Some(("a1", plain))), "replaced code drops it");
        assert!(!same_approval(None, Some(("a1", plain))), "a disabled plugin drops it");
        assert!(!same_approval(None, None));
    }

    #[test]
    fn loading_two_plugin_systems_in_same_data_dir_keeps_separate_spool_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = PluginsConfig {
            enabled: true,
            directory: dir.path().join("plugins").to_string_lossy().into(),
            ..Default::default()
        };
        let first = PluginSystem::load(&cfg, PluginServices::new(reqwest::Client::new(), dir.path().to_path_buf()))
            .expect("load first")
            .expect("enabled");
        let sentinel = first.inner.spool_dir.join("active.spool");
        std::fs::write(&sentinel, b"in-flight").expect("write sentinel");

        let second = PluginSystem::load(&cfg, PluginServices::new(reqwest::Client::new(), dir.path().to_path_buf()))
            .expect("load second")
            .expect("enabled");

        assert_ne!(first.inner.spool_dir, second.inner.spool_dir);
        assert!(sentinel.exists(), "second instance must not clear first instance's spool");
    }
}
