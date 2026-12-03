//! Standalone EPG refresh (`EpgUpdate`).
//!
//! Refreshes EPG source stores and rebuilds the guide of every affected target from the target's *persisted*
//! live channels, without downloading playlists, resolving VOD/series metadata or probing streams. It holds the
//! `epg_refresh` permit, never the `playlist_ingest` one, so it runs while a long playlist update is busy.
//!
//! The guide (`epg.db` + group index) is replaced. Published live channels keep their `epg_channel_id`; a
//! channel published without one that now matches a guide channel gets it written into the published live
//! databases (unless its input has item overrides, which only a playlist update applies). Changing an existing
//! assignment stays with playlist updates. The commit is fenced by the target's publication generation, so a guide built
//! from channels a concurrent playlist update just replaced is dropped, and the pass is retried once.

use super::{manual_update::LibraryUpdateMode, spill_epg_to_disk, PlaylistProcessingContext};
use crate::{
    epg::get_xmltv,
    fetched_playlist::FetchedPlaylist,
    imdb::ImdbRatingRuntime,
    metadata_sink::NoopMetadataSink,
    parser::xmltv::{flatten_tvguide, PreserveProgrammeRows},
    processor::{
        epg::{enrich_playlist_programmes, process_playlist_epg, retain_epg_referenced_by_groups, EpgAssignOptions},
        StalkerRefreshMode,
    },
};
use futures::StreamExt;
use log::{info, warn};
use shared::{
    error::TuliproxError,
    model::{
        EpgUpdateSummary, EventSink, HookCtx, InputRefreshPolicy, PlaylistGroup, PlaylistItem, PlaylistItemType,
        PlaylistUpdateRunOrder, PluginHost, XtreamCluster,
    },
    utils::interner_gc,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};
use tuliprox_core::{
    model::{AppConfig, ConfigTarget, Epg, MaintenanceGate, ProcessTargets, TargetOutput, UpdateGuard},
    utils::fold_epg_id_arc,
};
use tuliprox_repository::{
    iter_raw_m3u_target_playlist, iter_raw_xtream_target_playlist, persist_target_epg_only, read_target_epg_channels,
    target_publication::snapshot_target_publication_generation, LiveEpgIdPatch, MemoryPlaylistSource,
    PlaylistStorageState, TargetEpgCommit,
};

/// One standalone EPG refresh.
pub struct EpgUpdateRun<E: EventSink + Clone + 'static, P: PluginHost> {
    pub client: reqwest::Client,
    pub app_config: Arc<AppConfig>,
    pub events: E,
    pub plugins: P,
    pub update_guard: Option<UpdateGuard>,
    /// Restrict to these target names; empty means every target with a guide output.
    pub targets: Vec<String>,
    /// Restrict to targets fed by inputs linking these shared `epg_sources`; empty means no restriction.
    pub epg_sources: Vec<String>,
    pub policy: InputRefreshPolicy,
    pub maintenance: Option<Arc<dyn MaintenanceGate>>,
    /// Memory cache of published playlists, kept in step when live channels receive an EPG id.
    pub playlist_state: Option<Arc<PlaylistStorageState>>,
}

fn has_guide_output(target: &ConfigTarget) -> bool {
    target.output.iter().any(|output| matches!(output, TargetOutput::Xtream(_) | TargetOutput::M3u(_)))
}

/// Runs a standalone EPG refresh and returns its summary. Waits for (and holds) the `epg_refresh` permit.
pub async fn exec_epg_processing<E: EventSink + Clone + 'static, P: PluginHost>(
    run: EpgUpdateRun<E, P>,
) -> EpgUpdateSummary {
    let started = Instant::now();
    let _permit = match run.update_guard.as_ref() {
        Some(guard) => {
            let Some(permit) = guard.acquire_epg_lock().await else {
                warn!("EPG update lock is closed; update skipped.");
                return EpgUpdateSummary {
                    errors: vec!["EPG update lock is closed".to_string()],
                    ..Default::default()
                };
            };
            Some(permit)
        }
        None => None,
    };
    info!("📺 EPG update started.");

    let ctx = epg_update_context(&run);
    let sources = run.app_config.sources.load_full();
    let wanted_targets: HashSet<&str> = run.targets.iter().map(String::as_str).collect();
    let wanted_epg_sources: HashSet<&str> = run.epg_sources.iter().map(String::as_str).collect();
    let mut summary = EpgUpdateSummary::default();
    let mut refreshed_stores = HashSet::new();

    for source in &sources.sources {
        let inputs: Vec<_> = source
            .inputs
            .iter()
            .filter_map(|name| sources.get_input_by_name(name))
            .filter(|input| input.enabled && input.epg.is_some())
            .cloned()
            .collect();
        let links_wanted_source = wanted_epg_sources.is_empty()
            || inputs.iter().any(|input| {
                input.epg.iter().flat_map(|epg| &epg.sources).any(|epg_source| {
                    epg_source.origin.shared_name().is_some_and(|name| wanted_epg_sources.contains(name.as_ref()))
                })
            });
        for target in &source.targets {
            if !target.enabled || !has_guide_output(target) {
                continue;
            }
            if !wanted_targets.is_empty() && !wanted_targets.contains(target.name.as_str()) {
                continue;
            }
            if !links_wanted_source {
                continue;
            }
            match refresh_target_guide(&ctx, target, &inputs, &mut refreshed_stores, &mut summary).await {
                Ok(true) => summary.updated_targets.push(target.name.clone()),
                Ok(false) => summary.skipped_targets.push(target.name.clone()),
                Err(err) => {
                    warn!("EPG update of target {} failed: {err}", target.name);
                    summary.errors.push(format!("{}: {err}", target.name));
                    summary.skipped_targets.push(target.name.clone());
                }
            }
        }
    }

    crate::epg::cleanup_unused_shared_epg_stores(&run.app_config);
    summary.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    info!(
        "📺 EPG update finished in {} ms: {} target(s) updated, {} skipped, {} error(s)",
        summary.duration_ms,
        summary.updated_targets.len(),
        summary.skipped_targets.len(),
        summary.errors.len()
    );
    interner_gc();
    summary
}

fn epg_update_context<E: EventSink + Clone + 'static, P: PluginHost>(
    run: &EpgUpdateRun<E, P>,
) -> PlaylistProcessingContext<E, NoopMetadataSink, P> {
    PlaylistProcessingContext {
        client: run.client.clone(),
        run_id: shared::model::PlaylistUpdateRunId::generate(),
        execution_order: PlaylistUpdateRunOrder::from(0),
        config: Arc::clone(&run.app_config),
        user_targets: Arc::new(ProcessTargets {
            enabled: false,
            inputs: Vec::new(),
            targets: Vec::new(),
            target_names: Vec::new(),
        }),
        events: run.events.clone(),
        playlist_state: run.playlist_state.clone(),
        disabled_headers: None,
        processed_inputs: Arc::default(),
        input_completions: Arc::default(),
        input_locks: Arc::default(),
        epg_downloads: Arc::default(),
        epg_refresh_policy: run.policy,
        provider_manager: None,
        metadata_manager: None,
        pre_processed_inputs: None,
        stalker_refresh_mode: StalkerRefreshMode::Complete,
        partial_refresh: Arc::default(),
        had_quality_rejections: Arc::default(),
        replace_target_contents: false,
        imdb: ImdbRatingRuntime::default(),
        publication_deadline: None,
        input_refresh: None,
        library_update_mode: LibraryUpdateMode::ExistingCatalog,
        maintenance: run.maintenance.clone(),
        plugins: run.plugins.clone(),
        override_status: None,
    }
}

/// The target's published live channels, grouped like the published playlist.
async fn load_published_live_groups(app_config: &AppConfig, target: &ConfigTarget) -> Option<Vec<PlaylistGroup>> {
    let mut items: Vec<PlaylistItem> = Vec::new();
    if target.output.iter().any(|output| matches!(output, TargetOutput::Xtream(_))) {
        let mut stream = iter_raw_xtream_target_playlist(app_config, target, XtreamCluster::Live).await?;
        while let Some(item) = stream.next().await {
            match item {
                Ok(item) => items.push(PlaylistItem::from(&item)),
                Err(err) => warn!("Skipping unreadable live channel of target {}: {err}", target.name),
            }
        }
    } else {
        let mut stream = iter_raw_m3u_target_playlist(app_config, target, Some(XtreamCluster::Live)).await?;
        while let Some(item) = stream.next().await {
            match item {
                Ok(item) => items.push(PlaylistItem::from(&item)),
                Err(err) => warn!("Skipping unreadable live channel of target {}: {err}", target.name),
            }
        }
    }
    items.retain(|item| matches!(item.header.item_type, PlaylistItemType::Live | PlaylistItemType::Catchup));
    if items.is_empty() {
        return None;
    }
    let mut groups: Vec<PlaylistGroup> = Vec::new();
    let mut by_title: HashMap<Arc<str>, usize> = HashMap::new();
    for item in items {
        let index = *by_title.entry(Arc::clone(&item.header.group)).or_insert_with(|| {
            groups.push(PlaylistGroup {
                id: u32::try_from(groups.len() + 1).unwrap_or(u32::MAX),
                title: Arc::clone(&item.header.group),
                channels: Vec::new(),
                xtream_cluster: XtreamCluster::Live,
            });
            groups.len() - 1
        });
        groups[index].channels.push(item);
    }
    Some(groups)
}

/// The groups holding only the channels that came from `input_name`.
fn groups_of_input(groups: &[PlaylistGroup], input_name: &str) -> Vec<PlaylistGroup> {
    groups
        .iter()
        .filter_map(|group| {
            let channels: Vec<PlaylistItem> =
                group.channels.iter().filter(|item| item.header.input_name.as_ref() == input_name).cloned().collect();
            (!channels.is_empty()).then(|| PlaylistGroup {
                id: group.id,
                title: Arc::clone(&group.title),
                channels,
                xtream_cluster: group.xtream_cluster,
            })
        })
        .collect()
}

/// Rebuilds and commits one target's guide. `Ok(false)` means there was nothing to commit.
async fn refresh_target_guide<E: EventSink + Clone + 'static, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, NoopMetadataSink, P>,
    target: &ConfigTarget,
    inputs: &[Arc<tuliprox_core::model::ConfigInput>],
    refreshed_stores: &mut HashSet<String>,
    summary: &mut EpgUpdateSummary,
) -> Result<bool, TuliproxError> {
    let config = ctx.config.config.load_full();
    let Some(target_dir) = tuliprox_repository::get_target_storage_path(&config, &target.name) else {
        return Ok(false);
    };
    for attempt in 0..2 {
        // Generation 0 is a target published before generations existed (or never published): no live
        // channels means nothing to do, otherwise it is fenced like any other generation.
        let generation = snapshot_target_publication_generation(&ctx.config.file_locks, &target_dir).await;
        let Some(mut live_groups) = load_published_live_groups(&ctx.config, target).await else {
            return Ok(false);
        };
        let Some((guide, patches)) =
            build_target_guide(ctx, target, inputs, &mut live_groups, refreshed_stores, summary).await?
        else {
            return Ok(false);
        };
        let commit = persist_target_epg_only(
            &config,
            &ctx.config.file_locks,
            target,
            &guide,
            &live_groups,
            &patches,
            ctx.playlist_state.as_deref(),
            generation,
        )
        .await?;
        match commit {
            TargetEpgCommit::Committed => {
                summary.newly_matched_channels += u32::try_from(patches.len()).unwrap_or(u32::MAX);
                super::refresh_target_epg_analytics(&config, &target.name, inputs, &live_groups, &guide).await;
                return Ok(true);
            }
            TargetEpgCommit::Stale { current_generation } => {
                info!(
                    "Target {} was republished during the EPG update (generation {generation} -> {current_generation}); {}",
                    target.name,
                    if attempt == 0 { "retrying" } else { "giving up" }
                );
            }
        }
    }
    Ok(false)
}

/// Builds the target's guide and the EPG ids newly matched for published live channels that had none.
///
/// The matches are applied to `live_groups`, so the guide keeps those channels. Inputs with item overrides get
/// no new matches: an override may have cleared the id on purpose, and only a playlist update applies overrides.
async fn build_target_guide<E: EventSink + Clone + 'static, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, NoopMetadataSink, P>,
    target: &ConfigTarget,
    inputs: &[Arc<tuliprox_core::model::ConfigInput>],
    live_groups: &mut [PlaylistGroup],
    refreshed_stores: &mut HashSet<String>,
    summary: &mut EpgUpdateSummary,
) -> Result<Option<(Epg, Vec<LiveEpgIdPatch>)>, TuliproxError> {
    let storage_dir = ctx.config.config.load().storage_dir.clone();
    let keep_source_rows =
        target.vod_catchup_channels().as_ref().map(tuliprox_core::model::VodCatchupChannels::source_row_filter);
    let preserve_rows: PreserveProgrammeRows<'_> = keep_source_rows.as_ref().map(|keep| keep as _);
    let mut new_epg: Vec<Epg> = Vec::new();
    let mut patches: Vec<LiveEpgIdPatch> = Vec::new();
    let input_names: Vec<&str> = inputs.iter().map(|input| input.name.as_ref()).collect();
    let overrides = {
        let input_set = Arc::new(super::InputOverrideSet::load(&ctx.config).await);
        super::TargetOverrideSet::load_for_target(&input_set, &ctx.config, target, &input_names).await
    };

    for input in inputs {
        let input_groups = groups_of_input(live_groups, &input.name);
        if input_groups.is_empty() {
            continue;
        }
        let (guide, errors) = get_xmltv(ctx, input, None, &storage_dir).await;
        for error in errors {
            summary.errors.push(format!("{}: {error}", input.name));
        }
        tally_sources(input, &storage_dir, refreshed_stores, summary);
        let Some(guide) = guide else { continue };
        let plugin_hooks = !ctx.is_input_in_maintenance(&input.name);
        let options = EpgAssignOptions {
            preserve_rows,
            plugin_hooks,
            ..EpgAssignOptions::from_target_options(target.options.as_ref())
        };
        let mut fetched = FetchedPlaylist {
            input,
            source: MemoryPlaylistSource::new(input_groups).into_source(),
            epg: Some(guide),
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        };
        let input_epg_start = new_epg.len();
        process_playlist_epg(&ctx.plugins, &mut fetched, &mut new_epg, options).await;
        if !overrides.has_overrides_for(&input.name) {
            collect_new_matches(live_groups, &fetched.source.take_groups(), &mut patches);
        }
        if plugin_hooks {
            let mut report = shared::model::PluginRunReport::default();
            enrich_playlist_programmes(
                &ctx.plugins,
                &HookCtx::new(&target.name).with_input(&input.name),
                &mut new_epg[input_epg_start..],
                &mut report,
            )
            .await;
        }
    }

    apply_matches(live_groups, &patches);
    retain_epg_referenced_by_groups(live_groups, &mut new_epg);
    carry_over_unrebuilt_channels(ctx, target, live_groups, &mut new_epg).await;
    if new_epg.iter().all(|epg| epg.children.is_empty()) {
        return Ok(None);
    }

    let catchup_channels = target.vod_catchup_channels();
    let keep_output_rows = |id: &str| catchup_channels.as_ref().is_some_and(|c| c.for_guide_id(id).is_some());
    let output_rows: PreserveProgrammeRows<'_> = catchup_channels.as_ref().map(|_| &keep_output_rows as _);
    let guide = if ctx.config.config.load().disk_based_processing {
        spill_epg_to_disk(new_epg, preserve_rows, output_rows)?
    } else {
        flatten_tvguide(new_epg, output_rows)
    };
    Ok(guide.map(|guide| (guide, patches)))
}

fn has_epg_id(item: &PlaylistItem) -> bool { item.header.epg_channel_id.as_deref().is_some_and(|id| !id.is_empty()) }

/// Live channels the EPG pass matched that were published without an EPG id.
fn collect_new_matches(published: &[PlaylistGroup], processed: &[PlaylistGroup], patches: &mut Vec<LiveEpgIdPatch>) {
    let without_id: HashSet<u32> = published
        .iter()
        .flat_map(|group| &group.channels)
        .filter(|item| !has_epg_id(item))
        .map(|item| item.header.virtual_id.get())
        .collect();
    if without_id.is_empty() {
        return;
    }
    for item in processed.iter().flat_map(|group| &group.channels) {
        if without_id.contains(&item.header.virtual_id.get()) && has_epg_id(item) {
            if let Some(epg_channel_id) = item.header.epg_channel_id.clone() {
                patches.push(LiveEpgIdPatch { virtual_id: item.header.virtual_id.get(), epg_channel_id });
            }
        }
    }
}

fn apply_matches(live_groups: &mut [PlaylistGroup], patches: &[LiveEpgIdPatch]) {
    if patches.is_empty() {
        return;
    }
    let by_id: HashMap<u32, &Arc<str>> =
        patches.iter().map(|patch| (patch.virtual_id, &patch.epg_channel_id)).collect();
    for item in live_groups.iter_mut().flat_map(|group| group.channels.iter_mut()) {
        if !has_epg_id(item) {
            if let Some(id) = by_id.get(&item.header.virtual_id.get()) {
                item.header.epg_channel_id = Some(Arc::clone(id));
            }
        }
    }
}

/// Keeps the published guide's channels this pass could not rebuild (plugin-managed channels, inputs without EPG
/// configuration, sources that failed without a stored guide) instead of dropping them from the target. They are
/// merged last, so a rebuilt channel always wins.
async fn carry_over_unrebuilt_channels<E: EventSink + Clone + 'static, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, NoopMetadataSink, P>,
    target: &ConfigTarget,
    live_groups: &[PlaylistGroup],
    new_epg: &mut Vec<Epg>,
) {
    let referenced: HashSet<Arc<str>> = live_groups
        .iter()
        .flat_map(|group| &group.channels)
        .filter_map(|item| item.header.epg_channel_id.as_ref().filter(|id| !id.is_empty()))
        .map(fold_epg_id_arc)
        .collect();
    let rebuilt: HashSet<Arc<str>> = new_epg
        .iter()
        .flat_map(|epg| &epg.children)
        .filter(|channel| !channel.programmes.is_empty())
        .map(|channel| fold_epg_id_arc(&channel.id))
        .collect();
    let config = ctx.config.config.load_full();
    let previous = match read_target_epg_channels(&config, &ctx.config.file_locks, target).await {
        Ok(previous) => previous,
        Err(err) => {
            warn!("Could not read the published guide of target {}: {err}", target.name);
            return;
        }
    };
    let carried: Vec<Arc<shared::model::EpgChannel>> = previous
        .into_iter()
        .filter(|channel| {
            let folded = fold_epg_id_arc(&channel.id);
            referenced.contains(&folded) && !rebuilt.contains(&folded)
        })
        .map(Arc::new)
        .collect();
    if !carried.is_empty() {
        new_epg.push(Epg { priority: i16::MAX, children: carried, ..Epg::default() });
    }
}

/// Counts each source once per run (a shared source feeds many inputs and targets).
fn tally_sources(
    input: &tuliprox_core::model::ConfigInput,
    storage_dir: &str,
    seen: &mut HashSet<String>,
    summary: &mut EpgUpdateSummary,
) {
    let Some(epg) = input.epg.as_ref() else { return };
    for source in &epg.sources {
        let key = source
            .origin
            .shared_name()
            .map_or_else(|| format!("{storage_dir}|{}|{}", input.name, source.url), |name| format!("shared|{name}"));
        if seen.insert(key) {
            summary.checked_sources += 1;
        }
    }
}
