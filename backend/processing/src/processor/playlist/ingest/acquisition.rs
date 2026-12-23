use super::{
    super::transform::group_mapped_items,
    apply_playlist_fetch_outcome, apply_staged_overlay_groups, cluster_is_configured, collect_effective_skip_clusters,
    filter_skipped_clusters_from_source, neutralize_overlaid_cluster_facts, report_force_updates,
    should_apply_staged_overlay, stalker_checkpoint_message,
    status::{
        cached_playlist_download_result, forced_empty_cluster_flags, in_run_reuse_playlist_download_result,
        report_forced_update_request, ClusterStatusSource,
    },
    telemetry::{
        finalize_input_telemetry, input_telemetry_for_fetch, is_cluster_input, merge_alias_quality_telemetry,
        persist_finalized_cluster_snapshots,
    },
    CacheStatusScope, InputDownloadResult, InputRunOutcome, LibraryProvider, MediaServerProvider, MusicLibraryProvider,
    MusicRadioProvider, PendingInputStatusUpdate, PlaylistDownloadResult, PlaylistProcessingContext,
    PlaylistUpdateExecutionRef, StalkerProvider, TvChannelProvider, PIPELINE_TRANSPARENCY_CLUSTERS,
};
use crate::{input_cache, metadata_sink::MetadataUpdateSink, processor::StalkerRefreshMode};
use log::{debug, warn};
use shared::{
    error::TuliproxError,
    model::{
        ClusterFlags, EventMessage, EventSink, HookCtx, InputRefreshPolicy, InputType, PlaylistItem,
        PlaylistUpdateDataSource, PlaylistUpdateProgressEvent, PluginAbort, PluginHook, PluginHost, PluginInputRequest,
        PluginRunReport, ProviderFetchFailure, VirtualId, XtreamCluster,
    },
    utils::sanitize_sensitive_info,
};
use std::sync::Arc;
use tuliprox_core::model::{plugin_persistence_override, AppConfig, ConfigInput};
use tuliprox_iptv::{
    error::ProviderErrorKind,
    provider::{
        BatchContainerProvider, M3uProvider, PlaylistFetch, PlaylistFetchRequest, PlaylistProvider,
        UnsupportedProvider, XtreamProvider,
    },
    xtream,
};
use tuliprox_repository::{
    get_input_media_server_playlist_file_path, load_input_playlist_as, persist_input_playlist_with_options,
    InputPlaylistPersistOptions, MemoryPlaylistSource, PlaylistSource,
};

/// Local discovery is not a provider Refresh policy. Both can require a fresh read.
#[derive(Clone, Copy)]
pub(super) enum InputAcquisition {
    Provider(InputRefreshPolicy),
    RescannedLibrary,
}

impl InputAcquisition {
    pub(super) fn refresh_policy(self) -> InputRefreshPolicy {
        match self {
            Self::Provider(policy) => policy,
            Self::RescannedLibrary => InputRefreshPolicy::NORMAL,
        }
    }

    pub(super) fn bypasses_cache(self) -> bool {
        match self {
            Self::Provider(policy) => policy.bypasses_cache(),
            Self::RescannedLibrary => true,
        }
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn playlist_download_from_input<E: EventSink, P: PluginHost>(
    client: &reqwest::Client,
    http_clients: Option<&Arc<tuliprox_core::model::HttpClients>>,
    app_config: &Arc<AppConfig>,
    events: &E,
    plugins: &P,
    execution: PlaylistUpdateExecutionRef<'_>,
    input: &ConfigInput,
    stalker_refresh_mode: StalkerRefreshMode,
    acquisition: InputAcquisition,
) -> PlaylistDownloadResult {
    let refresh_policy = acquisition.refresh_policy();
    let config = &*app_config.config.load();
    let storage_dir = &config.storage_dir;

    // Check Status
    let storage_path = input_cache::resolve_input_storage_path(storage_dir, &input.name).await;
    let status = input_cache::load_input_status(&storage_path);
    let cache_duration = input.cache_duration_seconds;

    // Ensure data directory exists
    match tokio::fs::try_exists(&storage_path).await {
        Ok(false) => {
            if let Err(err) = tokio::fs::create_dir_all(&storage_path).await {
                warn!("Failed to create input storage directory '{}': {err}", storage_path.display());
            }
        }
        Err(err) => {
            warn!("Failed to check existence of input storage directory '{}': {err}", storage_path.display());
        }
        Ok(true) => {}
    }

    let download_input_type = input.get_download_input_type();
    // Music radio inputs are synthesized from the current station
    // configuration, so a cached copy only ever serves stale
    // stations until the cache lapses. Fetching them is local and
    // free, so they always bypass the input cache.
    let synthesized_from_config = download_input_type == InputType::MusicRadio;
    // Use per-cluster cache for effective Xtream downloads.
    let use_per_cluster_cache = download_input_type.is_xtream();

    let mut xtream_clusters_to_download = Vec::new();
    let fully_cached = if use_per_cluster_cache {
        let skip_cluster = collect_effective_skip_clusters(input);
        let xtream_cache_candidates = xtream::requested_clusters(None, &skip_cluster);

        for cluster in xtream_cache_candidates {
            if acquisition.bypasses_cache()
                || synthesized_from_config
                || !input_cache::is_cache_valid(&status, cluster.as_ref(), cache_duration)
            {
                xtream_clusters_to_download.push(cluster);
            }
        }

        xtream_clusters_to_download.is_empty()
    } else {
        !acquisition.bypasses_cache()
            && !synthesized_from_config
            && input_cache::is_cache_valid(&status, "default", cache_duration)
    };
    let cluster_status_source = if use_per_cluster_cache || download_input_type == InputType::M3u {
        ClusterStatusSource::PerCluster
    } else {
        ClusterStatusSource::Default
    };

    let mut pending_status = PendingInputStatusUpdate::new(storage_path, status, cluster_status_source);
    if fully_cached {
        return cached_playlist_download_result(input, refresh_policy).with_pending_status(pending_status);
    }

    let provider_clusters = if is_cluster_input(download_input_type) {
        if use_per_cluster_cache {
            xtream_clusters_to_download.clone()
        } else {
            PIPELINE_TRANSPARENCY_CLUSTERS
                .into_iter()
                .filter(|cluster| cluster_is_configured(input, *cluster))
                .collect()
        }
    } else {
        Vec::new()
    };

    let request = PlaylistFetchRequest {
        app_config,
        config: &app_config.config.load(),
        // The default route's client. Each provider selects the client of the account it asks, so an
        // account without an assignment must not inherit the input's route.
        client,
        http_clients,
        input,
        xtream_clusters: Some(xtream_clusters_to_download.as_slice()),
        update_quality: refresh_policy.quality,
    };

    // Each arm builds the provider its input type needs and awaits it in place: the
    // provider types share no supertype, and building one is free, so this stays a match
    // and stays statically dispatched. What changed is the result - one named
    // `PlaylistFetch` instead of a six-element tuple assembled by position.
    let fetch = match download_input_type {
        InputType::M3u => {
            super::super::m3u_quality::effective_m3u_fetch(
                app_config,
                input,
                refresh_policy.quality,
                M3uProvider.fetch(&request).await,
            )
            .await
        }
        InputType::Xtream => XtreamProvider::new(events).fetch(&request).await,
        InputType::M3uBatch | InputType::XtreamBatch | InputType::StalkerBatch => {
            BatchContainerProvider.fetch(&request).await
        }
        InputType::Stalker => {
            StalkerProvider::new(stalker_refresh_mode, !config.disk_based_processing).fetch(&request).await
        }
        InputType::Library => LibraryProvider.fetch(&request).await,
        InputType::MusicLibrary => MusicLibraryProvider.fetch(&request).await,
        InputType::MusicRadio => MusicRadioProvider.fetch(&request).await,
        InputType::TvChannel => TvChannelProvider.fetch(&request).await,
        InputType::Plex | InputType::Emby | InputType::Jellyfin | InputType::Silo => {
            MediaServerProvider.fetch(&request).await
        }
        InputType::Plugin => {
            plugin_playlist_fetch(plugins, input, events, execution, refresh_policy, &pending_status.status).await
        }
        InputType::Staged => {
            UnsupportedProvider::new(
                "staged",
                format!("staged input '{}' was not resolved against a parent input", input.name),
            )
            .fetch(&request)
            .await
        }
    };
    // `ProviderErrorKind` has always been able to answer "is this worth
    // retrying, and does it need a human" - `needs_operator()` is exactly that
    // question - and nothing consumed the answer. Every fetch failure was
    // counted, logged and treated identically.
    if let Some(kind) = fetch.error_kind() {
        let worst = fetch
            .errors
            .iter()
            .max_by_key(|error| ProviderErrorKind::of_tuliprox(error))
            .map(|error| sanitize_sensitive_info(&error.to_string()).into_owned());
        events.emit(EventMessage::ProviderFetchFailed(ProviderFetchFailure {
            input: sanitize_sensitive_info(&input.name).into_owned().into(),
            provider: download_input_type.to_string().into(),
            kind: kind.into(),
            error_count: fetch.errors.len(),
            message: worst,
            retryable: kind.is_retryable(),
            needs_operator: kind.needs_operator(),
            partial: fetch.partial,
        }));
    }

    let cache_scope = if use_per_cluster_cache {
        CacheStatusScope::RequestedClusters(&xtream_clusters_to_download)
    } else {
        CacheStatusScope::Default
    };
    apply_playlist_fetch_outcome(
        events,
        execution.run_id,
        execution.execution_order,
        input,
        &mut pending_status.status,
        cache_scope,
        &fetch,
    );

    let input_telemetry = input_telemetry_for_fetch(
        input,
        refresh_policy,
        PlaylistUpdateDataSource::Provider,
        &provider_clusters,
        Some(&fetch),
    );
    PlaylistDownloadResult::from(fetch).with_input_telemetry(input_telemetry).with_pending_status(pending_status)
}

/// `type: plugin`: the playlist is whatever the named plugin's `fetch-playlist` returns, grouped the
/// way a parsed M3U is. The plugin gets the input's `url` and credentials as configured (all optional
/// for a plugin input). A plugin `Err`, trap or timeout fails the input like an unreachable provider;
/// the downstream path (persist, cache status, `on-playlist-loaded`) is the M3U one.
async fn plugin_playlist_fetch<E: EventSink, P: PluginHost>(
    plugins: &P,
    input: &ConfigInput,
    events: &E,
    execution: PlaylistUpdateExecutionRef<'_>,
    refresh_policy: InputRefreshPolicy,
    status: &input_cache::InputStatus,
) -> PlaylistFetch {
    let Some(plugin) = input.plugin.as_deref() else {
        return PlaylistFetch::failed(TuliproxError::ConfigInput(format!(
            "plugin input '{}' does not name a plugin",
            input.name
        )));
    };
    let is_media = plugins.provides(PluginHook::MediaFetch, plugin);
    let is_input = plugins.provides(PluginHook::FetchInput, plugin);
    // A plugin that was uninstalled or disabled leaves the input inactive: say so once, in the words of
    // the operator's own fix, instead of failing on the provider's generic answer. The input keeps its
    // last playlist (an empty result is never persisted) and every other input and target runs.
    if !is_media && !is_input {
        warn!(
            "plugin input '{}' is inactive: plugin '{plugin}' is not installed or not enabled. Install it under \
             Plugins, or remove the input.",
            input.name
        );
        return PlaylistFetch::failed(TuliproxError::ConfigInput(format!(
            "plugin input '{}' is inactive: plugin '{plugin}' is not installed or not enabled",
            input.name
        )));
    }
    let refresh = refresh_policy.bypasses_cache();
    let last_success_at = status
        .last_input_update
        .as_ref()
        .filter(|res| res.state == shared::model::PlaylistUpdateState::Success)
        .map(|res| res.timestamp)
        .or_else(|| {
            status.clusters.get("default").and_then(|c| {
                if c.status == input_cache::ClusterState::Ok && c.timestamp > 0 {
                    Some(c.timestamp)
                } else {
                    None
                }
            })
        });
    let ctx = HookCtx::new("").with_input(&input.name);
    let request = PluginInputRequest {
        input_name: &input.name,
        url: &input.url,
        username: input.username.as_deref(),
        password: input.password.as_deref(),
        options: &input.plugin_options,
        refresh,
        last_success_at,
        event_sink: Some(events),
        run_id: Some(execution.run_id),
        execution_order: Some(execution.execution_order),
        input_id: Some(input.id),
    };
    if is_media {
        match plugins.fetch_media_catalog(plugin, &ctx, &request).await {
            Ok(groups) => PlaylistFetch::groups(groups),
            Err(err) => PlaylistFetch::failed(TuliproxError::Download(format!(
                "plugin input '{}': {}",
                input.name,
                sanitize_sensitive_info(&err)
            ))),
        }
    } else {
        match plugins.fetch_playlist(plugin, &ctx, &request).await {
            Ok(items) => PlaylistFetch::groups(group_mapped_items(items)),
            Err(err) => PlaylistFetch::failed(TuliproxError::Download(format!(
                "plugin input '{}': {}",
                input.name,
                sanitize_sensitive_info(&err)
            ))),
        }
    }
}

async fn load_stored_input_playlist<P: PluginHost>(
    app_config: &Arc<AppConfig>,
    plugins: &P,
    input: &ConfigInput,
) -> Result<PlaylistSource, TuliproxError> {
    let mut persistence = input.persistence_with_plugins(plugins);
    if persistence != shared::model::InputPersistence::MediaServer
        && input.input_type == shared::model::InputType::Plugin
    {
        let storage_dir = { app_config.config.load().storage_dir.clone() };
        let storage_path = input_cache::resolve_input_storage_path(&storage_dir, &input.name).await;
        let media_file = get_input_media_server_playlist_file_path(&storage_path, &input.name);
        if tokio::fs::try_exists(&media_file).await.unwrap_or(false) {
            persistence = shared::model::InputPersistence::MediaServer;
        }
    }
    load_input_playlist_as(app_config, input, None, persistence).await
}

/// This read-modify-write operation requires holding the per-input lock from
/// `PlaylistProcessingContext::get_input_lock` (as done in `download_input`).
pub(crate) async fn invalidate_input_cache_status<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
) {
    let storage_dir = { ctx.config.config.load().storage_dir.clone() };
    let storage_path = input_cache::resolve_input_storage_path(&storage_dir, &input.name).await;
    input_cache::update_input_status(&storage_path, |status| {
        let changed = !status.clusters.is_empty();
        status.clusters.clear();
        changed
    })
    .await;
}

pub(crate) async fn load_cached_input_playlist<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &Arc<ConfigInput>,
) -> (PlaylistSource, Option<TuliproxError>) {
    let load_res = load_stored_input_playlist(&ctx.config, &ctx.plugins, input).await;
    match load_res {
        Ok(pl_source) => (pl_source, None),
        Err(err) => (MemoryPlaylistSource::default().into_source(), Some(err)),
    }
}

/// The result of an input that another source of this run already fetched without success.
fn failed_earlier_in_run(input: &ConfigInput, failure: Option<TuliproxError>) -> InputDownloadResult {
    debug!("Input '{}' failed earlier in this run; not fetched again", input.name);
    InputDownloadResult::empty(failure.into_iter().collect())
}

pub(crate) async fn download_input<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &Arc<ConfigInput>,
    allow_staged_input: bool,
) -> InputDownloadResult {
    download_input_with_policy(ctx, input, allow_staged_input, input.id).await
}

#[allow(clippy::too_many_lines)]
async fn download_input_with_policy<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &Arc<ConfigInput>,
    allow_staged_input: bool,
    policy_input_id: u16,
) -> InputDownloadResult {
    if input.staged.is_some() && !allow_staged_input {
        return InputDownloadResult::empty(Vec::new());
    }

    let staged_overlay = if input.staged.is_none() {
        let sources = ctx.config.sources.load();
        sources.get_staged_input_for_provider(&input.name).cloned()
    } else {
        None
    };

    // Coordination Logic. An input that already failed in this run returns its failure at once, without
    // waiting for the input lock: asking the provider again would only repeat the request, and could give each
    // source a different playlist.
    let outcome = ctx.input_outcome(&input.name).await;
    if let Some(InputRunOutcome::Failed(failure)) = outcome {
        return failed_earlier_in_run(input, failure);
    }
    let need_download = outcome.is_none();
    // Keep this lock for the whole critical section (download + persist/load + mark processed)
    // so parallel sources sharing the same input cannot observe a half-written state.
    let mut input_lock = if need_download { Some(ctx.get_input_lock(&input.name).await) } else { None };
    let mut mark_as_processed = false;
    let refresh_policy = ctx.refresh_policy(policy_input_id);
    let is_pre_processed = ctx.pre_processed_inputs.as_ref().is_some_and(|s| s.contains(&input.name));

    let mut playlist_download_result = if need_download {
        // Check again after lock: a parallel source may have finished the input meanwhile.
        let locked_outcome = ctx.input_outcome(&input.name).await;
        if let Some(InputRunOutcome::Failed(failure)) = locked_outcome {
            return failed_earlier_in_run(input, failure);
        }

        if locked_outcome.is_some() {
            // Use empty results, will load from disk below
            in_run_reuse_playlist_download_result()
        } else if ctx.is_input_in_maintenance(&input.name) {
            // Keep serving what was fetched last; the provider is out of service. This also
            // covers the Stalker refresh, which only runs inside the provider download.
            debug!("Input '{}' is in maintenance; using its persisted playlist", input.name);
            mark_as_processed = true;
            cached_playlist_download_result(input, refresh_policy)
        } else if is_pre_processed {
            // Input was already processed in a prior session; skip download and load from disk.
            // Mark only after load succeeds (or fails) to avoid exposing a half-ready state.
            mark_as_processed = true;
            cached_playlist_download_result(input, refresh_policy)
        } else {
            mark_as_processed = true;
            report_forced_update_request(ctx, input, refresh_policy);
            playlist_download_from_input(
                &ctx.client,
                ctx.http_clients.as_ref(),
                &ctx.config,
                &ctx.events,
                &ctx.plugins,
                PlaylistUpdateExecutionRef { run_id: &ctx.run_id, execution_order: ctx.execution_order },
                input,
                ctx.stalker_refresh_mode,
                ctx.acquisition(policy_input_id),
            )
            .await
        }
    } else {
        in_run_reuse_playlist_download_result()
    };

    let mut preloaded_playlist: Option<(PlaylistSource, Option<TuliproxError>)> = None;
    if playlist_download_result.was_cached {
        let (cached_playlist, cached_error) = load_cached_input_playlist(ctx, input).await;
        // Defensive fallback: if cache metadata says "valid" but persisted data is unreadable,
        // retry once before forcing a refresh.
        let must_force_refresh = cached_error.is_some();
        if must_force_refresh && ctx.is_input_in_maintenance(&input.name) {
            // A refresh would contact the provider; without a persisted playlist the input
            // contributes nothing until maintenance ends.
            warn!("Input '{}' is in maintenance and has no readable persisted playlist; skipping it", input.name);
            preloaded_playlist = Some((MemoryPlaylistSource::default().into_source(), None));
        } else if must_force_refresh {
            warn!("Input '{}' cache hit produced unreadable playlist; retrying cached load once", input.name);
            let (retry_playlist, retry_error) = load_cached_input_playlist(ctx, input).await;
            if retry_error.is_none() {
                preloaded_playlist = Some((retry_playlist, None));
            } else {
                if input_lock.is_none() {
                    input_lock = Some(ctx.get_input_lock(&input.name).await);
                }
                // Re-check immediately after locking to avoid duplicate refreshes when another worker
                // repaired the cache between our earlier retry and lock acquisition.
                let (locked_retry_playlist, locked_retry_error) = load_cached_input_playlist(ctx, input).await;
                if locked_retry_error.is_none() {
                    warn!("Input '{}' cache became readable after lock re-check; skipping refresh", input.name);
                    preloaded_playlist = Some((locked_retry_playlist, None));
                } else if is_pre_processed {
                    warn!(
                        "Input '{}' stored playlist is unreadable; skipping provider refresh for stored-only run",
                        input.name
                    );
                    preloaded_playlist = Some((locked_retry_playlist, locked_retry_error));
                } else {
                    warn!(
                        "Input '{}' cached playlist remained unreadable after retry and lock re-check; invalidating cache and forcing refresh",
                        input.name
                    );
                    invalidate_input_cache_status(ctx, input).await;
                    playlist_download_result = playlist_download_from_input(
                        &ctx.client,
                        ctx.http_clients.as_ref(),
                        &ctx.config,
                        &ctx.events,
                        &ctx.plugins,
                        PlaylistUpdateExecutionRef { run_id: &ctx.run_id, execution_order: ctx.execution_order },
                        input,
                        ctx.stalker_refresh_mode,
                        ctx.acquisition(policy_input_id),
                    )
                    .await;
                }
            }
        } else {
            preloaded_playlist = Some((cached_playlist, None));
        }
    }
    if playlist_download_result.partial {
        ctx.partial_refresh.store(true, std::sync::atomic::Ordering::Release);
        ctx.events.emit(EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::for_run_input(
            ctx.run_id.clone(),
            ctx.execution_order,
            input.id,
            input.name.to_string(),
            stalker_checkpoint_message(&input.name),
        )));
    }
    let apply_staged_overlay = should_apply_staged_overlay(&playlist_download_result);
    let authoritative_library = matches!(input.input_type, InputType::Library | InputType::MusicLibrary)
        && playlist_download_result.download_err.is_empty()
        && !playlist_download_result.partial;
    let mut accepted_empty_clusters = forced_empty_cluster_flags(&playlist_download_result.force_updates);
    let reuse_persisted_after_quality_rejection = !playlist_download_result.quality_rejections.is_empty()
        && playlist_download_result.downloaded_playlist.is_empty()
        && !playlist_download_result.persisted;

    let (mut playlist, mut error) =
        if matches!(input.input_type, InputType::Library | InputType::MusicLibrary) && !authoritative_library {
            // A failed catalog read must not replace an existing library input with an empty tree.
            (MemoryPlaylistSource::default().into_source(), None)
        } else if let Some(preloaded) = preloaded_playlist {
            preloaded
        } else if playlist_download_result.was_cached
            || playlist_download_result.persisted
            || reuse_persisted_after_quality_rejection
        {
            let load_res = load_stored_input_playlist(&ctx.config, &ctx.plugins, input).await;
            match load_res {
                Ok(pl_source) => (pl_source, None),
                Err(e) => (MemoryPlaylistSource::default().into_source(), Some(e)),
            }
        } else {
            debug!("Persisting input '{}' playlist", input.name);
            let (pl, err) = persist_input_playlist_with_options(
                &ctx.config,
                input,
                std::mem::take(&mut playlist_download_result.downloaded_playlist),
                InputPlaylistPersistOptions {
                    accepted_empty_clusters,
                    persistence: plugin_persistence_override(&ctx.plugins, input),
                },
            )
            .await;
            (MemoryPlaylistSource::new(pl).into_source(), err)
        };

    playlist = filter_skipped_clusters_from_source(playlist, input);

    if let Some(staged_input) = staged_overlay.filter(|_| apply_staged_overlay) {
        let clusters = staged_input.staged.as_ref().map_or_else(ClusterFlags::all, |staged| staged.clusters);
        let mut staged_result = Box::pin(download_input(ctx, &staged_input, true)).await;
        // download_input has released the staged input's lock. Record its own
        // facts before merging them into the parent's outcome or consuming groups.
        super::super::input_status::complete_staged_input(ctx, &staged_input, &mut staged_result).await;
        playlist_download_result.partial |= staged_result.partial;
        playlist_download_result.download_err.append(&mut staged_result.errors);
        playlist_download_result.quality_rejections.append(&mut staged_result.quality_rejections);
        accepted_empty_clusters |= staged_result.accepted_empty_clusters;
        if let Some(staged_error) = staged_result.storage_error {
            playlist_download_result.download_err.push(staged_error);
        } else {
            let provider_groups = playlist.take_groups();
            let staged_groups = staged_result.source.take_groups();
            let merged_groups =
                apply_staged_overlay_groups(input, staged_input.staged_type, clusters, provider_groups, staged_groups);
            if let Some(input_telemetry) = playlist_download_result.input_telemetry.as_mut() {
                neutralize_overlaid_cluster_facts(input_telemetry, clusters);
            }
            let (merged_playlist, persist_error) = persist_input_playlist_with_options(
                &ctx.config,
                input,
                merged_groups,
                InputPlaylistPersistOptions {
                    accepted_empty_clusters,
                    persistence: plugin_persistence_override(&ctx.plugins, input),
                },
            )
            .await;
            playlist = MemoryPlaylistSource::new(merged_playlist).into_source();
            if error.is_none() {
                error = persist_error;
            } else if let Some(persist_error) = persist_error {
                playlist_download_result.download_err.push(persist_error);
            }
        }
    }

    // `on-playlist-loaded`, once per input, after the staged overlay so a plugin
    // sees what the targets would otherwise consume. A staged input is hooked as
    // part of the provider input it overlays, never on its own.
    let mut plugins = PluginRunReport::default();
    if error.is_none() && input.staged.is_none() {
        match apply_playlist_loaded_hook(&ctx.plugins, &input.name, playlist, &mut plugins).await {
            Ok(hooked) => playlist = hooked,
            Err((original, abort)) => {
                playlist = original;
                error = Some(TuliproxError::Plugin(abort.to_string()));
            }
        }
    }

    // Managed contributions are processing overlays, not provider-cache writes. Run on
    // cached inputs too, after inventory hooks, so providers never ingest their own output.
    let mut managed_epg = None;
    if error.is_none() && input.staged.is_none() {
        // An input that skips the Live cluster gets no managed channels either:
        // their live items and guide data would be filtered out below while
        // their EPG, and the hook call itself, would still cost the provider run.
        if !collect_effective_skip_clusters(input).contains(&XtreamCluster::Live) {
            match apply_managed_channels(&ctx.plugins, &input.name, &input.managed_channels, playlist, &mut plugins)
                .await
            {
                Ok((overlaid, epg)) => {
                    playlist = overlaid;
                    managed_epg = epg;
                }
                Err((original, abort)) => {
                    playlist = original;
                    error = Some(TuliproxError::Plugin(abort.to_string()));
                }
            }
        }
        playlist = filter_skipped_clusters_from_source(playlist, input);
    }

    if input.input_type == InputType::M3u {
        download_m3u_alias_playlists(ctx, input, &mut playlist_download_result).await;
    }

    let replacement_failure = if ctx.replace_target_contents {
        if !playlist_download_result.quality_rejections.is_empty() {
            Some(TuliproxError::RepositoryPlaylist(format!(
                "Input '{}' was rejected by the quality policy",
                input.name
            )))
        } else if ctx.is_input_in_maintenance(&input.name) {
            Some(TuliproxError::RepositoryPlaylist(format!("Input '{}' is in maintenance", input.name)))
        } else {
            playlist_download_result.download_err.first().cloned().or_else(|| error.clone())
        }
    } else {
        None
    };
    if let Some(failure) = replacement_failure.as_ref() {
        // Reuse in a second source must not turn a fallback into a successful build.
        ctx.mark_input_failed(input.name.clone(), Some(failure.clone())).await;
    } else if mark_as_processed
        && !playlist_download_result.partial
        && error.is_none()
        && (!playlist.is_empty() || !accepted_empty_clusters.is_empty() || authoritative_library)
    {
        // Mark after persist/load so other workers only see this input as ready when data is usable.
        if playlist_download_result.download_err.is_empty()
            && playlist_download_result.quality_rejections.is_empty()
            && !ctx.is_input_in_maintenance(&input.name)
        {
            ctx.mark_input_downloaded(input.name.clone()).await;
        } else {
            ctx.mark_input_degraded(input.name.clone()).await;
        }
    } else if mark_as_processed && !playlist_download_result.partial {
        // A partial (resumable) input may continue in a later source; a failed one is not fetched again.
        let failure = playlist_download_result.download_err.first().or(error.as_ref()).cloned();
        ctx.mark_input_failed(input.name.clone(), failure).await;
    }

    if !playlist_download_result.persisted && error.is_none() {
        report_force_updates(
            &ctx.events,
            &ctx.run_id,
            ctx.execution_order,
            input,
            &playlist_download_result.force_updates,
        );
    }

    finalize_input_telemetry(&mut playlist_download_result, error.as_ref());
    let request_policy = ctx
        .input_refresh
        .filter(|input_refresh| input_refresh.input_id == policy_input_id)
        .map(|input_refresh| input_refresh.policy);
    persist_finalized_cluster_snapshots(&mut playlist_download_result, request_policy, error.as_ref()).await;

    // Explicitly release per-input lock after load/persist/mark steps are completed.
    drop(input_lock);

    if ctx.replace_target_contents
        && ctx.is_input_in_maintenance(&input.name)
        && playlist_download_result.download_err.is_empty()
    {
        playlist_download_result.download_err.extend(replacement_failure);
    }

    InputDownloadResult {
        authoritative_library,
        errors: playlist_download_result.download_err,
        source: playlist,
        storage_error: error,
        partial: playlist_download_result.partial,
        quality_rejections: playlist_download_result.quality_rejections,
        accepted_empty_clusters,
        input_telemetry: playlist_download_result.input_telemetry,
        plugins,
        managed_epg,
    }
}

/// Append a complete managed view, preserving disk-backed providers as lazy sources.
pub(crate) async fn apply_managed_channels<P: PluginHost>(
    plugins: &P,
    input_name: &str,
    bindings: &[shared::model::PluginRef],
    playlist: PlaylistSource,
    report: &mut PluginRunReport,
) -> Result<(PlaylistSource, Option<Arc<[shared::model::EpgChannel]>>), (PlaylistSource, PluginAbort)> {
    if bindings.is_empty() {
        return Ok((playlist, None));
    }
    let inputs = vec![input_name.to_string()];
    let request = shared::model::ManagedChannelRequest {
        destination: shared::model::ManagedDestination::Input,
        name: input_name,
        stage: None,
        inputs: &inputs,
    };
    let mut items = Vec::new();
    let mut epg_channels = Vec::new();
    for binding in bindings {
        match plugins.managed_channels(binding.id(), &request, report).await {
            Ok(mut contribution) => {
                if !contribution.programmes.is_empty() {
                    let item_refs: Vec<&PlaylistItem> = contribution.items.iter().collect();
                    let slices = [crate::processor::epg::ManagedEpgSlice {
                        items: &item_refs,
                        guide_channels: &contribution.guide_channels,
                    }];
                    let mut binding_epg =
                        crate::processor::epg::build_managed_epg_channels(&slices, contribution.programmes)
                            .pop()
                            .unwrap_or_default();
                    epg_channels.append(&mut binding_epg);
                }
                items.append(&mut contribution.items);
            }
            Err(abort) => return Err((playlist, abort)),
        }
    }
    for item in &mut items {
        item.header.source_ordinal = u32::MAX;
    }
    let managed_epg = (!epg_channels.is_empty()).then(|| Arc::from(epg_channels));
    Ok((playlist.append_groups(group_mapped_items(items)), managed_epg))
}

/// Run `on-playlist-loaded` over the items of `playlist` that a plugin's scope
/// matches (plan §7 *Sync/async boundary*).
///
/// Disk-backed sources are only scanned (`items()`) to find out whether
/// anything matches; when nothing does, the source is returned untouched.
/// Otherwise the groups are materialized, the matching items alone go to the
/// hook, and the result is written back into an in-memory source: dropped
/// items disappear, edited items stay in their original position and are
/// regrouped by their (possibly rewritten) group. Survivors keep their
/// relative order and are re-associated with their original slot by a per-call
/// handle assigned before the call (plugins cannot change host-owned fields).
///
/// A [`PluginAbort`] hands the unchanged source back with the abort, so the
/// input fails through the normal error path with its data intact.
///
/// A disk-backed source cannot be written back item by item, so the hook has to
/// hold the whole playlist in memory, and the result stays in memory. Above
/// [`DISK_PLAYLIST_HOOK_CEILING`] items the hook is skipped with one warning
/// and the playlist stays on disk: a plugin never costs more memory than that.
pub(crate) async fn apply_playlist_loaded_hook<P: PluginHost>(
    plugins: &P,
    input_name: &str,
    playlist: PlaylistSource,
    report: &mut PluginRunReport,
) -> Result<PlaylistSource, (PlaylistSource, PluginAbort)> {
    apply_playlist_loaded_hook_within(plugins, input_name, playlist, report, DISK_PLAYLIST_HOOK_CEILING).await
}

/// Items a disk-backed playlist may have for `on-playlist-loaded` to run over it.
/// About 100 MiB of interned items at most, which the smallest supported hosts
/// (armv7) can still take next to a processing run.
const DISK_PLAYLIST_HOOK_CEILING: usize = 250_000;

async fn apply_playlist_loaded_hook_within<P: PluginHost>(
    plugins: &P,
    input_name: &str,
    playlist: PlaylistSource,
    report: &mut PluginRunReport,
    disk_ceiling: usize,
) -> Result<PlaylistSource, (PlaylistSource, PluginAbort)> {
    let ctx = HookCtx::new("").with_input(input_name);
    let mut playlist = apply_inline_playlist_loaded_hook(plugins, &ctx, playlist, report, disk_ceiling).await?;
    // Background plugins see what the inline ones left. The items are streamed
    // to a spool file, so a disk-backed playlist stays on disk.
    if plugins.background_loaded_scope(&ctx).is_some() {
        plugins.observe_playlist_loaded(&ctx, &mut playlist.items()).await;
    }
    Ok(playlist)
}

async fn apply_inline_playlist_loaded_hook<P: PluginHost>(
    plugins: &P,
    ctx: &HookCtx<'_>,
    mut playlist: PlaylistSource,
    report: &mut PluginRunReport,
    disk_ceiling: usize,
) -> Result<PlaylistSource, (PlaylistSource, PluginAbort)> {
    let input_name = ctx.input.unwrap_or_default();
    let Some(scopes) = plugins.scope(PluginHook::PlaylistLoaded, ctx) else {
        return Ok(playlist);
    };
    // Checked before the scope scan, which would read a huge disk playlist in full.
    if !playlist.is_memory() {
        let count = playlist.get_channel_count();
        if count > disk_ceiling {
            warn!(
                "Input '{input_name}': on-playlist-loaded skipped, the disk-backed playlist has {count} items (limit \
                 {disk_ceiling})"
            );
            return Ok(playlist);
        }
    }
    if !scopes.is_all() && !playlist.items().any(|item| scopes.matches(&item)) {
        return Ok(playlist);
    }

    let groups = playlist.take_groups();
    let mut slots: Vec<Option<PlaylistItem>> = Vec::new();
    let mut matched: Vec<usize> = Vec::new();
    let mut selected: Vec<PlaylistItem> = Vec::new();
    let mut original_virtual_ids: Vec<VirtualId> = Vec::new();
    for mut item in groups.into_iter().flat_map(|group| group.channels) {
        if scopes.matches(&item) {
            matched.push(slots.len());
            original_virtual_ids.push(item.header.virtual_id);
            // Safe to borrow virtual_id as the per-call handle: virtual ids are not
            // assigned yet at ingest, guests never see or change virtual_id (WIT carries
            // its own `handle`), and the original value is restored on every path.
            let handle = u32::try_from(selected.len()).unwrap_or(u32::MAX);
            item.header.virtual_id = VirtualId::new(handle);
            selected.push(item);
            slots.push(None);
        } else {
            slots.push(Some(item));
        }
    }

    let outcome = plugins.on_playlist_loaded(ctx, &mut selected, report).await;
    if let Err(abort) = outcome {
        // The input fails; hand back whatever is left so nothing is lost.
        for mut item in selected {
            let orig_idx = usize::try_from(item.header.virtual_id.get()).unwrap_or(usize::MAX);
            if orig_idx < matched.len() {
                item.header.virtual_id = original_virtual_ids[orig_idx];
                slots[matched[orig_idx]] = Some(item);
            }
        }
        let rest = group_mapped_items(slots.into_iter().flatten().collect());
        return Err((MemoryPlaylistSource::new(rest).into_source(), abort));
    }

    for mut survivor in selected {
        let orig_idx = usize::try_from(survivor.header.virtual_id.get()).unwrap_or(usize::MAX);
        if orig_idx < matched.len() {
            survivor.header.virtual_id = original_virtual_ids[orig_idx];
            slots[matched[orig_idx]] = Some(survivor);
        }
    }
    let items: Vec<PlaylistItem> = slots.into_iter().flatten().collect();
    Ok(MemoryPlaylistSource::new(group_mapped_items(items)).into_source())
}

async fn download_m3u_alias_playlists<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    parent: &mut PlaylistDownloadResult,
) {
    let Some(aliases) = input.get_enabled_aliases() else { return };
    // Maintenance is keyed by the parent input; an alias carries its own name and would
    // otherwise contact the provider. Its persisted playlist stays in place.
    if ctx.is_input_in_maintenance(&input.name) {
        debug!("Input '{}' is in maintenance; skipping its M3U alias downloads", input.name);
        return;
    }
    let batch = input.playlist_update_input_type().is_batch();
    let errors = &mut parent.download_err;

    for alias in aliases {
        if ctx.is_input_downloaded(&alias.name).await {
            continue;
        }

        let mut alias_input = input.as_input(alias);
        // A user-provided raw-playlist persist path belongs to the primary input. Alias
        // snapshots use their own internal storage so accounts never overwrite each other.
        alias_input.persist = None;
        alias_input.epg = None;
        let alias_input = Arc::new(alias_input);

        // The alias keeps its own download/cache identity, but a batch action
        // applies the parent's policy to each separately acquired playlist.
        let policy_input_id = if batch { input.id } else { alias_input.id };
        let mut alias_result = Box::pin(download_input_with_policy(ctx, &alias_input, false, policy_input_id)).await;
        if batch {
            // Block replacement on a rejected alias even when its previous playlist is still readable.
            parent.quality_rejections.append(&mut alias_result.quality_rejections);
            if let (Some(parent), Some(alias)) = (&mut parent.input_telemetry, alias_result.input_telemetry) {
                merge_alias_quality_telemetry(parent, alias);
            }
        }
        let alias_had_errors = !alias_result.errors.is_empty() || alias_result.storage_error.is_some();
        errors.append(&mut alias_result.errors);
        if let Some(storage_error) = alias_result.storage_error {
            errors.push(storage_error);
        }
        if alias_result.partial {
            errors.push(TuliproxError::RepositoryPlaylist(format!(
                "M3U alias '{}' returned a partial playlist",
                alias.name
            )));
        } else if alias_result.source.is_empty() && !alias_had_errors {
            errors.push(TuliproxError::RepositoryPlaylist(format!("M3U alias '{}' playlist is empty", alias.name)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::NoPlugins;
    use std::sync::Arc;

    #[derive(Clone)]
    struct ManagedOverlay;
    impl PluginHost for ManagedOverlay {
        #[allow(clippy::unused_async_trait_impl, reason = "a scripted host answers without awaiting")]
        async fn managed_channels(
            &self,
            _plugin: &str,
            request: &shared::model::ManagedChannelRequest<'_>,
            _report: &mut PluginRunReport,
        ) -> Result<shared::model::ManagedChannelsOutput, PluginAbort> {
            if request.name != "provider" {
                return Ok(shared::model::ManagedChannelsOutput::default());
            }
            Ok(shared::model::ManagedChannelsOutput {
                items: vec![PlaylistItem {
                    header: shared::model::PlaylistItemHeader {
                        id: "plugin:managed".into(),
                        input_stream_id: "plugin:managed".into(),
                        input_name: "provider".into(),
                        name: "Team channel".into(),
                        title: "Team channel".into(),
                        group: "Sports".into(),
                        url: "https://stream.test/team.ts".into(),
                        epg_channel_id: Some("team.epg".into()),
                        ..Default::default()
                    },
                }],
                programmes: vec![shared::model::EpgProgramme::new_all(
                    100,
                    200,
                    "team.epg".into(),
                    Some("Live Match".into()),
                    None,
                    None,
                )],
                guide_channels: vec![shared::model::PluginEpgChannel {
                    id: "guide.only".into(),
                    names: vec!["Guide Only".into()],
                    icon: None,
                }],
            })
        }
    }

    #[tokio::test]
    async fn managed_overlay_refreshes_a_cached_input_without_accumulating_or_modifying_provider_items() {
        let provider = PlaylistItem {
            header: shared::model::PlaylistItemHeader {
                id: "1".into(),
                input_stream_id: "1".into(),
                input_name: "provider".into(),
                name: "Provider channel".into(),
                title: "Provider channel".into(),
                group: "News".into(),
                url: "https://stream.test/provider.ts".into(),
                ..Default::default()
            },
        };
        let mut cached = MemoryPlaylistSource::new(group_mapped_items(vec![provider])).into_source();
        for _ in 0..2 {
            let source = cached.clone_source().unwrap();
            let (mut result, managed_epg) = apply_managed_channels(
                &ManagedOverlay,
                "provider",
                &[shared::model::PluginRef::new("bridge").unwrap()],
                source,
                &mut PluginRunReport::default(),
            )
            .await
            .ok()
            .unwrap();
            assert_eq!(result.get_channel_count(), 2);
            assert_eq!(result.get_group_count(), 2);
            let managed_epg = managed_epg.expect("managed epg present");
            assert_eq!(managed_epg.len(), 1);
            assert_eq!(managed_epg[0].id.as_ref(), "team.epg");
            assert_eq!(managed_epg[0].programmes.len(), 1);
            let originals: Vec<_> =
                result.items().filter(|item| &*item.header.id == "1").map(std::borrow::Cow::into_owned).collect();
            assert_eq!(originals.len(), 1);
            assert_eq!(&*originals[0].header.name, "Provider channel");
            assert_eq!(&*originals[0].header.url, "https://stream.test/provider.ts");
        }
        assert_eq!(cached.get_channel_count(), 1, "cached provider source must remain unchanged");
        let (mut other, other_epg) = apply_managed_channels(
            &ManagedOverlay,
            "other",
            &[shared::model::PluginRef::new("bridge").unwrap()],
            cached.clone_source().unwrap(),
            &mut PluginRunReport::default(),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(other.get_channel_count(), 1);
        assert!(other_epg.is_none());
        let (mut empty, _) = apply_managed_channels(
            &ManagedOverlay,
            "provider",
            &[shared::model::PluginRef::new("bridge").unwrap()],
            PlaylistSource::default(),
            &mut PluginRunReport::default(),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(empty.get_channel_count(), 1, "empty provider playlists still accept managed channels");
    }

    /// A host with background `playlist.loaded` plugins only, plus an inline
    /// one when `inline_drop` names an item to drop.
    #[derive(Clone, Default)]
    struct Observing {
        inline_drop: Option<&'static str>,
        inline_calls: Arc<std::sync::Mutex<usize>>,
        observed: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[allow(clippy::unused_async_trait_impl, reason = "a scripted host answers without awaiting")]
    impl PluginHost for Observing {
        fn scope(&self, hook: PluginHook, _ctx: &HookCtx<'_>) -> Option<shared::model::PluginScopes> {
            (hook == PluginHook::PlaylistLoaded && self.inline_drop.is_some())
                .then(|| shared::model::PluginScopes(vec![Arc::new(shared::model::PluginScope::default())]))
        }

        async fn on_playlist_loaded(
            &self,
            _ctx: &HookCtx<'_>,
            items: &mut Vec<PlaylistItem>,
            _report: &mut PluginRunReport,
        ) -> Result<(), PluginAbort> {
            *self.inline_calls.lock().unwrap() += 1;
            if let Some(name) = self.inline_drop {
                items.retain(|item| &*item.header.name != name);
            }
            Ok(())
        }

        fn background_loaded_scope(&self, _ctx: &HookCtx<'_>) -> Option<shared::model::PluginScopes> {
            Some(shared::model::PluginScopes(vec![Arc::new(shared::model::PluginScope::default())]))
        }

        fn observe_playlist_loaded(
            &self,
            ctx: &HookCtx<'_>,
            items: &mut dyn Iterator<Item = std::borrow::Cow<'_, PlaylistItem>>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            assert_eq!(ctx.input, Some("provider"));
            self.observed.lock().unwrap().extend(items.map(|item| item.header.name.to_string()));
            Box::pin(std::future::ready(()))
        }
    }

    fn named_items(names: &[&str]) -> PlaylistSource {
        let items = names
            .iter()
            .map(|name| PlaylistItem {
                header: shared::model::PlaylistItemHeader {
                    name: (*name).into(),
                    group: "News".into(),
                    ..Default::default()
                },
            })
            .collect();
        MemoryPlaylistSource::new(group_mapped_items(items)).into_source()
    }

    #[tokio::test]
    async fn background_plugins_get_the_items_streamed_without_an_inline_pass() {
        let host = Observing::default();
        // Through the runtime-chosen `Option` host, as the update calls it.
        let mut playlist = apply_playlist_loaded_hook(
            &Some(host.clone()),
            "provider",
            named_items(&["a", "b"]),
            &mut PluginRunReport::default(),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(*host.inline_calls.lock().unwrap(), 0, "no inline plugin, so nothing is collected in memory");
        assert_eq!(*host.observed.lock().unwrap(), ["a", "b"]);
        assert_eq!(playlist.get_channel_count(), 2, "the playlist is handed back untouched");
    }

    #[tokio::test]
    async fn background_plugins_see_what_the_inline_ones_left() {
        let host = Observing { inline_drop: Some("b"), ..Observing::default() };
        let mut playlist = apply_playlist_loaded_hook(
            &host,
            "provider",
            named_items(&["a", "b", "c"]),
            &mut PluginRunReport::default(),
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(*host.inline_calls.lock().unwrap(), 1);
        assert_eq!(*host.observed.lock().unwrap(), ["a", "c"]);
        assert_eq!(playlist.get_channel_count(), 2);
    }

    fn plugin_input(plugin: Option<&str>) -> ConfigInput {
        ConfigInput {
            name: Arc::from("youtbepl"),
            input_type: InputType::Plugin,
            plugin: plugin.map(Arc::from),
            ..ConfigInput::default()
        }
    }

    /// A plugin input whose plugin was uninstalled or disabled fails only itself, with a message that
    /// says what to do. It never reaches the fetch, so it cannot disturb the other inputs.
    #[tokio::test]
    async fn a_plugin_input_without_its_plugin_reports_itself_inactive() {
        let execution = PlaylistUpdateExecutionRef {
            run_id: &shared::model::PlaylistUpdateRunId::from("test"),
            execution_order: 1.into(),
        };
        let fetch = plugin_playlist_fetch(
            &NoPlugins,
            &plugin_input(Some("youtube-input")),
            &shared::model::NoopSink,
            execution,
            InputRefreshPolicy::NORMAL,
            &input_cache::InputStatus::default(),
        )
        .await;

        assert!(fetch.groups.is_empty());
        let message = fetch.errors.first().map(ToString::to_string).unwrap_or_default();
        assert!(message.contains("youtbepl"), "the input is named: {message}");
        assert!(message.contains("youtube-input"), "the plugin is named: {message}");
        assert!(message.contains("is not installed or not enabled"), "{message}");
    }

    #[tokio::test]
    async fn a_plugin_input_must_name_a_plugin() {
        let execution = PlaylistUpdateExecutionRef {
            run_id: &shared::model::PlaylistUpdateRunId::from("test"),
            execution_order: 1.into(),
        };
        let fetch = plugin_playlist_fetch(
            &NoPlugins,
            &plugin_input(None),
            &shared::model::NoopSink,
            execution,
            InputRefreshPolicy::NORMAL,
            &input_cache::InputStatus::default(),
        )
        .await;
        let message = fetch.errors.first().map(ToString::to_string).unwrap_or_default();
        assert!(message.contains("does not name a plugin"), "{message}");
    }

    fn test_app_config(storage_dir: &std::path::Path) -> Arc<AppConfig> {
        use arc_swap::{ArcSwap, ArcSwapOption};
        use shared::model::ConfigPaths;
        use tuliprox_core::{
            model::{Config, MediaToolCapabilities, SourcesConfig},
            utils::FileLockManager,
        };
        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config {
                storage_dir: storage_dir.to_string_lossy().into_owned(),
                ..Config::default()
            })),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            failover: Arc::default(),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: String::new(),
                storage_path: storage_dir.to_string_lossy().into_owned(),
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
            media_tools: Arc::new(MediaToolCapabilities::new()),
        })
    }

    #[tokio::test]
    async fn load_stored_input_playlist_detects_media_server_layout_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        let app_config = test_app_config(temp.path());

        let input = plugin_input(Some("media-plugin"));
        let storage_path = input_cache::resolve_input_storage_path(&temp.path().to_string_lossy(), &input.name).await;
        let media_file = get_input_media_server_playlist_file_path(&storage_path, &input.name);
        let (_, persist_res) =
            tuliprox_repository::persist_input_media_server_playlist(&app_config, &media_file, Vec::new()).await;
        assert!(persist_res.is_ok(), "persist_input_media_server_playlist failed: {persist_res:?}");
        assert!(media_file.exists(), "media server file must exist after persist");

        let result = load_stored_input_playlist(&app_config, &NoPlugins, &input).await;
        assert!(result.is_ok(), "failed to load media server layout from disk: {:?}", result.as_ref().err());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn download_input_skips_managed_channels_and_epg_when_live_cluster_is_skipped() {
        use shared::model::{PlaylistItemType, XtreamCluster};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tuliprox_core::model::{ConfigInputFlags, ConfigInputOptions};

        #[derive(Clone)]
        struct CountingManagedOverlay {
            calls: Arc<AtomicUsize>,
        }
        impl PluginHost for CountingManagedOverlay {
            #[allow(clippy::unused_async_trait_impl, reason = "scripted test host")]
            async fn managed_channels(
                &self,
                plugin: &str,
                request: &shared::model::ManagedChannelRequest<'_>,
                report: &mut PluginRunReport,
            ) -> Result<shared::model::ManagedChannelsOutput, PluginAbort> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                ManagedOverlay.managed_channels(plugin, request, report).await
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let app_config = test_app_config(temp.path());

        let base_input = |skip_live: bool| {
            let options = skip_live.then(|| ConfigInputOptions {
                flags: ConfigInputFlags::SkipLive.into(),
                ..ConfigInputOptions::defaults().clone()
            });
            Arc::new(ConfigInput {
                id: 1,
                name: Arc::from("provider"),
                input_type: InputType::M3u,
                enabled: true,
                cache_duration_seconds: 3600,
                options,
                managed_channels: vec![shared::model::PluginRef::new("bridge").unwrap()],
                ..ConfigInput::default()
            })
        };

        let vod_item = PlaylistItem {
            header: shared::model::PlaylistItemHeader {
                id: "vod-1".into(),
                input_stream_id: "vod-1".into(),
                input_name: "provider".into(),
                name: "Movie".into(),
                title: "Movie".into(),
                group: "Movies".into(),
                url: "https://stream.test/movie.mp4".into(),
                xtream_cluster: XtreamCluster::Video,
                item_type: PlaylistItemType::Video,
                ..Default::default()
            },
        };
        let skip_input = base_input(true);
        let (_, persist_err) = persist_input_playlist_with_options(
            &app_config,
            &skip_input,
            group_mapped_items(vec![vod_item]),
            InputPlaylistPersistOptions::default(),
        )
        .await;
        assert!(persist_err.is_none(), "persisting baseline playlist failed: {persist_err:?}");

        let storage_path =
            input_cache::resolve_input_storage_path(&temp.path().to_string_lossy(), &skip_input.name).await;
        let mut status = input_cache::InputStatus::default();
        input_cache::update_cluster_status(&mut status, "default", input_cache::ClusterState::Ok);
        input_cache::save_input_status(&storage_path, &status);

        let build_ctx = |calls: Arc<AtomicUsize>| {
            let base = PlaylistProcessingContext::for_epg_test(Arc::clone(&app_config), reqwest::Client::new());
            PlaylistProcessingContext {
                client: base.client,
                http_clients: base.http_clients,
                run_id: base.run_id,
                execution_order: base.execution_order,
                config: base.config,
                user_targets: base.user_targets,
                events: base.events,
                playlist_state: base.playlist_state,
                disabled_headers: base.disabled_headers,
                processed_inputs: base.processed_inputs,
                input_completions: base.input_completions,
                epg_downloads: base.epg_downloads,
                provider_manager: base.provider_manager,
                metadata_manager: base.metadata_manager,
                pre_processed_inputs: base.pre_processed_inputs,
                epg_refresh: base.epg_refresh,
                stalker_refresh_mode: base.stalker_refresh_mode,
                partial_refresh: base.partial_refresh,
                had_quality_rejections: base.had_quality_rejections,
                replace_target_contents: base.replace_target_contents,
                imdb: base.imdb,
                publication_deadline: base.publication_deadline,
                input_refresh: base.input_refresh,
                library_update_mode: base.library_update_mode,
                maintenance: base.maintenance,
                plugins: CountingManagedOverlay { calls },
                override_status: base.override_status,
            }
        };

        let skipped_calls = Arc::new(AtomicUsize::new(0));
        let skipped_ctx = build_ctx(Arc::clone(&skipped_calls));
        let mut skipped = download_input(&skipped_ctx, &skip_input, false).await;
        assert!(skipped.storage_error.is_none(), "unexpected error: {:?}", skipped.storage_error);
        assert_eq!(skipped_calls.load(Ordering::SeqCst), 0);
        assert!(skipped.managed_epg.is_none());
        assert_eq!(skipped.source.get_channel_count(), 1);

        let live_calls = Arc::new(AtomicUsize::new(0));
        let live_ctx = build_ctx(Arc::clone(&live_calls));
        let live_input = base_input(false);
        let mut live = download_input(&live_ctx, &live_input, false).await;
        assert!(live.storage_error.is_none(), "unexpected error: {:?}", live.storage_error);
        assert_eq!(live_calls.load(Ordering::SeqCst), 1);
        assert_eq!(live.managed_epg.as_deref().map(<[_]>::len), Some(1));
        assert_eq!(live.source.get_channel_count(), 2);
    }

    #[tokio::test]
    async fn stored_only_input_does_not_download_from_provider_when_persisted_playlist_is_unreadable() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_server = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                requests_server.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let body = b"#EXTM3U\n#EXTINF:-1,Live\nhttp://example.com/1.ts\n";
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(headers.as_bytes()).await;
                let _ = socket.write_all(body).await;
            }
        });

        let temp = tempfile::tempdir().unwrap();
        let app_config = test_app_config(temp.path());
        let input = Arc::new(ConfigInput {
            id: 1,
            name: Arc::from("provider"),
            input_type: InputType::M3u,
            url: format!("http://{addr}/playlist.m3u"),
            enabled: true,
            ..ConfigInput::default()
        });

        // Write corrupt bytes to the persisted M3U database so `load_cached_input_playlist` fails.
        let m3u_path = tuliprox_repository::get_input_m3u_playlist_file_path(
            &{
                let storage_path =
                    input_cache::resolve_input_storage_path(&temp.path().to_string_lossy(), &input.name).await;
                std::fs::create_dir_all(&storage_path).unwrap();
                storage_path
            },
            &input.name,
        );
        std::fs::write(&m3u_path, b"corrupt-btree").unwrap();

        let mut ctx = PlaylistProcessingContext::for_epg_test(Arc::clone(&app_config), reqwest::Client::new());
        let mut stored_set = std::collections::HashSet::new();
        stored_set.insert(Arc::clone(&input.name));
        ctx.pre_processed_inputs = Some(Arc::new(stored_set));

        let result = download_input(&ctx, &input, false).await;
        assert_eq!(requests.load(Ordering::SeqCst), 0, "stored-only run must never contact the provider");
        assert!(result.storage_error.is_some(), "unreadable stored database must be reported as storage_error");

        server.abort();
    }

    /// Counts the requests it answers with a one-channel playlist.
    async fn counting_playlist_server() -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    counter.fetch_add(1, Ordering::SeqCst);
                    let body = "#EXTM3U\n#EXTINF:-1,Channel\nhttp://stream.test/1.ts\n";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/x-mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (addr, requests)
    }

    #[tokio::test]
    async fn an_unassigned_alias_with_a_literal_url_uses_the_default_route_not_the_input_route() {
        use std::{collections::HashMap, sync::atomic::Ordering};
        use tuliprox_core::model::{
            Config, ConfigInputAlias, ConfigProvider, HttpClients, NamedProxyConfig, ProxyAssignments, ProxyClientSet,
            ProxyConfig, ProxyManager, ProxySelection, ProxySnapshot, SourcesConfig,
        };

        let (origin, origin_requests) = counting_playlist_server().await;
        let (proxy, proxy_requests) = counting_playlist_server().await;
        let temp = tempfile::tempdir().unwrap();
        let app_config = test_app_config(temp.path());

        let provider = Arc::new(ConfigProvider::from(&shared::model::ConfigProviderDto {
            name: Arc::from("tivione"),
            urls: vec![Arc::from("http://provider.invalid")],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        }));
        // The root account is disabled; the alias has a literal url and no assignment of its own.
        let input = ConfigInput {
            id: 1,
            name: Arc::from("input_a"),
            input_type: InputType::M3u,
            url: "provider://tivione/playlist.m3u".to_string(),
            enabled: true,
            account_disabled: true,
            provider_configs: Some(vec![Arc::clone(&provider)]),
            aliases: Some(vec![ConfigInputAlias {
                id: 2,
                name: Arc::from("alias_a"),
                url: format!("http://{origin}/playlist.m3u"),
                username: None,
                password: None,
                priority: 0,
                max_connections: 1,
                exp_date: None,
                enabled: true,
                stalker: None,
                account_disabled_reason: None,
            }]),
            ..ConfigInput::default()
        };
        let named = NamedProxyConfig {
            name: Arc::from("via_proxy"),
            direct: false,
            proxy: Some(ProxyConfig { url: format!("http://{proxy}"), username: None, password: None }),
            providers: vec![Arc::from("tivione")],
            inputs: Vec::new(),
            aliases: Vec::new(),
        };
        let sources = SourcesConfig {
            inputs: vec![Arc::new(input.clone())],
            provider: vec![provider],
            ..SourcesConfig::default()
        };
        let assignments =
            ProxyAssignments::from_config(&Config { proxies: vec![named], ..Config::default() }, &sources, true)
                .unwrap();
        let routed_set = {
            let client = reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(format!("http://{proxy}")).unwrap())
                .build()
                .unwrap();
            ProxyClientSet {
                default: client.clone(),
                no_redirect: client.clone(),
                public_no_redirect: client.clone(),
                resource_public_no_redirect: client,
            }
        };
        let direct = || ProxyClientSet::direct().unwrap();
        let mut sets = HashMap::new();
        sets.insert(ProxySelection::Default, Arc::new(direct()));
        sets.insert(ProxySelection::Direct, Arc::new(direct()));
        sets.insert(ProxySelection::Named(Arc::from("via_proxy")), Arc::new(routed_set));
        let manager = Arc::new(ProxyManager::new(ProxySnapshot::new(assignments, sets)));
        let default_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let http_clients = Arc::new(HttpClients::new(
            default_client.clone(),
            default_client.clone(),
            default_client.clone(),
            default_client.clone(),
            default_client.clone(),
            manager,
        ));

        let result = playlist_download_from_input(
            &default_client,
            Some(&http_clients),
            &app_config,
            &shared::model::NoopSink,
            &NoPlugins,
            PlaylistUpdateExecutionRef {
                run_id: &shared::model::PlaylistUpdateRunId::from("test"),
                execution_order: 1.into(),
            },
            &input,
            StalkerRefreshMode::Complete,
            InputAcquisition::Provider(InputRefreshPolicy::NORMAL),
        )
        .await;

        assert!(result.download_err.is_empty(), "download failed: {:?}", result.download_err);
        assert_eq!(proxy_requests.load(Ordering::SeqCst), 0, "the alias must not use the input's proxy");
        assert_eq!(origin_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn music_radio_acquisition_ignores_the_input_cache_after_a_station_edit() {
        use tuliprox_core::model::{RadioInputConfig, RadioStation as RadioStationConfig};

        let temp = tempfile::tempdir().expect("tempdir");
        let app_config = test_app_config(temp.path());
        let make_input = |station: &str| {
            Arc::new(ConfigInput {
                id: 1,
                enabled: true,
                name: Arc::from("radio-input"),
                input_type: InputType::MusicRadio,
                cache_duration_seconds: 3600,
                radio: Some(RadioInputConfig {
                    stations: vec![RadioStationConfig { name: Arc::from(station), ..RadioStationConfig::default() }],
                }),
                ..ConfigInput::default()
            })
        };
        let channel_names = |result: &mut InputDownloadResult| {
            result
                .source
                .take_groups()
                .iter()
                .flat_map(|group| &group.channels)
                .map(|item| item.header.name.to_string())
                .collect::<Vec<_>>()
        };

        let old_input = make_input("Old Station");
        app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&old_input)],
            ..Default::default()
        }));
        let ctx = PlaylistProcessingContext::for_epg_test(Arc::clone(&app_config), reqwest::Client::new());
        let mut first = download_input(&ctx, &old_input, false).await;
        assert_eq!(
            channel_names(&mut first),
            vec!["Old Station".to_string()],
            "first acquisition synthesizes the stations"
        );

        // The operator edits the station config; the input cache is
        // still valid, but a rebuild must serve the edited stations.
        let new_input = make_input("New Station");
        app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&new_input)],
            ..Default::default()
        }));
        let ctx = PlaylistProcessingContext::for_epg_test(Arc::clone(&app_config), reqwest::Client::new());
        let mut second = download_input(&ctx, &new_input, false).await;
        assert_eq!(
            channel_names(&mut second),
            vec!["New Station".to_string()],
            "a synthesized radio input must not serve the cached station list"
        );
    }
}
