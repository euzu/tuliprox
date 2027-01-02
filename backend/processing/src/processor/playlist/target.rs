#![allow(clippy::wildcard_imports)]
use super::{
    overrides::{
        reapply_target_overrides_ext, regroup_moved_items, resolve_item_uuid, ChannelOrderSet, InputOverrideSet,
        TargetOverrideSet,
    },
    *,
};
use crate::{
    parser::xmltv::PreserveProgrammeRows,
    processor::generated_epg::{
        attach_generated_epg, capture_generated_epg_for_slice, retain_generated_epg_referenced_by_groups,
        GeneratedEpgOrigins, TargetGeneratedEpg,
    },
};
use shared::{
    defaults::MAX_GENERATED_PROGRAMMES,
    model::{FieldDelta, ItemOverride, TargetType},
    utils::sanitize_sensitive_info,
};
use tuliprox_core::model::{ConfigSource, GeneratedGuide, MovieGuideChannels, SourcesConfig};

pub(crate) fn join_arc_strs(values: &[Arc<str>], separator: &str) -> String {
    let mut result = String::new();
    for value in values {
        if !result.is_empty() {
            result.push_str(separator);
        }
        result.push_str(value.as_ref());
    }
    result
}

pub(crate) fn check_duplicate_manual_chno(
    target_name: &str,
    playlist: &[PlaylistGroup],
    locked: &HashMap<UUIDType, Arc<ItemOverride>>,
) -> Vec<u32> {
    if locked.is_empty() {
        return Vec::new();
    }
    let mut counts: HashMap<u32, usize> = HashMap::new();
    let mut locked_chnos: HashSet<u32> = HashSet::new();

    for group in playlist {
        for chan in &group.channels {
            // A copy of a group channel intentionally shares the group's locked number; only the
            // group channel itself takes part in the duplicate check.
            let is_group_copy =
                chan.header.failover_group_uuid.is_some_and(|group_uuid| group_uuid != chan.header.uuid);
            if is_group_copy {
                continue;
            }
            if chan.header.chno != 0 {
                *counts.entry(chan.header.chno).or_default() += 1;
                if let Some(uuid) = resolve_item_uuid(chan) {
                    if locked.contains_key(&uuid) {
                        locked_chnos.insert(chan.header.chno);
                    }
                }
            }
        }
    }

    let mut duplicates: Vec<u32> = counts
        .into_iter()
        .filter(|(chno, count)| *count > 1 && locked_chnos.contains(chno))
        .map(|(chno, _)| chno)
        .collect();
    duplicates.sort_unstable();

    for chno in &duplicates {
        log::warn!("Target '{target_name}': duplicate manual channel number {chno}");
    }
    duplicates
}

pub(crate) fn reapply_to_groups(groups: &mut Vec<PlaylistGroup>, locked: &HashMap<UUIDType, Arc<ItemOverride>>) {
    reapply_to_groups_ext(groups, locked, false);
}

pub(crate) fn reapply_to_groups_skip_chno(
    groups: &mut Vec<PlaylistGroup>,
    locked: &HashMap<UUIDType, Arc<ItemOverride>>,
) {
    reapply_to_groups_ext(groups, locked, true);
}

pub(crate) fn reapply_to_groups_ext(
    groups: &mut Vec<PlaylistGroup>,
    locked: &HashMap<UUIDType, Arc<ItemOverride>>,
    skip_chno: bool,
) {
    if locked.is_empty() {
        return;
    }
    if reapply_target_overrides_ext(groups.iter_mut().flat_map(|g| &mut g.channels), locked, skip_chno) {
        regroup_moved_items(groups, locked);
    }
}

pub(crate) fn reapply_to_fpl(fpl: &mut FetchedPlaylist<'_>, locked: &HashMap<UUIDType, Arc<ItemOverride>>) {
    if locked.is_empty() {
        return;
    }
    debug_assert!(fpl.is_memory(), "reapply_to_fpl called on non-memory playlist");
    let mut groups = fpl.source.take_groups();
    reapply_to_groups(&mut groups, locked);
    fpl.source = MemoryPlaylistSource::new(groups).into_source();
}

pub(crate) async fn record_target_overrides_status<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target_name: &str,
    overrides: Option<&TargetOverrideSet>,
) {
    let Some(ref store) = ctx.override_status else {
        return;
    };
    let files_exist = overrides.is_some_and(|o| !o.has_no_files());
    if !files_exist && !store.has_target(target_name).await {
        return;
    }
    let (revisions, diagnostics) = match overrides {
        Some(o) => (
            o.revisions.clone(),
            tuliprox_repository::OverrideRunDiagnostics::new(
                o.applied_files.clone(),
                o.skipped_files.clone(),
                o.ambiguous_keys_count(),
            ),
        ),
        None => (Vec::new(), tuliprox_repository::OverrideRunDiagnostics::default()),
    };
    if let Err(err) = store.record_success(target_name, revisions, diagnostics).await {
        log::warn!("Failed to record override status for target '{target_name}': {err}");
    }
}

pub(crate) fn target_waiting_message(target: &str, input: &str) -> String {
    format!("Target '{target}' is waiting for input '{input}'")
}

pub(crate) fn target_mutated_resources(
    config: &tuliprox_core::model::Config,
    target: &ConfigTarget,
) -> HashSet<PathBuf> {
    let mut resources = HashSet::new();
    if let Some(path) = tuliprox_repository::get_target_storage_path(config, &target.name) {
        resources.insert(path.clean());
    }
    for output in &target.output {
        match output {
            tuliprox_core::model::TargetOutput::M3u(output) => {
                if let Some(path) = tuliprox_core::utils::get_file_path(
                    &config.storage_dir,
                    output.filename.as_deref().map(PathBuf::from),
                ) {
                    resources.insert(path.clean());
                }
            }
            tuliprox_core::model::TargetOutput::Strm(output) => {
                if let Some(path) =
                    tuliprox_core::utils::get_file_path(&config.storage_dir, Some(PathBuf::from(&output.directory)))
                {
                    resources.insert(path.clean());
                }
            }
            tuliprox_core::model::TargetOutput::Xtream(_)
            | tuliprox_core::model::TargetOutput::HdHomeRun(_)
            | tuliprox_core::model::TargetOutput::Plugin(_)
            | tuliprox_core::model::TargetOutput::Subsonic(_)
            | tuliprox_core::model::TargetOutput::Stremio(_) => {}
        }
    }
    resources
}

pub(crate) fn stalker_checkpoint_message(input: &str) -> String {
    format!("Input '{input}': Stalker refresh checkpoint saved; active snapshot remains in service")
}

pub(crate) fn is_target_enabled(target: &ConfigTarget, user_targets: &ProcessTargets) -> bool {
    (!user_targets.enabled && target.enabled) || (user_targets.enabled && user_targets.has_target(target.id))
}

pub(crate) struct TargetJobResult {
    pub(crate) index: usize,
    pub(crate) name: String,
    pub(crate) result: Result<(), Vec<TuliproxError>>,
    pub(crate) errors: Vec<TuliproxError>,
    pub(crate) processing: PipelineStats,
    pub(crate) overrides: Option<Arc<TargetOverrideSet>>,
}

pub(crate) fn collect_target_task_result(
    result: Result<TargetJobResult, tokio::task::JoinError>,
    results: &mut Vec<TargetJobResult>,
    errors: &mut Vec<TuliproxError>,
) {
    match result {
        Ok(result) => results.push(result),
        Err(err) => errors.push(TuliproxError::RepositoryPlaylist(format!("Target finalization task failed: {err}"))),
    }
}

pub(crate) async fn wait_for_target_finalizer_slot(
    tasks: &mut JoinSet<TargetJobResult>,
    results: &mut Vec<TargetJobResult>,
    errors: &mut Vec<TuliproxError>,
) {
    if tasks.len() >= MAX_CONCURRENT_TARGET_FINALIZERS {
        if let Some(result) = tasks.join_next().await {
            collect_target_task_result(result, results, errors);
        }
    }
}

pub(super) fn record_target_replacement_failure<E: EventSink, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target_name: &str,
    inputs: impl Iterator<Item = u16>,
    reason: &str,
) -> TuliproxError {
    let message = replacement_failure_message(target_name, reason);
    if let Some(deadline) = &ctx.publication_deadline {
        // The run coordinator sends these details before its terminal frame.
        // Finalizers can be cancelled independently of that event.
        deadline.record_target_failure(target_name, reason);
    } else {
        emit_replacement_failure(ctx, target_name, inputs, &message);
    }
    TuliproxError::RepositoryPlaylist(message)
}

fn replacement_failure_message(target: &str, reason: &str) -> String {
    sanitize_sensitive_info(&format!("Target '{target}' replacement failed: {reason}")).into_owned()
}

fn emit_replacement_failure<E: EventSink, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &str,
    inputs: impl Iterator<Item = u16>,
    message: &str,
) {
    for input_id in inputs {
        ctx.events.emit(EventMessage::PlaylistUpdateProgress(
            PlaylistUpdateProgressEvent::for_run_input(
                ctx.run_id.clone(),
                ctx.execution_order,
                input_id,
                target,
                message,
            )
            .with_failure_reason(Some(message.to_owned())),
        ));
    }
}

pub(super) fn source_report_input_ids(
    sources: &SourcesConfig,
    source: &ConfigSource,
    user_targets: &ProcessTargets,
) -> Vec<u16> {
    let mut input_ids = Vec::new();
    for input in source
        .inputs
        .iter()
        .filter_map(|name| sources.get_input_by_name(name))
        .filter(|input| is_input_enabled(input, user_targets))
    {
        if !input_ids.contains(&input.id) {
            input_ids.push(input.id);
        }
    }
    if input_ids.is_empty() {
        for input in source.inputs.iter().filter_map(|name| sources.get_input_by_name(name)) {
            if !input_ids.contains(&input.id) {
                input_ids.push(input.id);
            }
        }
    }
    input_ids
}

fn job_report_input_ids<E: EventSink, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target_name: &str,
    playlists: &[FetchedPlaylist<'_>],
) -> Vec<u16> {
    if !playlists.is_empty() {
        return playlists.iter().map(|playlist| playlist.input.id).collect();
    }
    let sources = ctx.config.sources.load();
    let mut input_ids = Vec::new();
    for source in sources.sources.iter().filter(|source| source.targets.iter().any(|target| target.name == target_name))
    {
        for input_id in source_report_input_ids(&sources, source, &ctx.user_targets) {
            if !input_ids.contains(&input_id) {
                input_ids.push(input_id);
            }
        }
    }
    input_ids
}

pub(super) fn report_target_replacement_details<E: EventSink, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    timeout: Option<(&[String], &str)>,
) {
    let Some(deadline) = &ctx.publication_deadline else { return };
    let failures = deadline.take_target_failures();
    if failures.is_empty() && timeout.is_none() {
        return;
    }
    let sources = ctx.config.sources.load();
    let mut targets_by_input = std::collections::BTreeMap::<u16, Vec<&str>>::new();
    for source in &sources.sources {
        let input_ids = source_report_input_ids(&sources, source, &ctx.user_targets);
        for target in source.targets.iter().filter(|target| {
            is_target_enabled(target, &ctx.user_targets)
                && timeout.is_none_or(|(published, _)| !published.contains(&target.name))
        }) {
            if let Some(reason) = failures.get(&target.name) {
                emit_replacement_failure(
                    ctx,
                    &target.name,
                    input_ids.iter().copied(),
                    &replacement_failure_message(&target.name, reason),
                );
            } else if timeout.is_some() {
                for &input_id in &input_ids {
                    targets_by_input.entry(input_id).or_default().push(&target.name);
                }
            }
        }
    }
    if let Some((_, reason)) = timeout {
        for (input_id, targets) in targets_by_input {
            let description = format!("'{}'", targets.join("', '"));
            let message = format!("Target replacement did not finish for {description}: {reason}");
            let message = sanitize_sensitive_info(&message);
            emit_replacement_failure(ctx, &targets.join(", "), std::iter::once(input_id), &message);
        }
    }
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments, reason = "input_plugins joins the existing per-run inputs")]
pub(crate) async fn process_targets<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &Arc<PlaylistProcessingContext<E, M, P>>,
    playlists: &mut [FetchedPlaylist<'_>],
    targets: &[&Arc<ConfigTarget>],
    input_stats: &mut HashMap<Arc<str>, InputStats>,
    errors: &mut Vec<TuliproxError>,
    accepted_empty_clusters: ClusterFlags,
    process_parallel: bool,
    input_plugins: &HashMap<Arc<str>, PluginRunReport>,
) -> Vec<TargetStats> {
    let mut analytics_info = collect_source_analytics_info(playlists);
    let storage_dir = {
        let config = ctx.config.config.load();
        config.storage_dir.clone()
    };
    let mut input_statuses = HashMap::with_capacity(analytics_info.inputs.len());
    for input_info in &analytics_info.inputs {
        if input_info.epg.is_some() {
            let input_storage = tuliprox_repository::build_input_storage_path(&input_info.name, &storage_dir);
            let status = crate::input_cache::load_input_status_async(&input_storage).await;
            input_statuses.insert(input_info.name.clone(), status);
        }
    }
    analytics_info.input_statuses = Arc::new(input_statuses);
    let analytics_info = Arc::new(analytics_info);
    let shared_input_overrides = Arc::new(InputOverrideSet::load(&ctx.config).await);
    if !process_parallel {
        let mut target_stats = Vec::with_capacity(targets.len());
        for (index, target) in targets.iter().enumerate() {
            let consume_input_source = index + 1 == targets.len();
            let prepare_started = Instant::now();
            let result = prepare_playlist_for_target(
                ctx,
                playlists,
                target,
                input_stats,
                errors,
                accepted_empty_clusters,
                consume_input_source,
                input_plugins,
                &analytics_info,
                &shared_input_overrides,
            )
            .await;
            match result {
                Ok(prepared) => {
                    let mut processing = prepared.processing.clone();
                    let overrides = Arc::clone(&prepared.overrides);
                    let (result, mut finalization_errors, finalize_report) =
                        finalize_prepared_target(Arc::clone(ctx), prepared).await;
                    processing.plugins.merge(finalize_report);
                    errors.append(&mut finalization_errors);
                    match result {
                        Ok(()) => {
                            record_target_overrides_status(ctx, &target.name, Some(&overrides)).await;
                            target_stats.push(TargetStats::success_with_processing(&target.name, processing));
                        }
                        Err(target_errors) => {
                            target_stats.push(TargetStats::failure_with_processing(&target.name, processing));
                            record_target_job_errors(ctx, &target.name, playlists, errors, target_errors);
                        }
                    }
                }
                Err(target_errors) => {
                    record_target_job_errors(ctx, &target.name, playlists, errors, target_errors);
                    record_failed_target_analytics(
                        &ctx.config.config.load_full(),
                        &target.name,
                        &analytics_info,
                        prepare_started,
                    )
                    .await;
                    target_stats.push(TargetStats::failure(&target.name));
                }
            }
        }
        return target_stats;
    }

    let resources = {
        let config = ctx.config.config.load();
        targets.iter().map(|target| target_mutated_resources(&config, target)).collect::<Vec<_>>()
    };
    let mut completion_receivers: Vec<watch::Receiver<bool>> = Vec::with_capacity(targets.len());
    let mut tasks = JoinSet::new();
    let mut results = Vec::with_capacity(targets.len());

    for (index, target) in targets.iter().enumerate() {
        let input_ids: Arc<[u16]> = job_report_input_ids(ctx, &target.name, playlists).into();
        wait_for_target_finalizer_slot(&mut tasks, &mut results, errors).await;
        let predecessors = resources[..index]
            .iter()
            .zip(&completion_receivers)
            .filter(|(earlier, _)| !earlier.is_disjoint(&resources[index]))
            .map(|(_, receiver)| receiver.clone())
            .collect::<Vec<_>>();
        let (completion, receiver) = watch::channel(false);
        completion_receivers.push(receiver);

        let prepare_started = Instant::now();
        match prepare_playlist_for_target(
            ctx,
            playlists,
            target,
            input_stats,
            errors,
            accepted_empty_clusters,
            false,
            input_plugins,
            &analytics_info,
            &shared_input_overrides,
        )
        .await
        {
            Ok(prepared) => {
                let processing = prepared.processing.clone();
                let overrides = Arc::clone(&prepared.overrides);
                let task_ctx = Arc::clone(ctx);
                let target_name = target.name.clone();
                let input_ids = Arc::clone(&input_ids);
                tasks.spawn(async move {
                    for mut predecessor in predecessors {
                        if !*predecessor.borrow() {
                            let _ = predecessor.changed().await;
                        }
                    }
                    let finalized =
                        std::panic::AssertUnwindSafe(finalize_prepared_target(Arc::clone(&task_ctx), prepared))
                            .catch_unwind()
                            .await;
                    let (result, errors, finalize_report) = finalized.unwrap_or_else(|_| {
                        (
                            Err(vec![TuliproxError::RepositoryPlaylist(format!(
                                "Target '{target_name}' finalization panicked"
                            ))]),
                            Vec::new(),
                            PluginRunReport::default(),
                        )
                    });
                    let result = result.map_err(|errors| {
                        target_job_errors(&task_ctx, &target_name, input_ids.iter().copied(), errors)
                    });
                    let mut processing = processing;
                    processing.plugins.merge(finalize_report);
                    completion.send_replace(true);
                    TargetJobResult { index, name: target_name, result, errors, processing, overrides: Some(overrides) }
                });
            }
            Err(target_errors) => {
                let target_errors = target_job_errors(ctx, &target.name, input_ids.iter().copied(), target_errors);
                completion.send_replace(true);
                record_failed_target_analytics(
                    &ctx.config.config.load_full(),
                    &target.name,
                    &analytics_info,
                    prepare_started,
                )
                .await;
                results.push(TargetJobResult {
                    index,
                    name: target.name.clone(),
                    result: Err(target_errors),
                    errors: Vec::new(),
                    processing: PipelineStats::default(),
                    overrides: None,
                });
            }
        }
    }

    while let Some(result) = tasks.join_next().await {
        collect_target_task_result(result, &mut results, errors);
    }
    results.sort_by_key(|result| result.index);

    let mut target_stats = Vec::with_capacity(results.len());
    for mut target_result in results {
        errors.append(&mut target_result.errors);
        match target_result.result {
            Ok(()) => {
                record_target_overrides_status(ctx, &target_result.name, target_result.overrides.as_deref()).await;
                target_stats.push(TargetStats::success_with_processing(&target_result.name, target_result.processing));
            }
            Err(target_errors) => {
                target_stats.push(TargetStats::failure_with_processing(&target_result.name, target_result.processing));
                errors.extend(target_errors);
            }
        }
    }
    target_stats
}

fn record_target_job_errors<E: EventSink, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target_name: &str,
    playlists: &[FetchedPlaylist<'_>],
    errors: &mut Vec<TuliproxError>,
    target_errors: Vec<TuliproxError>,
) {
    let input_ids = job_report_input_ids(ctx, target_name, playlists);
    errors.extend(target_job_errors(ctx, target_name, input_ids.into_iter(), target_errors));
}

fn target_job_errors<E: EventSink, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target_name: &str,
    inputs: impl Iterator<Item = u16>,
    target_errors: Vec<TuliproxError>,
) -> Vec<TuliproxError> {
    if ctx.replace_target_contents {
        let reason = target_errors.iter().map(TuliproxError::message).collect::<Vec<_>>().join(", ");
        vec![record_target_replacement_failure(ctx, target_name, inputs, &reason)]
    } else {
        target_errors
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinalizationStage {
    Merge,
    Deduplicate,
    Sort,
    AssignChannelNumbers,
    AssignCounters,
}

pub(crate) const FINALIZATION_ORDER: [FinalizationStage; 5] = [
    FinalizationStage::Merge,
    FinalizationStage::Deduplicate,
    FinalizationStage::Sort,
    FinalizationStage::AssignChannelNumbers,
    FinalizationStage::AssignCounters,
];

#[cfg(test)]
pub(crate) fn apply_persist_filter(target: &ConfigTarget, groups: &mut Vec<PlaylistGroup>) {
    apply_persist_filter_with_loss_tracker(target, groups, None);
}

/// Applies the persist filter and counts lost catch-up inside the
/// same retain pass. Only the view that ends up published is counted,
/// so no channel is reported twice across views.
pub(crate) fn apply_persist_filter_with_loss_tracker(
    target: &ConfigTarget,
    groups: &mut Vec<PlaylistGroup>,
    catchup_loss: Option<&mut CatchupLossTracker>,
) {
    let Some(filter) = target.filter.persist.as_ref() else {
        return;
    };
    if let Some(tracker) = catchup_loss {
        if tracker.is_active() {
            let mut outcome = FilterOutcome::default();
            for group in groups.iter_mut() {
                group.channels.retain(|item| {
                    let keep = is_valid(item, filter, false);
                    if !keep && tracker.counts(item) {
                        tracker.record_loss_item(item, "persist_filter", "removed_by_persist_filter");
                    }
                    outcome.record(keep)
                });
            }
            groups.retain(|group| !group.channels.is_empty());
            debug!("Target '{}' persist filter outcome: {outcome:?}", target.name);
            return;
        }
    }
    let outcome = retain_filtered_playlist(groups, filter);
    debug!("Target '{}' persist filter outcome: {outcome:?}", target.name);
}

pub(crate) struct PreparedTarget {
    pub(crate) library_empty: tuliprox_repository::LibraryEmptyPublication,
    pub(crate) target: ConfigTarget,
    pub(crate) playlist: Vec<PlaylistGroup>,
    pub(crate) epg: Vec<Epg>,
    pub(crate) generated_epg: GeneratedGuide,
    pub(crate) generated_epg_origins: GeneratedEpgOrigins,
    pub(crate) processing: PipelineStats,
    pub(crate) accepted_empty_clusters: ClusterFlags,
    /// True when the candidate is empty because hidden overrides
    /// removed items that would otherwise have passed the filters
    /// and no input contributed anything else, so the empty result
    /// replaces the published playlist instead of keeping the
    /// previous one.
    pub(crate) intentional_empty: bool,
    /// Hidden items that would otherwise have passed the filters,
    /// kept so finalization can tell which filtered outputs a hide
    /// emptied.
    pub(crate) hidden_eligible_items: Vec<PlaylistItem>,
    pub(crate) catchup_loss: CatchupLossTracker,
    pub(crate) analytics_input: TargetAnalyticsInput,
    pub(crate) overrides: Arc<TargetOverrideSet>,
    /// Saved channel order of the target; `None` for targets without one.
    pub(crate) channel_order: Option<Arc<ChannelOrderSet>>,
}

async fn load_target_bouquet_filter<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target_name: &str,
    aliases: &Arc<tuliprox_core::model::InputAliasMap>,
) -> Result<Option<tuliprox_core::model::TargetBouquetFilter>, TuliproxError> {
    let bouquet_file = tuliprox_repository::load_target_bouquet(&ctx.config, target_name).await?;
    let bouquet_filter = bouquet_file
        .and_then(|file| tuliprox_core::model::TargetBouquetFilter::from_dto(file.bouquet, Arc::clone(aliases)));
    if let Some(ref filter) = bouquet_filter {
        let (live, vod, series) = filter.cluster_counts();
        debug!(
            "Loaded target bouquet for '{target_name}': live={live:?}, vod={vod:?}, series={series:?}, channels={}",
            filter.channel_count()
        );
    }
    Ok(bouquet_filter)
}

/// An empty result keeps the previous playlist. With single channels that is easy to miss, so it is a warning then.
async fn log_empty_playlist(config: &AppConfig, target_name: &str) {
    let stored = tuliprox_repository::load_target_bouquet(config, target_name).await.ok().flatten();
    match stored.map_or(0, |file| file.bouquet.channel_count()) {
        0 => info!("Playlist is empty: {target_name}"),
        chosen => warn!(
            "Target '{target_name}' keeps its previous playlist: nothing is left of its groups and its {chosen} \
             chosen channels"
        ),
    }
}

/// A target's processing filter may call `plugin.<id>.<fn>(…)`. When the plugin is not installed or not
/// enabled, nothing can answer that term: the host's default is `false` for every item, so the filter
/// would drop the whole playlist and still report the target as successful. Fail the target instead —
/// it keeps its previous output, and the log names the plugin and the fix.
fn ensure_filter_plugins_available<P: PluginHost>(plugins: &P, target: &ConfigTarget) -> Result<(), TuliproxError> {
    let Some(filter) = target.filter.processing.as_ref() else {
        return Ok(());
    };
    for call in filter.plugin_calls() {
        if !plugins.provides(PluginHook::FilterEval, call.plugin) {
            return Err(TuliproxError::ConfigTarget(format!(
                "target '{}' is inactive: its filter calls plugin '{}', which is not installed or not enabled; \
                 the target keeps its previous playlist",
                target.name, call.plugin
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
pub(crate) async fn prepare_playlist_for_target<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    playlists: &mut [FetchedPlaylist<'_>],
    target: &ConfigTarget,
    stats: &mut HashMap<Arc<str>, InputStats>,
    errors: &mut Vec<TuliproxError>,
    accepted_empty_clusters: ClusterFlags,
    consume_input_source: bool,
    input_plugins: &HashMap<Arc<str>, PluginRunReport>,
    analytics_info: &Arc<SourceAnalyticsInfo>,
    input_overrides: &Arc<InputOverrideSet>,
) -> Result<PreparedTarget, Vec<TuliproxError>> {
    debug_if_enabled!("Processing order is {}", &target.processing_order);
    log_memory_snapshot(format!("target '{}' start", target.name).as_str());

    let mut duplicates: HashSet<UUIDType> = HashSet::new();
    let mut new_epg = vec![];
    let mut generated_epg = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    let now_secs = i64::try_from(shared::utils::current_time_secs()).unwrap_or(0);
    let mut new_playlist: Vec<PlaylistGroup> = vec![];
    let mut aggregate_outcome = PipelineOutcome::hidden_aggregate();
    let previous_error_count = errors.len();
    let mut has_empty_library = false;
    let mut all_inputs_empty = !playlists.is_empty();
    let mut hidden_items_final: Vec<PlaylistItem> = Vec::new();
    let mut all_inputs_post_empty = !playlists.is_empty();
    let mut only_library_inputs = true;
    // The caller has already required Ready for every input. An empty foreign input
    // still needs its own Force contract; it cannot borrow Library's filter permission.
    let mut non_library_inputs_populated = true;

    let analytics_input = TargetAnalyticsInput { started: Instant::now(), source_info: Arc::clone(analytics_info) };
    let mut catchup_loss = CatchupLossTracker::new();

    debug!("Executing processing pipes");
    let broadcast_step = create_broadcast_callback(&ctx.events, &ctx.run_id, ctx.execution_order);
    ensure_filter_plugins_available(&ctx.plugins, target).map_err(|err| vec![err])?;
    let bouquet_filter =
        load_target_bouquet_filter(ctx, &target.name, &input_overrides.aliases).await.map_err(|err| vec![err])?;
    let target_input_names: Vec<&str> = playlists.iter().map(|p| p.input.name.as_ref()).collect();
    let target_overrides =
        Arc::new(TargetOverrideSet::load_for_target(input_overrides, &ctx.config, target, &target_input_names).await);
    let channel_order =
        ChannelOrderSet::load_for_target(&ctx.config, &target.name, Arc::clone(&input_overrides.aliases)).await;
    let pipe = get_processing_pipe(target);
    let origins = playlists.iter().map(|fpl| fpl.input).collect::<Vec<_>>();
    let mut managed = reconcile_target_managed(
        &ctx.plugins,
        target,
        &origins,
        bouquet_filter.as_ref(),
        &mut aggregate_outcome.plugins,
    )
    .await
    .map_err(|abort| vec![TuliproxError::Plugin(abort.to_string())])?;
    let mut step = StepMeasure::new(&target.name, broadcast_step);
    let keep_source_rows = target.movie_guide_channels().as_ref().map(MovieGuideChannels::source_row_filter);
    let preserve_rows: PreserveProgrammeRows<'_> = keep_source_rows.as_ref().map(|keep| keep as _);
    for provider_fpl in playlists.iter_mut() {
        let insertion = managed.remove(&provider_fpl.input.name).unwrap_or_default();
        let input_is_empty = provider_fpl.source.is_empty() && insertion.is_empty();
        all_inputs_empty &= input_is_empty;
        only_library_inputs &= matches!(provider_fpl.input.input_type, InputType::Library | InputType::MusicLibrary);
        non_library_inputs_populated &=
            matches!(provider_fpl.input.input_type, InputType::Library | InputType::MusicLibrary) || !input_is_empty;
        has_empty_library |=
            matches!(provider_fpl.input.input_type, InputType::Library | InputType::MusicLibrary) && input_is_empty;
        // `on-playlist-loaded` ran once for the input; every target that consumes it reports it once.
        if let Some(loaded) = input_plugins.get(&provider_fpl.input.name) {
            aggregate_outcome.plugins.merge(loaded.clone());
        }
        log_memory_snapshot(
            format!("target '{}' input '{}' before_pipe", target.name, provider_fpl.input.name).as_str(),
        );
        step.broadcast("Executing transformations on '{}' playlist", &target.name);
        let (mut processed_fpl, mut input_outcome) = execute_pipe_with_insertions_and_loss_tracker(
            target,
            &pipe,
            provider_fpl,
            &mut duplicates,
            consume_input_source,
            bouquet_filter.as_ref(),
            &ctx.plugins,
            Some(&target_overrides),
            insertion,
            &ctx.imdb,
            Some(&mut catchup_loss),
        )
        .await
        .map_err(|err| vec![err])?;
        debug!("Target '{}' input '{}' pipeline outcome: {input_outcome:?}", target.name, provider_fpl.input.name);
        // The hidden groups ride the remaining per-input stages
        // below before they count as empty-publication evidence.
        let mut hidden_groups = std::mem::take(&mut input_outcome.hidden_eligible_groups);
        all_inputs_post_empty &= processed_fpl.source.is_empty();
        aggregate_outcome.merge(input_outcome);
        log_memory_snapshot(
            format!("target '{}' input '{}' after_pipe", target.name, provider_fpl.input.name).as_str(),
        );
        processed_fpl.sort_by_provider_ordinal();
        let series_report = playlist_resolve(ctx, target, errors, &pipe, provider_fpl, &mut processed_fpl).await;
        aggregate_outcome.plugins.merge(series_report);
        {
            let locked = target_overrides.target_locked();
            if !locked.is_empty() {
                reapply_to_fpl(&mut processed_fpl, &locked);
            }
        }
        log_memory_snapshot(
            format!("target '{}' input '{}' after_vod_resolve", target.name, provider_fpl.input.name).as_str(),
        );
        let clear_invalid_epg_ids = target.options.as_ref().is_some_and(ConfigTargetOptions::clear_invalid_epg_ids);
        let input_epg_start = new_epg.len();
        let epg_assign_options = EpgAssignOptions {
            preserve_rows,
            // An input in maintenance runs no plugin hook that could reach its provider's EPG.
            plugin_hooks: !ctx.is_input_in_maintenance(&processed_fpl.input.name),
            ..EpgAssignOptions::from_target_options(target.options.as_ref())
        };
        let epg_report = process_playlist_epg(&ctx.plugins, &mut processed_fpl, &mut new_epg, epg_assign_options).await;
        aggregate_outcome.plugins.merge(epg_report);
        inject_managed_epg_for_slice(&mut processed_fpl, &mut new_epg, input_epg_start);
        if epg_assign_options.plugin_hooks {
            enrich_playlist_programmes(
                &ctx.plugins,
                &HookCtx::new(&target.name).with_input(&processed_fpl.input.name),
                &mut new_epg[input_epg_start..],
                &mut aggregate_outcome.plugins,
            )
            .await;
        }
        {
            let locked = target_overrides.target_locked();
            if !locked.is_empty() {
                reapply_to_fpl(&mut processed_fpl, &locked);
            }
            capture_generated_epg_for_slice(
                target,
                &mut processed_fpl,
                &new_epg[input_epg_start..],
                &locked,
                &mut generated_epg,
                now_secs,
            );
        }
        log_memory_snapshot(
            format!("target '{}' input '{}' after_epg_apply", target.name, processed_fpl.input.name).as_str(),
        );
        let deduplicate = target.execution_plan.pre_transform_identity_dedup;
        if let Some(mut groups) = map_playlist_at_stage_with_loss_tracker(
            &mut processed_fpl.source,
            target,
            MappingStage::AfterEpg,
            deduplicate.then_some(&mut duplicates),
            Some(&mut catchup_loss),
        ) {
            catchup_loss.snapshot_after_mapping();
            let locked = target_overrides.target_locked();
            if !locked.is_empty() {
                reapply_to_groups(&mut groups, &locked);
            }
            processed_fpl.source = MemoryPlaylistSource::new(groups).into_source();
        }
        if epg_assign_options.adopt_guide_id_case && (processed_fpl.epg.is_some() || new_epg.len() > input_epg_start) {
            adopt_guide_live_epg_id_case(&mut processed_fpl, &new_epg[input_epg_start..]);
            let locked = target_overrides.target_locked();
            if !locked.is_empty() {
                reapply_to_fpl(&mut processed_fpl, &locked);
            }
        }
        if clear_invalid_epg_ids && processed_fpl.epg.is_some() {
            clear_invalid_live_epg_ids(&mut processed_fpl, &new_epg[input_epg_start..], Some(&generated_epg.guide));
            let locked = target_overrides.target_locked();
            if !locked.is_empty() {
                reapply_to_fpl(&mut processed_fpl, &locked);
            }
        }
        // Replay the same post-pipeline stages on the hidden items
        // so empty-publication evidence reads the final values the
        // output filters see for survivors. The mapping replay runs
        // without the dedup set: a hidden item must not take a
        // survivor's dedup slot.
        if !hidden_groups.is_empty() {
            let mut hidden_source = MemoryPlaylistSource::new(hidden_groups).into_source();
            if let Some(mut groups) = map_playlist_at_stage(&mut hidden_source, target, MappingStage::AfterEpg, None) {
                let locked = target_overrides.target_locked();
                if !locked.is_empty() {
                    reapply_to_groups(&mut groups, &locked);
                }
                hidden_groups = groups;
            } else {
                hidden_groups = hidden_source.take_groups();
            }
            let adopt_case = epg_assign_options.adopt_guide_id_case
                && (processed_fpl.epg.is_some() || new_epg.len() > input_epg_start);
            let clear_case = clear_invalid_epg_ids && processed_fpl.epg.is_some();
            if adopt_case || clear_case {
                let mut hidden_fpl = FetchedPlaylist {
                    input: processed_fpl.input,
                    source: MemoryPlaylistSource::new(hidden_groups).into_source(),
                    epg: None,
                    managed_epg: crate::fetched_playlist::ManagedEpg::default(),
                };
                if adopt_case {
                    adopt_guide_live_epg_id_case(&mut hidden_fpl, &new_epg[input_epg_start..]);
                    let locked = target_overrides.target_locked();
                    if !locked.is_empty() {
                        reapply_to_fpl(&mut hidden_fpl, &locked);
                    }
                }
                if clear_case {
                    clear_invalid_live_epg_ids(
                        &mut hidden_fpl,
                        &new_epg[input_epg_start..],
                        Some(&generated_epg.guide),
                    );
                    let locked = target_overrides.target_locked();
                    if !locked.is_empty() {
                        reapply_to_fpl(&mut hidden_fpl, &locked);
                    }
                }
                hidden_groups = hidden_fpl.source.take_groups();
            }
            hidden_items_final.extend(hidden_groups.into_iter().flat_map(|group| group.channels));
        }
        if let Some(stat) = stats.get_mut(&processed_fpl.input.name) {
            stat.processed_stats.group_count = processed_fpl.get_group_count();
            stat.processed_stats.channel_count = processed_fpl.get_channel_count();
        }
        new_playlist.extend(processed_fpl.source.take_groups());
        log_memory_snapshot(
            format!("target '{}' input '{}' after_take_groups", target.name, processed_fpl.input.name).as_str(),
        );
        tokio::task::yield_now().await;
    }
    catchup_loss.end_inputs();
    generated_epg.log_summary(&target.name);
    step.tick("filter rename map + epg");
    log_memory_snapshot(format!("target '{}' after_filter_rename_map_epg", target.name).as_str());
    step.stop("Preparing playlist");
    if ctx.replace_target_contents {
        let target_errors = errors.split_off(previous_error_count);
        if !target_errors.is_empty() {
            return Err(target_errors);
        }
        if aggregate_outcome.plugins.hooks.iter().any(|hook| hook.errors > 0) {
            return Err(vec![TuliproxError::Plugin("A target processing plugin failed".to_string())]);
        }
    }
    Ok(PreparedTarget {
        library_empty: match (has_empty_library, all_inputs_empty && only_library_inputs) {
            (true, true) => tuliprox_repository::LibraryEmptyPublication::CompleteTarget,
            (true, false) if non_library_inputs_populated && accepted_empty_clusters.is_empty() => {
                tuliprox_repository::LibraryEmptyPublication::FilterableContribution
            }
            (true, false) => tuliprox_repository::LibraryEmptyPublication::Contribution,
            (false, _) => tuliprox_repository::LibraryEmptyPublication::None,
        },
        target: target.clone(),
        playlist: new_playlist,
        epg: new_epg,
        generated_epg: generated_epg.guide,
        generated_epg_origins: generated_epg.origins,
        processing: aggregate_outcome.to_stats(),
        accepted_empty_clusters,
        // Only a hidden candidate that survived the AfterEpg replay
        // is evidence; one the replay discarded would not have
        // published either.
        intentional_empty: !hidden_items_final.is_empty() && all_inputs_post_empty,
        hidden_eligible_items: hidden_items_final,
        catchup_loss,
        analytics_input,
        overrides: target_overrides,
        channel_order,
    })
}

/// Spill each `Epg` source to a temp `BPlusTree` and merge them. Extracted
/// from `finalize_prepared_target` so it can be unit-tested without
/// constructing a full `PlaylistProcessingContext`.
///
/// Returns `Ok(None)` if `sources` is empty (no EPG to merge), matching
/// the contract of `flatten_tvguide`. The temp directory lives inside
/// this function call — all temp files are removed by the
/// `DiskEpgSource` drop guards before this function returns.
pub(crate) fn spill_epg_to_disk(
    sources: Vec<Epg>,
    source_rows: PreserveProgrammeRows<'_>,
    output_rows: PreserveProgrammeRows<'_>,
) -> Result<Option<Epg>, TuliproxError> {
    let dir =
        tempfile::tempdir().map_err(|e| TuliproxError::RepositoryXtream(format!("tempdir for EPG spill: {e}")))?;
    let mut disk_sources = Vec::with_capacity(sources.len());
    for (source_order, guide) in sources.into_iter().enumerate() {
        let mut acc = EpgMergeAccumulator::new();
        acc.set_attributes_if_preferred(guide.priority, source_order, guide.attributes);
        for channel in guide.children {
            acc.add_channel_with_programmes(
                guide.priority,
                source_order,
                guide.logo_override,
                std::sync::Arc::unwrap_or_clone(channel),
            );
        }
        let path = dir.path().join(format!("epg-src-{source_order}.db"));
        let source_order_u32 = u32::try_from(source_order).unwrap_or(0);
        let source = acc
            .finish_into_disk(path, guide.priority, source_order_u32, source_rows)
            .map_err(|e| TuliproxError::RepositoryXtream(format!("EPG spill to disk failed: {e}")))?;
        disk_sources.push(source);
    }
    if disk_sources.is_empty() {
        Ok(None)
    } else {
        merge_epg_trees(disk_sources, output_rows)
            .map_err(|e| TuliproxError::RepositoryXtream(format!("EPG disk merge failed: {e}")))
            .map(|opt| opt.map(|(epg, _)| epg))
    }
}

/// Merges the guides of all sources into the guide of `target`. With `on_disk` every source is
/// drained to a temp tree first. A failed spill is an error and never falls back to memory,
/// because large feeds would run out of it.
fn merge_target_epg(target: &ConfigTarget, sources: Vec<Epg>, on_disk: bool) -> Result<Option<Epg>, TuliproxError> {
    let movie_channels = target.movie_guide_channels();
    let keep_output_rows = |id: &str| movie_channels.as_ref().is_some_and(|c| c.archive_for_guide_id(id).is_some());
    let output_rows: PreserveProgrammeRows<'_> = movie_channels.as_ref().map(|_| &keep_output_rows as _);
    if !on_disk {
        return Ok(flatten_tvguide(sources, output_rows));
    }
    let keep_source_rows = movie_channels.as_ref().map(MovieGuideChannels::source_row_filter);
    let source_rows = keep_source_rows.as_ref().map(|keep| keep as _);
    spill_epg_to_disk(sources, source_rows, output_rows)
}

fn finalization_step_label(view: &str, stage: &str) -> String {
    if view.is_empty() {
        stage.to_string()
    } else {
        format!("{view} {stage}")
    }
}

/// The distinct group titles of `playlist`, in first-seen order.
fn group_titles(playlist: &[PlaylistGroup]) -> Vec<String> {
    let mut seen: HashSet<&str> = HashSet::new();
    playlist.iter().filter(|group| seen.insert(&group.title)).map(|group| group.title.to_string()).collect()
}

/// Apply a `merge-groups` decision: rename every member group (and its
/// channels' `group`) to its canonical title, so `flatten_groups` merges them.
/// Titles the playlist does not have are ignored, a member named under two
/// canonical titles goes to the first one. Returns the number of renamed groups.
pub(crate) fn apply_group_merge(playlist: &mut [PlaylistGroup], merge: &PluginGroupMerge) -> usize {
    let mut canonical_of: HashMap<&str, &str> = HashMap::new();
    for (canonical, members) in merge.iter().filter(|(canonical, _)| !canonical.trim().is_empty()) {
        for member in members {
            canonical_of.entry(member.as_str()).or_insert(canonical.as_str());
        }
    }
    let mut renamed = 0;
    for group in playlist {
        let Some(canonical) = canonical_of.get(&*group.title).copied().filter(|canonical| **canonical != *group.title)
        else {
            continue;
        };
        let title = canonical.intern();
        group.title = Arc::clone(&title);
        for channel in &mut group.channels {
            channel.header.group = Arc::clone(&title);
        }
        renamed += 1;
    }
    renamed
}

/// `resolve-duplicates` decision for the post-merge pass: one guest call per
/// duplicate group, aligned with [`group_duplicates`] of `playlist`.
async fn plugin_duplicate_keepers<P: PluginHost>(
    plugins: &P,
    plugin: &str,
    ctx: &HookCtx<'_>,
    dedup_config: &DeduplicateConfig,
    playlist: &[PlaylistGroup],
    skip: &HashSet<UUIDType>,
    report: &mut PluginRunReport,
) -> Result<Option<PluginKeepers>, PluginAbort> {
    let sets = group_duplicates(dedup_config, playlist, skip);
    if sets.is_empty() {
        return Ok(None);
    }
    let groups = plugin_duplicate_groups(playlist, &sets);
    plugins.resolve_duplicates(plugin, ctx, &groups, report).await
}

/// Flush the catalog into one merged, deduplicated playlist.
///
/// Async, with the two strategy hooks as prepare -> apply (plan §7
/// pattern 2): `merge-groups` renames members before `flatten_groups`, and
/// `resolve-duplicates` hands the keepers to the otherwise synchronous
/// `deduplicate_playlist`.
pub(crate) async fn prepare_eligible_catalog<P: PluginHost>(
    plugins: &P,
    target: &ConfigTarget,
    mut playlist: Vec<PlaylistGroup>,
    group_uuids: &HashSet<UUIDType>,
    step: &mut StepMeasure,
    report: &mut PluginRunReport,
    mut catchup_loss: Option<&mut CatchupLossTracker>,
) -> Result<Vec<PlaylistGroup>, PluginAbort> {
    let ctx = HookCtx::new(&target.name);
    let strategies = &target.execution_plan.plugin_strategies;
    if let Some(plugin) = &strategies.merge_groups {
        let titles = group_titles(&playlist);
        if !titles.is_empty() {
            if let Some(merge) = plugins.merge_groups(plugin.id(), &ctx, &titles, report).await? {
                let renamed = apply_group_merge(&mut playlist, &merge);
                debug!("Target '{}': plugin {} merged {renamed} groups", target.name, plugin.id());
            }
        }
    }
    let mut playlist = flatten_groups(playlist);
    step.tick("playlist merge");
    log_memory_snapshot(format!("target '{}' after_playlist_merge", target.name).as_str());
    if let Some(dedup_config) = target.execution_plan.post_merge_content_dedup.as_ref() {
        let keepers = match &strategies.resolve_duplicates {
            Some(plugin) => {
                plugin_duplicate_keepers(plugins, plugin.id(), &ctx, dedup_config, &playlist, group_uuids, report)
                    .await?
            }
            None => None,
        };
        let removed = crate::processor::deduplicate::deduplicate_playlist(
            dedup_config,
            &mut playlist,
            keepers.as_ref(),
            group_uuids,
            |item| {
                if let Some(tracker) = catchup_loss.as_deref_mut() {
                    if tracker.counts(item) {
                        tracker.record_loss_item(item, "duplicate", "duplicate");
                    }
                }
            },
        );
        if removed > 0 {
            info!("Deduplicated {removed} eligible channels for target {}", target.name);
        }
        step.tick("playlist dedup");
        log_memory_snapshot(format!("target '{}' after_playlist_dedup", target.name).as_str());
    }
    Ok(playlist)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaylistViewKind {
    Base,
    Xtream,
}

impl PlaylistViewKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Xtream => "Xtream",
        }
    }

    pub(crate) fn warns_duplicates(self) -> bool { matches!(self, Self::Base) }
}

/// Every channel of a view, in view order: what the finalize-side hooks index.
fn flat_items(playlist: &[PlaylistGroup]) -> Vec<&PlaylistItem> {
    playlist.iter().flat_map(|group| group.channels.iter()).collect()
}

/// `sort-key` decision for one view: one key per channel in `flat_items` order.
async fn plugin_sort_keys<P: PluginHost>(
    plugins: &P,
    plugin: &str,
    ctx: &HookCtx<'_>,
    playlist: &[PlaylistGroup],
    report: &mut PluginRunReport,
) -> Result<Option<PluginSortKeys>, PluginAbort> {
    let items = flat_items(playlist);
    if items.is_empty() {
        return Ok(None);
    }
    plugins.sort_keys(plugin, ctx, &items, report).await
}

/// Apply an `after-sort` order, a permutation of the view's flat channel
/// indices (`order[k]` = the channel that comes `k`-th). Channels reorder
/// within their group by rank and groups by their first channel's rank, so a
/// plugin cannot move a channel into another group. An order that is not a
/// permutation of `0..channels` changes nothing.
pub(crate) fn apply_after_sort(playlist: &mut Vec<PlaylistGroup>, order: &[usize]) -> Result<(), String> {
    let total: usize = playlist.iter().map(|group| group.channels.len()).sum();
    if order.len() != total {
        return Err(format!("{} indices for {total} channels", order.len()));
    }
    let mut rank = vec![usize::MAX; total];
    for (position, &index) in order.iter().enumerate() {
        match rank.get_mut(index) {
            None => return Err(format!("index {index} is out of bounds")),
            Some(slot) if *slot != usize::MAX => return Err(format!("duplicate index {index}")),
            Some(slot) => *slot = position,
        }
    }

    let mut offset = 0;
    let mut keyed = Vec::with_capacity(playlist.len());
    for mut group in std::mem::take(playlist) {
        let len = group.channels.len();
        let ranks = &rank[offset..offset + len];
        offset += len;
        let mut indices: Vec<usize> = (0..len).collect();
        indices.sort_by_key(|index| ranks[*index]);
        let first_rank = indices.first().map_or(usize::MAX, |index| ranks[*index]);
        let mut channels: Vec<Option<PlaylistItem>> =
            std::mem::take(&mut group.channels).into_iter().map(Some).collect();
        group.channels = indices.iter().filter_map(|index| channels[*index].take()).collect();
        keyed.push((first_rank, group));
    }
    keyed.sort_by_key(|(first_rank, _)| *first_rank);
    *playlist = keyed.into_iter().map(|(_, group)| group).collect();
    Ok(())
}

/// A channel's identity across the views of one target: its uuid and how many
/// channels with that uuid came before it in the view.
type ChnoKey = (UUIDType, u32);

/// Plugin channel numbers of one target, computed once for the first view and
/// reused for the second so a channel has one number in both.
type PluginChnos = Option<HashMap<ChnoKey, u32>>;

fn chno_keys(items: &[&PlaylistItem]) -> Vec<ChnoKey> {
    let mut seen: HashMap<UUIDType, u32> = HashMap::new();
    items
        .iter()
        .map(|item| {
            let uuid = *item.header.get_uuid();
            let seen_before = seen.entry(uuid).or_insert(0);
            let key = (uuid, *seen_before);
            *seen_before += 1;
            key
        })
        .collect()
}

/// `assign-channel-numbers` decision for the first view, keyed by item
/// identity. Zero chnos and indices outside the view are dropped.
async fn plugin_chno_numbers<P: PluginHost>(
    plugins: &P,
    plugin: &str,
    ctx: &HookCtx<'_>,
    playlist: &[PlaylistGroup],
    report: &mut PluginRunReport,
) -> Result<HashMap<ChnoKey, u32>, PluginAbort> {
    let items = flat_items(playlist);
    if items.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(chnos) = plugins.assign_chno(plugin, ctx, &items, report).await? else {
        return Ok(HashMap::new());
    };
    let keys = chno_keys(&items);
    Ok(chnos
        .into_iter()
        .filter(|(_, chno)| *chno != 0)
        .filter_map(|(index, chno)| keys.get(index).map(|key| (*key, chno)))
        .collect())
}

/// Give the listed channels their plugin number; the host numbers the rest
/// (`assign_channel_no_playlist` skips every number already taken).
pub(crate) fn apply_plugin_chnos(playlist: &mut [PlaylistGroup], numbers: &HashMap<ChnoKey, u32>) -> usize {
    let keys = chno_keys(&flat_items(playlist));
    let mut assigned = 0;
    for (channel, key) in playlist.iter_mut().flat_map(|group| group.channels.iter_mut()).zip(keys) {
        if let Some(chno) = numbers.get(&key) {
            channel.header.chno = *chno;
            assigned += 1;
        }
    }
    assigned
}

/// One union group of the hidden finalisation: a survivor group
/// by index, or a loose group for candidates no survivor group
/// matches. `homed` holds candidate indices in input order,
/// `moved_in` those a locked override moved here.
struct HiddenSegment {
    title: Arc<str>,
    cluster: XtreamCluster,
    survivor_group: Option<usize>,
    homed: Vec<usize>,
    moved_in: Vec<usize>,
}

fn hidden_segments(hidden: &[PlaylistItem], survivors: &[PlaylistGroup]) -> Vec<HiddenSegment> {
    let mut segments: Vec<HiddenSegment> = survivors
        .iter()
        .enumerate()
        .map(|(index, group)| HiddenSegment {
            title: Arc::clone(&group.title),
            cluster: group.xtream_cluster,
            survivor_group: Some(index),
            homed: Vec::new(),
            moved_in: Vec::new(),
        })
        .collect();
    for (index, item) in hidden.iter().enumerate() {
        let home = segments.iter().position(|segment| {
            segment.survivor_group.is_some()
                && segment.title == item.header.group
                && segment.cluster == item.header.xtream_cluster
        });
        let home = match home {
            Some(home) => Some(home),
            None => segments.iter().position(|segment| {
                segment.survivor_group.is_none()
                    && segment.title == item.header.group
                    && segment.cluster == item.header.xtream_cluster
            }),
        };
        match home {
            Some(home) => segments[home].homed.push(index),
            None => segments.push(HiddenSegment {
                title: Arc::clone(&item.header.group),
                cluster: item.header.xtream_cluster,
                survivor_group: None,
                homed: vec![index],
                moved_in: Vec::new(),
            }),
        }
    }
    segments
}

/// Regroups candidates whose locked override moved them, like
/// `regroup_moved_items` does for the survivors.
fn regroup_hidden_clones(
    clones: &[PlaylistItem],
    segments: &mut Vec<HiddenSegment>,
    locked: &HashMap<UUIDType, Arc<ItemOverride>>,
) {
    let mut moved: Vec<usize> = Vec::new();
    for segment in segments.iter_mut() {
        let mut kept = Vec::with_capacity(segment.homed.len());
        for index in std::mem::take(&mut segment.homed) {
            let item = &clones[index];
            let is_moved = resolve_item_uuid(item).is_some_and(|uuid| locked.contains_key(&uuid))
                && item.header.group != segment.title;
            if is_moved {
                moved.push(index);
            } else {
                kept.push(index);
            }
        }
        segment.homed = kept;
    }
    for index in moved {
        let title = Arc::clone(&clones[index].header.group);
        let cluster = clones[index].header.xtream_cluster;
        match segments.iter().position(|segment| segment.cluster == cluster && segment.title == title) {
            Some(home) => segments[home].moved_in.push(index),
            None => segments.push(HiddenSegment {
                title,
                cluster,
                survivor_group: None,
                homed: Vec::new(),
                moved_in: vec![index],
            }),
        }
    }
}

/// Hidden candidates at the channel numbers finalization would
/// have assigned them next to the actual survivors of one view:
/// plugin numbers and locked overrides apply first, then the
/// sequential assignment skips every number a survivor holds.
/// Survivors are only read (uuids and numbers); just the
/// candidate clones change, in union group order.
pub(crate) fn finalized_hidden_items(
    hidden: &[PlaylistItem],
    survivors: &[PlaylistGroup],
    plugin_numbers: Option<&HashMap<ChnoKey, u32>>,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
) -> Vec<PlaylistItem> {
    if hidden.is_empty() {
        return Vec::new();
    }
    let mut clones: Vec<PlaylistItem> = hidden.to_vec();
    let mut segments = hidden_segments(hidden, survivors);
    if let Some(numbers) = plugin_numbers.filter(|numbers| !numbers.is_empty()) {
        let mut seen: HashMap<UUIDType, u32> = HashMap::new();
        for segment in &segments {
            if let Some(group_index) = segment.survivor_group {
                for channel in &survivors[group_index].channels {
                    *seen.entry(*channel.header.get_uuid()).or_default() += 1;
                }
            }
            for &index in &segment.homed {
                let channel = &mut clones[index];
                let uuid = *channel.header.get_uuid();
                let occurrence = seen.entry(uuid).or_default();
                let key = (uuid, *occurrence);
                *occurrence += 1;
                if let Some(chno) = numbers.get(&key) {
                    channel.header.chno = *chno;
                }
            }
        }
    }
    if let Some(locked) = locked.filter(|locked| !locked.is_empty()) {
        reapply_target_overrides_ext(clones.iter_mut(), locked, false);
        regroup_hidden_clones(&clones, &mut segments, locked);
    }
    let mut assigned: HashSet<u32> = survivors
        .iter()
        .flat_map(|group| &group.channels)
        .filter(|channel| channel.header.chno != 0)
        .map(|channel| channel.header.chno)
        .collect();
    assigned.extend(clones.iter().filter(|channel| channel.header.chno != 0).map(|channel| channel.header.chno));
    let mut chno = 1u32;
    let mut order: Vec<usize> = Vec::with_capacity(clones.len());
    for segment in &segments {
        if let Some(group_index) = segment.survivor_group {
            for channel in &survivors[group_index].channels {
                if channel.header.chno == 0 {
                    while assigned.contains(&chno) {
                        chno += 1;
                    }
                    chno += 1;
                }
            }
        }
        for &index in segment.homed.iter().chain(segment.moved_in.iter()) {
            let channel = &mut clones[index];
            if channel.header.chno == 0 {
                while assigned.contains(&chno) {
                    chno += 1;
                }
                channel.header.chno = chno;
                chno += 1;
            }
            order.push(index);
        }
    }
    order.into_iter().map(|index| clones[index].clone()).collect()
}

/// Persist-filter-admitted hidden candidates for the base view and,
/// when curation emits one, for the Xtream view. Each view finalises
/// its own candidates against its own survivors, so a filter on
/// channel numbers or category groups sees the numbers the hidden
/// item would carry in the output it is tested against.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admitted_hidden_per_view(
    hidden: &[PlaylistItem],
    base: &[PlaylistGroup],
    xtream: Option<&[PlaylistGroup]>,
    persist_filter: Option<&shared::foundation::Filter>,
    plugin_numbers: Option<&HashMap<ChnoKey, u32>>,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
) -> (Vec<PlaylistItem>, Option<Vec<PlaylistItem>>) {
    let admitted = |items: &[PlaylistItem]| -> Vec<PlaylistItem> {
        items
            .iter()
            .filter(|item| {
                persist_filter.is_none_or(|filter| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }))
            })
            .cloned()
            .collect()
    };
    let base_admitted = admitted(&finalized_hidden_items(hidden, base, plugin_numbers, locked));
    let xtream_admitted = xtream.map(|view| admitted(&finalized_hidden_items(hidden, view, plugin_numbers, locked)));
    (base_admitted, xtream_admitted)
}

/// Runs once per view (base, and Xtream when curation emits one).
///
/// Async per plan §7 *Sync/async boundary*, pattern 1 ("lift the loop, keep the
/// work sync"): the stage arms stay sync, and `after-sort` is awaited between
/// the `Sort` and `AssignChannelNumbers` arms. `sort-key` and
/// `assign-channel-numbers` are prepare -> apply data computed here, before the
/// sync arm that consumes them.
///
/// `locked` holds the target's manual overrides, re-applied after the appearance merge and
/// before channel numbers are assigned so no later stage can undo them. The returned view
/// is unfiltered: callers number hidden candidates against it and then apply the persist
/// filter.
#[allow(clippy::too_many_arguments)]
pub(super) async fn finalize_playlist_view<P: PluginHost>(
    plugins: &P,
    target: &ConfigTarget,
    playlist: Vec<PlaylistGroup>,
    step: &mut StepMeasure,
    view_kind: PlaylistViewKind,
    chnos: &mut PluginChnos,
    report: &mut PluginRunReport,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
    channel_order: Option<&ChannelOrderSet>,
    failover_groups: &[tuliprox_repository::PendingFailoverGroup],
) -> Result<Vec<PlaylistGroup>, PluginAbort> {
    let view = view_kind.label();
    let mut playlist = flatten_groups(playlist);
    step.tick(&finalization_step_label(view, "appearance merge"));
    if let Some(locked) = locked.filter(|l| !l.is_empty()) {
        reapply_to_groups(&mut playlist, locked);
    }
    let ctx = HookCtx::new(&target.name).with_view(view);
    let strategies = &target.execution_plan.plugin_strategies;

    for stage in FINALIZATION_ORDER.into_iter().skip(2) {
        match stage {
            FinalizationStage::Merge | FinalizationStage::Deduplicate => {
                unreachable!("eligibility merge and deduplication are completed before curation")
            }
            FinalizationStage::Sort => {
                let keys = match &strategies.sort_key {
                    Some(plugin) => plugin_sort_keys(plugins, plugin.id(), &ctx, &playlist, report).await?,
                    None => None,
                };
                if sort_playlist(target, &mut playlist, keys.as_ref(), channel_order) {
                    step.tick(&finalization_step_label(view, "playlist sort"));
                    log_memory_snapshot(format!("target '{}' {view} after_playlist_sort", target.name).as_str());
                }
                if plugins.wants(PluginHook::AfterSort, &target.name) {
                    let order = {
                        let items = flat_items(&playlist);
                        if items.is_empty() {
                            None
                        } else {
                            plugins.after_sort(&ctx, &items, report).await?
                        }
                    };
                    if let Some(order) = order {
                        match apply_after_sort(&mut playlist, &order) {
                            Ok(()) => step.tick(&finalization_step_label(view, "plugin sort")),
                            Err(err) => warn!(
                                "Target '{}' {view}: after-sort returned an invalid order ({err}); keeping the host order",
                                target.name
                            ),
                        }
                    }
                }
            }
            FinalizationStage::AssignChannelNumbers => {
                if let Some(plugin) = &strategies.assign_chno {
                    if chnos.is_none() {
                        *chnos = Some(plugin_chno_numbers(plugins, plugin.id(), &ctx, &playlist, report).await?);
                    }
                    if let Some(numbers) = chnos.as_ref().filter(|numbers| !numbers.is_empty()) {
                        apply_plugin_chnos(&mut playlist, numbers);
                    }
                }
                if let Some(locked) = locked.filter(|l| !l.is_empty()) {
                    reapply_to_groups(&mut playlist, locked);
                }
                clear_colliding_visible_member_chnos(&mut playlist, failover_groups);
                assign_channel_no_playlist(&mut playlist);
                if view_kind.warns_duplicates() {
                    if let Some(locked) = locked.filter(|l| !l.is_empty()) {
                        check_duplicate_manual_chno(&target.name, &playlist, locked);
                    }
                }
                step.tick(&finalization_step_label(view_kind.label(), "assigning channel numbers"));
                log_memory_snapshot(
                    format!("target '{}' {} after_assign_channel_numbers", target.name, view_kind.label()).as_str(),
                );
            }
            FinalizationStage::AssignCounters => {
                map_playlist_counter(target, &mut playlist);
                if let Some(locked) = locked.filter(|l| !l.is_empty()) {
                    reapply_to_groups_skip_chno(&mut playlist, locked);
                }
                step.tick(&finalization_step_label(view_kind.label(), "assigning channel counter"));
                log_memory_snapshot(
                    format!("target '{}' {} after_assign_channel_counter", target.name, view_kind.label()).as_str(),
                );
            }
        }
    }

    Ok(playlist)
}

// Keep construction and its diagnostic seam private to the processing boundary.
// Only fixed phase labels can reach the reporter, never dependency error details.
pub(super) fn build_target_tmdb_client(
    target: &ConfigTarget,
    configure: impl FnOnce() -> Result<reqwest::ClientBuilder, TuliproxError>,
    report: impl FnOnce(&'static str),
) -> Option<reqwest::Client> {
    let needs_tmdb = target.curation.as_ref().is_some_and(|config| {
        config.enabled && config.tmdb.as_ref().is_some_and(|source| source.enabled && !source.trending.is_empty())
    });
    if !needs_tmdb {
        return None;
    }
    let Ok(builder) = configure() else {
        report("phase=profile_configuration");
        return None;
    };
    if let Ok(client) = builder.build() {
        Some(client)
    } else {
        report("phase=client_build");
        None
    }
}

/// What finalizing a target produced: the persist result, the errors that do
/// not fail the target, and what plugins did on its finalize-side hooks.
pub(crate) type FinalizeOutcome = (Result<(), Vec<TuliproxError>>, Vec<TuliproxError>, PluginRunReport);

pub(crate) async fn finalize_prepared_target<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: Arc<PlaylistProcessingContext<E, M, P>>,
    prepared: PreparedTarget,
) -> FinalizeOutcome {
    // Keep TMDB transport settings independent of the generic client.
    let tmdb_client = build_target_tmdb_client(
        &prepared.target,
        || tuliprox_core::utils::network::request::create_tmdb_client(&ctx.config),
        |phase| {
            warn!("TMDB discovery client unavailable: target_id={} run_id={} {phase}", prepared.target.id, ctx.run_id);
        },
    );
    finalize_prepared_target_with_tmdb(ctx, prepared, tmdb_client.as_ref()).await
}

/// A group channel replaces the representative's uuid with the group uuid, so a target override
/// locked on the representative is unreachable under the group uuid. Register the same override
/// for the group uuid; copies of the group channel resolve it through their `failover_group_uuid`
/// in the re-apply path, so they need no lock entry of their own.
///
/// A member that stays visible has an own uuid and gets its override under that uuid. For the
/// representative the channel number is excluded, because it belongs to the group channel.
pub(crate) fn lock_group_representatives(
    pending: &[tuliprox_repository::PendingFailoverGroup],
    locked: &mut HashMap<UUIDType, Arc<ItemOverride>>,
) {
    if locked.is_empty() {
        return;
    }
    let original_uuids = original_member_uuids(pending);
    for group in pending {
        for (index, member) in group.members.iter().enumerate() {
            let Some(uuid) = original_member_uuid(member, &original_uuids) else {
                continue;
            };
            let Some(item_override) = locked.get(&uuid).map(Arc::clone) else {
                continue;
            };
            let visible_override = if index == 0 { without_chno(item_override) } else { item_override };
            locked.entry(crate::processor::failover_group::visible_member_uuid(&uuid)).or_insert(visible_override);
        }
        let Some(representative) = group.members.first() else {
            continue;
        };
        let Some(representative_uuid) = original_member_uuid(representative, &original_uuids) else {
            continue;
        };
        if let Some(item_override) = locked.get(&representative_uuid).map(Arc::clone) {
            locked.insert(group.group_uuid, item_override);
        }
    }
}

/// The first group in resolution order keeps each member's original uuid, while later shared
/// groups replace it with a per-group alias uuid. Record each member's original uuid on first
/// sight so a later group whose member was aliased still resolves its lock.
fn original_member_uuids(pending: &[tuliprox_repository::PendingFailoverGroup]) -> HashMap<(&str, &str), UUIDType> {
    let mut original_uuids: HashMap<(&str, &str), UUIDType> = HashMap::new();
    for group in pending {
        for member in &group.members {
            let stream_id = member.header.input_stream_id.as_ref();
            if !stream_id.is_empty() {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    original_uuids.entry((member.header.input_name.as_ref(), stream_id))
                {
                    if let Some(uuid) = resolve_item_uuid(member) {
                        entry.insert(uuid);
                    }
                }
            }
        }
    }
    original_uuids
}

fn original_member_uuid(member: &PlaylistItem, original_uuids: &HashMap<(&str, &str), UUIDType>) -> Option<UUIDType> {
    let stream_id = member.header.input_stream_id.as_ref();
    if stream_id.is_empty() {
        resolve_item_uuid(member)
    } else {
        original_uuids
            .get(&(member.header.input_name.as_ref(), stream_id))
            .copied()
            .or_else(|| resolve_item_uuid(member))
    }
}

fn without_chno(item_override: Arc<ItemOverride>) -> Arc<ItemOverride> {
    if item_override.chno.is_keep() {
        item_override
    } else {
        let mut stripped = (*item_override).clone();
        stripped.chno = FieldDelta::Keep;
        Arc::new(stripped)
    }
}

/// A visible member can carry the group channel number after the last override re-apply.
/// Clearing only the colliding number lets the assignment give it a fresh one; every
/// other number stays.
fn clear_colliding_visible_member_chnos(
    playlist: &mut [PlaylistGroup],
    groups: &[tuliprox_repository::PendingFailoverGroup],
) {
    if groups.is_empty() {
        return;
    }
    let mut group_chnos: HashMap<UUIDType, u32> = HashMap::new();
    for channel in playlist.iter().flat_map(|group| &group.channels) {
        if channel.header.failover_group_uuid == Some(channel.header.uuid) && channel.header.chno != 0 {
            group_chnos.insert(channel.header.uuid, channel.header.chno);
        }
    }
    if group_chnos.is_empty() {
        return;
    }
    let original_uuids = original_member_uuids(groups);
    let mut visible_groups: HashMap<UUIDType, UUIDType> = HashMap::new();
    for group in groups {
        for member in &group.members {
            if let Some(uuid) = original_member_uuid(member, &original_uuids) {
                visible_groups
                    .entry(crate::processor::failover_group::visible_member_uuid(&uuid))
                    .or_insert(group.group_uuid);
            }
        }
    }
    for channel in playlist.iter_mut().flat_map(|group| &mut group.channels) {
        let Some(uuid) = resolve_item_uuid(channel) else {
            continue;
        };
        let Some(group_uuid) = visible_groups.get(&uuid) else {
            continue;
        };
        if channel.header.chno != 0 && group_chnos.get(group_uuid) == Some(&channel.header.chno) {
            channel.header.chno = 0;
        }
    }
}

pub(super) fn process_target_failover_groups(
    config: &tuliprox_core::model::AppConfig,
    target: &ConfigTarget,
    playlist: &mut Vec<PlaylistGroup>,
    step: &mut StepMeasure,
    errors: &mut Vec<TuliproxError>,
) -> FailoverGroupBatch {
    let Some(target_cfg) = target.execution_plan.failover_groups.as_ref() else {
        return FailoverGroupBatch::default();
    };
    let cg_cfg = config.config.load().failover_groups.for_target(target_cfg);
    // One snapshot for error and section, so the meta never mixes two failover generations.
    let failover = config.failover.load();
    if let Some(error) = failover.error.as_deref() {
        errors.push(TuliproxError::FailoverGroup(format!(
            "Failover overrides are not applied to target '{}': {error}",
            target.name
        )));
    }
    let overrides = failover.sections.get(target.name.as_str());
    step.broadcast("Processing failover groups for '{}' playlist", &target.name);
    let mut batch = crate::processor::failover_group::group_playlist(
        &cg_cfg,
        overrides.map(|entry| &entry.overrides),
        &target.name,
        playlist,
    );
    batch.meta = FailoverGroupMeta {
        overrides_etag: overrides.map(|entry| Arc::clone(&entry.etag)),
        overrides_error: failover.error.clone(),
        applied_overrides: overrides.map(|entry| entry.overrides.clone()),
        // A publication shows the current representatives, so nothing is stale after it.
        display_stale_groups: Vec::new(),
    };
    step.tick("failover grouping");
    log_memory_snapshot(format!("target '{}' after_failover_grouping", target.name).as_str());
    batch
}

/// The sorted track ids of the local audio items in a final playlist.
/// The path rides in the item url as `file://<path>`; the id is the one
/// the music index assigns to that path. Mapping and output plugins may
/// rewrite `url`, so the path comes from `input_url`, which is frozen
/// before those stages and has no mapping field. Items without a frozen
/// input url fall back to `url`.
pub(crate) fn collect_music_track_ids(playlist: &[PlaylistGroup]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for group in playlist {
        for item in &group.channels {
            if item.header.item_type != PlaylistItemType::LocalAudio {
                continue;
            }
            let source_url = if item.header.input_url.is_empty() { &item.header.url } else { &item.header.input_url };
            let Some(path) = source_url.strip_prefix("file://") else {
                continue;
            };
            if path.is_empty() {
                continue;
            }
            ids.push(tuliprox_library::library::track_id(path).to_string());
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// Nothing is published: keep the previous metrics and CSV, only record the run.
async fn record_unchanged_target_analytics(
    config: &tuliprox_core::model::Config,
    target_name: &str,
    analytics_input: &TargetAnalyticsInput,
) {
    let (empty_analytics, empty_csv, empty_catchup_csv, empty_loss_csv) =
        compute_target_analytics(&config.storage_dir, analytics_input, &[], &[], &[], None);
    persist_target_analytics(
        config,
        target_name,
        empty_analytics,
        &empty_csv,
        &empty_catchup_csv,
        &empty_loss_csv,
        TargetAnalyticsOutcome::Unchanged,
    )
    .await;
}

pub(super) async fn finalize_prepared_target_with_tmdb<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: Arc<PlaylistProcessingContext<E, M, P>>,
    prepared: PreparedTarget,
    tmdb_client: Option<&reqwest::Client>,
) -> FinalizeOutcome {
    let mut report = PluginRunReport::default();
    let (result, errors) = finalize_target_views(ctx, prepared, tmdb_client, &mut report).await;
    (result, errors, report)
}

/// Channels with catch-up that disappear into their groups. A channel in several groups counts once.
pub(super) fn merged_catchup_members(groups: &[tuliprox_repository::PendingFailoverGroup]) -> usize {
    let mut members = HashSet::new();
    let mut published = 0;
    for group in groups {
        // Not the uuid: from the second group on a member has an alias of it.
        let mut carrying = group
            .members
            .iter()
            .filter(|item| live_item_has_catchup(item))
            .map(|item| (&item.header.input_name, &item.header.id, &item.header.url))
            .peekable();
        published += usize::from(carrying.peek().is_some());
        members.extend(carrying);
    }
    members.len().saturating_sub(published)
}

/// Whether a successful run counts as a new publication. STRM and plugin outputs do not report what they wrote, so a
/// target with one of them always counts. A music target counts when it has no lineup of its own: next to a kept lineup
/// the analytics still describe that lineup.
pub(super) fn publishes(target: &ConfigTarget, lineup_written: bool) -> bool {
    let has = |kinds: &[TargetType]| kinds.iter().any(|kind| target.has_output(*kind));
    lineup_written
        || has(&[TargetType::Strm, TargetType::Plugin])
        || (has(&[TargetType::Subsonic]) && !has(&[TargetType::M3u, TargetType::Xtream]))
}

#[allow(clippy::too_many_lines)]
async fn finalize_target_views<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: Arc<PlaylistProcessingContext<E, M, P>>,
    mut prepared: PreparedTarget,
    tmdb_client: Option<&reqwest::Client>,
    report: &mut PluginRunReport,
) -> (Result<(), Vec<TuliproxError>>, Vec<TuliproxError>) {
    let config = ctx.config.config.load_full();
    let target = &prepared.target;
    let channel_order = prepared.channel_order;
    let mut new_playlist = prepared.playlist;
    let mut new_epg = prepared.epg;
    let hidden_eligible_items = prepared.hidden_eligible_items;
    let mut errors = Vec::new();
    let broadcast_step = create_broadcast_callback(&ctx.events, &ctx.run_id, ctx.execution_order);
    let mut step = StepMeasure::new(&target.name, broadcast_step);

    let pending_failover_groups =
        process_target_failover_groups(&ctx.config, target, &mut new_playlist, &mut step, &mut errors);
    // Members folded into their group channel are a merge, not a loss.
    if prepared.catchup_loss.is_active() {
        let merged_catchup_members = merged_catchup_members(&pending_failover_groups.groups);
        prepared.catchup_loss.record_failover_merge(merged_catchup_members);
    }
    let adopt_guide_ids = target.options.as_ref().is_none_or(ConfigTargetOptions::adopt_guide_epg_id_case);
    let mut fixed_epg_ids = {
        let mut locked = prepared.overrides.target_locked();
        lock_group_representatives(&pending_failover_groups.groups, &mut locked);
        locked.iter().filter_map(|(id, ov)| (!ov.epg_channel_id.is_keep()).then_some(*id)).collect::<HashSet<_>>()
    };

    if let Some(favourites) = target.favourites.as_deref() {
        step.broadcast("Processing favourites for '{}' playlist", &target.name);
        copy_favourites(&mut new_playlist, favourites, |source, alias| {
            if has_fixed_epg_id(source, &fixed_epg_ids) {
                fixed_epg_ids.insert(alias);
            }
            prepared.catchup_loss.note_copy(alias);
        });
        log_memory_snapshot(format!("target '{}' after_favourites", target.name).as_str());
    }

    let library_empty = prepared.library_empty.for_filtered_playlist(&new_playlist);
    if !ctx.replace_target_contents
        && new_playlist.is_empty()
        && prepared.accepted_empty_clusters.is_empty()
        && !prepared.intentional_empty
        && !library_empty.replaces_empty_target()
    {
        step.stop("");
        log_empty_playlist(&ctx.config, &target.name).await;
        record_unchanged_target_analytics(&config, &target.name, &prepared.analytics_input).await;
        return (Ok(()), errors);
    }

    let group_uuids: HashSet<UUIDType> = pending_failover_groups.groups.iter().map(|p| p.group_uuid).collect();
    let eligible_catalog = match prepare_eligible_catalog(
        &ctx.plugins,
        target,
        new_playlist,
        &group_uuids,
        &mut step,
        report,
        Some(&mut prepared.catchup_loss),
    )
    .await
    {
        Ok(catalog) => catalog,
        Err(abort) => {
            step.stop("");
            return (Err(vec![TuliproxError::Plugin(abort.to_string())]), errors);
        }
    };
    let mut views = prepare_target_playlist_views(&ctx.client, tmdb_client, target, eligible_catalog).await;
    views.failover_groups = pending_failover_groups;
    if ctx.replace_target_contents {
        if !errors.is_empty() {
            return (Err(errors), Vec::new());
        }
        if let Some(reason) = views.curation_failure {
            return (Err(vec![TuliproxError::RepositoryPlaylist(reason.to_string())]), errors);
        }
    }

    if !ctx.replace_target_contents
        && views.base.is_empty()
        && views.xtream.is_none()
        && views.publication_plan == PlaylistPublicationPlan::Ordinary
        && prepared.accepted_empty_clusters.is_empty()
        && !prepared.intentional_empty
        && !library_empty.replaces_empty_target()
    {
        step.stop("");
        log_empty_playlist(&ctx.config, &target.name).await;
        record_unchanged_target_analytics(&config, &target.name, &prepared.analytics_input).await;
        return (Ok(()), errors);
    }

    let locked_map = prepared.overrides.target_locked.lock().clone();
    let locked = if locked_map.is_empty() { None } else { Some(&locked_map) };
    if let Some(locked) = locked {
        reapply_to_groups(&mut views.base, locked);
        if let Some(ref mut xtream) = views.xtream {
            reapply_to_groups(xtream, locked);
        }
    }
    if views.publication_plan != PlaylistPublicationPlan::Ordinary {
        step.tick("target curation");
        log_memory_snapshot(format!("target '{}' after_curation", target.name).as_str());
    }

    // Plugin channel numbers are computed on the first view and reused on the second.
    let mut chnos = PluginChnos::default();
    let finalized = finalize_playlist_view(
        &ctx.plugins,
        target,
        views.base,
        &mut step,
        PlaylistViewKind::Base,
        &mut chnos,
        report,
        locked,
        channel_order.as_deref(),
        &views.failover_groups.groups,
    )
    .await;
    let mut finalized_base = match finalized {
        Ok(playlist) => playlist,
        Err(abort) => {
            step.stop("");
            return (Err(vec![TuliproxError::Plugin(abort.to_string())]), errors);
        }
    };
    let mut finalized_xtream = match views.xtream {
        Some(playlist) => {
            match finalize_playlist_view(
                &ctx.plugins,
                target,
                playlist,
                &mut step,
                PlaylistViewKind::Xtream,
                &mut chnos,
                report,
                locked,
                channel_order.as_deref(),
                &views.failover_groups.groups,
            )
            .await
            {
                Ok(playlist) => Some(playlist),
                Err(abort) => {
                    step.stop("");
                    return (Err(vec![TuliproxError::Plugin(abort.to_string())]), errors);
                }
            }
        }
        None => None,
    };
    if ctx.replace_target_contents && report.hooks.iter().any(|hook| hook.errors > 0) {
        return (Err(vec![TuliproxError::Plugin("A target finalization plugin failed".to_string())]), errors);
    }
    // Judge hidden candidates at their finalized channel numbers,
    // not the raw numbers they kept when the partition took them
    // out of the pipeline.
    let (persist_admitted_hidden_owned, persist_admitted_xtream_owned) = admitted_hidden_per_view(
        &hidden_eligible_items,
        &finalized_base,
        finalized_xtream.as_deref(),
        target.filter.persist.as_ref(),
        chnos.as_ref(),
        locked,
    );
    let watch_is_xtream = finalized_xtream.is_some();
    apply_persist_filter_with_loss_tracker(
        target,
        &mut finalized_base,
        (!watch_is_xtream).then_some(&mut prepared.catchup_loss),
    );
    if let Some(xtream) = &mut finalized_xtream {
        apply_persist_filter_with_loss_tracker(target, xtream, watch_is_xtream.then_some(&mut prepared.catchup_loss));
    }
    drop(locked_map);
    let persist_admitted_hidden: Vec<&PlaylistItem> = persist_admitted_hidden_owned.iter().collect();
    let persist_admitted_xtream: Option<Vec<&PlaylistItem>> =
        persist_admitted_xtream_owned.as_ref().map(|items| items.iter().collect());
    retain_epg_referenced_by_groups(&finalized_base, &mut new_epg);
    let mut generated_epg = prepared.generated_epg;
    retain_generated_epg_referenced_by_groups(&finalized_base, &mut generated_epg);

    let watch_playlist = target_watch_view(&finalized_base, finalized_xtream.as_deref());
    let output_specs: Vec<CatchupOutputSpec> = target
        .output
        .iter()
        .map(|output| CatchupOutputSpec { output: TargetType::from(output), filter: output.filter().cloned() })
        .collect();
    let loss_data = CatchupLossData { summary: prepared.catchup_loss.summary(), outputs: output_specs };
    let (analytics_dto, unmapped_csv, catchup_without_epg_csv, catchup_loss_csv) =
        compute_target_analytics_with_generated(
            &config.storage_dir,
            &prepared.analytics_input,
            &finalized_base,
            watch_playlist,
            &new_epg,
            Some((&generated_epg, &prepared.generated_epg_origins)),
            Some(&loss_data),
        );

    // Merging a guide takes seconds and may write temp files, so it stays off the async threads.
    let guide_target = target.clone();
    let on_disk = config.disk_based_processing;
    let merged = tokio::task::spawn_blocking(move || merge_target_epg(&guide_target, new_epg, on_disk))
        .await
        .unwrap_or_else(|err| Err(TuliproxError::RepositoryXtream(format!("EPG merge task failed: {err}"))));
    // Errors are pushed to `errors` rather than `?` because the function returns
    // `(Result, Vec<TuliproxError>)`, not `Result` directly. A failed merge skips the
    // persist step entirely: continuing with `merged_epg = None` would overwrite the
    // existing on-disk EPG with nothing and discard the previously persisted artifact
    // on a transient error.
    let merged_epg = match merged {
        Ok(epg) => attach_generated_epg(epg, generated_epg),
        Err(err) => {
            let result_error = TuliproxError::new(err.kind(), err.message());
            errors.push(err);
            persist_target_analytics(
                &config,
                &target.name,
                analytics_dto,
                &unmapped_csv,
                &catchup_without_epg_csv,
                &catchup_loss_csv,
                TargetAnalyticsOutcome::Failed,
            )
            .await;
            step.stop("EPG merge failed; skipping persist to preserve existing EPG");
            log_memory_snapshot(format!("target '{}' after_persist", target.name).as_str());
            return (Err(vec![result_error]), errors);
        }
    };
    if let Some(guide) = merged_epg.as_ref().filter(|_| adopt_guide_ids) {
        adopt_published_guide_ids(guide, &mut finalized_base, finalized_xtream.as_deref_mut(), &fixed_epg_ids);
    }
    let library_empty = library_empty.for_filtered_playlist(&finalized_base);
    let stage_plugins =
        |playlist: &[PlaylistGroup], target_dir: &std::path::Path| -> futures::future::BoxFuture<'_, _> {
            Box::pin(super::plugin_output::stage_replacement_outputs(
                ctx.plugins.clone(),
                target.clone(),
                playlist.to_vec(),
                target_dir.to_path_buf(),
            ))
        };
    // Only hidden candidates the persist filter would admit can
    // authorize an empty write: a candidate the persist filter
    // rejects could never have been published, so its hide proves
    // nothing about emptiness at the publication boundary. The
    // prepare-time flag below stays a reason to reach this point,
    // not permission to publish empty.
    // A filtered output whose only admitted items were hidden away
    // publishes empty even though the target itself is not empty:
    // the hide, not a broken refresh, emptied exactly this output.
    // Test membership by reference: filtering only to ask
    // whether a survivor exists cloned every surviving item of
    // every output on every publish.
    let hidden_emptied_outputs: Vec<bool> = if persist_admitted_hidden.is_empty()
        && persist_admitted_xtream.as_ref().is_none_or(Vec::is_empty)
    {
        vec![false; target.output.len()]
    } else {
        target
            .output
            .iter()
            .map(|output| {
                let Some(filter) = output.filter() else { return false };
                let source: &[PlaylistGroup] = if matches!(output, tuliprox_core::model::TargetOutput::Xtream(_)) {
                    finalized_xtream.as_deref().unwrap_or(&finalized_base)
                } else {
                    &finalized_base
                };
                let filtered_has_items = source
                    .iter()
                    .flat_map(|group| &group.channels)
                    .any(|item| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }));
                if filtered_has_items {
                    return false;
                }
                let admitted_hidden: &[&PlaylistItem] =
                    if matches!(output, tuliprox_core::model::TargetOutput::Xtream(_)) {
                        persist_admitted_xtream.as_deref().unwrap_or(&persist_admitted_hidden)
                    } else {
                        &persist_admitted_hidden
                    };
                admitted_hidden.iter().any(|item| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }))
            })
            .collect()
    };
    // Per-output cluster authority for Xtream: a cluster the output
    // filter admits no surviving item of, whose last admitted item a
    // hide removed, may publish empty for this output alone.
    let hidden_emptied_output_clusters: Vec<ClusterFlags> =
        if persist_admitted_hidden.is_empty() && persist_admitted_xtream.as_ref().is_none_or(Vec::is_empty) {
            vec![ClusterFlags::empty(); target.output.len()]
        } else {
            target
                .output
                .iter()
                .map(|output| {
                    if !matches!(output, tuliprox_core::model::TargetOutput::Xtream(_)) {
                        return ClusterFlags::empty();
                    }
                    let source: &[PlaylistGroup] = finalized_xtream.as_deref().unwrap_or(&finalized_base);
                    // Surviving clusters by reference, for the same
                    // reason as the membership test above.
                    let mut surviving_clusters = ClusterFlags::empty();
                    for group in source {
                        let cluster = match group.xtream_cluster {
                            XtreamCluster::Live => ClusterFlags::Live,
                            XtreamCluster::Video => ClusterFlags::Vod,
                            XtreamCluster::Series => ClusterFlags::Series,
                        };
                        let survives = group.channels.iter().any(|item| {
                            output
                                .filter()
                                .is_none_or(|filter| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }))
                        });
                        if survives {
                            surviving_clusters.insert(cluster);
                        }
                    }
                    let mut emptied = ClusterFlags::empty();
                    let admitted_hidden: &[&PlaylistItem] =
                        persist_admitted_xtream.as_deref().unwrap_or(&persist_admitted_hidden);
                    for item in admitted_hidden.iter().copied() {
                        let passes = output
                            .filter()
                            .is_none_or(|filter| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }));
                        if passes {
                            emptied.insert(match item.header.xtream_cluster {
                                XtreamCluster::Live => ClusterFlags::Live,
                                XtreamCluster::Video => ClusterFlags::Vod,
                                XtreamCluster::Series => ClusterFlags::Series,
                            });
                        }
                    }
                    emptied.remove(surviving_clusters);
                    emptied
                })
                .collect()
        };
    // The persist filter runs during finalization, after the
    // prepare-time empty decision. A hide whose last
    // persist-admitted item is gone authorizes the empty result
    // even when a persist-rejected sibling survived the pipeline.
    let finalized_empty = !finalized_base.iter().any(|group| !group.channels.is_empty())
        && finalized_xtream.as_deref().is_none_or(|xtream| !xtream.iter().any(|group| !group.channels.is_empty()));
    let intentional_empty = (prepared.intentional_empty
        && (target.filter.persist.is_none() || !persist_admitted_hidden.is_empty()))
        || (finalized_empty && target.filter.persist.is_some() && !persist_admitted_hidden.is_empty());
    let lineup_written = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let options = TargetPlaylistPersistOptions {
        // Empty-publication authority for hidden items is
        // per-output (hidden_emptied_outputs /
        // hidden_emptied_output_clusters above): a hide in one
        // output must not clear another output that never admitted
        // the hidden item.
        accepted_empty_clusters: prepared.accepted_empty_clusters,
        replace_target_contents: ctx.replace_target_contents,
        replacement_deadline: ctx.publication_deadline.clone().filter(|_| ctx.replace_target_contents),
        library_empty,
        intentional_empty,
        hidden_emptied_outputs,
        hidden_emptied_output_clusters,
        publication_plan: views.publication_plan,
        // The music catalog publishes inside the protected publication
        // below, never after it: cancellation cannot publish the
        // outputs without it, and a failed publication keeps the old one.
        music_track_ids: Some(collect_music_track_ids(&finalized_base)),
        lineup_written: Arc::clone(&lineup_written),
    };
    let result = if let Some(deadline) = ctx.publication_deadline.as_ref().filter(|_| !ctx.replace_target_contents) {
        let (plugins, app_config, plugin_target) = (ctx.plugins.clone(), ctx.config.clone(), target.clone());
        let (published_views, result) = persist_ordinary_playlist_views(
            &ctx.config,
            (finalized_base, finalized_xtream),
            merged_epg,
            target,
            ctx.playlist_state.as_ref(),
            options,
            views.failover_groups,
            deadline,
            move |playlist, result| async move {
                let result = super::plugin_output::persist_plugin_outputs(
                    &plugins,
                    &app_config,
                    &plugin_target,
                    &playlist,
                    result,
                )
                .await;
                (playlist, result)
            },
        )
        .await;
        (finalized_base, finalized_xtream) = published_views;
        result
    } else {
        let result = persist_playlist_views_with_outputs(
            &ctx.config,
            &mut finalized_base,
            finalized_xtream.as_deref_mut(),
            merged_epg.as_ref(),
            target,
            ctx.playlist_state.as_ref(),
            options,
            &mut views.failover_groups,
            Some(&stage_plugins),
        )
        .await;
        if ctx.replace_target_contents {
            result
        } else {
            super::plugin_output::persist_plugin_outputs(&ctx.plugins, &ctx.config, target, &finalized_base, result)
                .await
        }
    };
    let published =
        ctx.replace_target_contents || publishes(target, lineup_written.load(std::sync::atomic::Ordering::Relaxed));
    let outcome = match result {
        Ok(()) if published => TargetAnalyticsOutcome::Published,
        Ok(()) => TargetAnalyticsOutcome::Unchanged,
        Err(_) => TargetAnalyticsOutcome::Failed,
    };
    persist_target_analytics(
        &config,
        &target.name,
        analytics_dto,
        &unmapped_csv,
        &catchup_without_epg_csv,
        &catchup_loss_csv,
        outcome,
    )
    .await;
    let watch_playlist = target_watch_view(&finalized_base, finalized_xtream.as_deref());
    if result.is_ok() && process_watch(&ctx.config, &ctx.events, target, watch_playlist).await {
        step.tick("group watches");
        log_memory_snapshot(format!("target '{}' after_group_watches", target.name).as_str());
    }
    step.stop("Persisting playlists");
    log_memory_snapshot(format!("target '{}' after_persist", target.name).as_str());
    (result, errors)
}

pub(crate) async fn playlist_resolve<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    errors: &mut Vec<TuliproxError>,
    pipe: &ProcessingPipe,
    provider_fpl: &mut FetchedPlaylist<'_>,
    processed_fpl: &mut FetchedPlaylist<'_>,
) -> PluginRunReport {
    // Resolve and probe talk to the provider; an input in maintenance keeps what it has.
    if ctx.is_input_in_maintenance(&processed_fpl.input.name) {
        return PluginRunReport::default();
    }
    let series_report = playlist_resolve_series(ctx, target, errors, pipe, provider_fpl, processed_fpl).await;
    playlist_resolve_vod(ctx, target, errors, provider_fpl, processed_fpl).await;
    playlist_probe(ctx, target, processed_fpl).await;
    series_report
}

pub(crate) fn is_probe_supported_item_type(item_type: PlaylistItemType) -> bool {
    matches!(
        item_type,
        PlaylistItemType::Live // we skip other live streams because hls and dash have multiple resolutions
                | PlaylistItemType::Video
                | PlaylistItemType::LocalVideo
                | PlaylistItemType::LocalAudio
                | PlaylistItemType::Series
                | PlaylistItemType::LocalSeries
    )
}

pub(crate) fn has_probe_details(item: &PlaylistItem) -> bool {
    match item.header.additional_properties.as_ref() {
        // A music track has no video stream to probe for; its audio
        // details from the catalog tags are the finished probe result.
        Some(StreamProperties::Video(v)) if item.header.item_type.is_audio() => {
            v.details.as_ref().is_some_and(|d| d.audio.is_some())
        }
        Some(StreamProperties::Video(v)) => v.details.as_ref().is_some_and(|d| d.video.is_some() && d.audio.is_some()),
        Some(StreamProperties::Live(l)) => l.video.is_some() && l.audio.is_some() && l.bitrate > 0,
        Some(StreamProperties::Episode(e)) => e.video.is_some() && e.audio.is_some(),
        Some(StreamProperties::Series(_)) | None => false,
    }
}

pub(crate) fn get_live_probe_interval_settings(
    target: &ConfigTarget,
    input_type: InputType,
    input_options: Option<&ConfigInputOptions>,
) -> Option<(u16, u64)> {
    if !(input_type.is_xtream() || input_type.is_m3u() || input_type.is_stalker()) {
        return None;
    }
    target.get_xtream_output().map(|_| {
        let (probe_delay, input_probe_live_interval_hours) = input_options
            .map_or((default_probe_delay_secs(), default_probe_live_interval()), |options| {
                (options.probe_delay, options.probe_live_interval_hours)
            });
        (probe_delay, u64::from(input_probe_live_interval_hours) * 3600)
    })
}

pub(crate) fn needs_live_probe(item: &PlaylistItem, cutoff_ts: i64) -> bool {
    match item.header.additional_properties.as_ref() {
        Some(StreamProperties::Live(props)) => {
            props.bitrate == 0 || props.last_probed_timestamp.is_none_or(|last_ts| last_ts < cutoff_ts)
        }
        _ => true,
    }
}

pub(crate) fn provider_id_from_item(item: &PlaylistItem) -> Option<ProviderIdType> {
    if let Ok(id) = item.header.id.parse::<u32>() {
        if id == 0 {
            return None;
        }
        return Some(ProviderIdType::Id(id));
    }

    let raw = item.header.id.trim();
    if raw.is_empty() {
        None
    } else {
        Some(ProviderIdType::from(raw))
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn playlist_probe<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    fpl: &mut FetchedPlaylist<'_>,
) {
    let Some(mgr) = ctx.metadata_manager.as_ref() else {
        return;
    };
    let Some(opts) = fpl.input.options.as_ref() else {
        return;
    };
    let probe_live_enabled = opts.has_flag(ConfigInputFlags::ProbeLive);
    let probe_vod_enabled = opts.has_flag(ConfigInputFlags::ProbeVod);
    let probe_series_enabled = opts.has_flag(ConfigInputFlags::ProbeSeries);

    if !(probe_live_enabled || probe_vod_enabled || probe_series_enabled) {
        return;
    }
    if !ctx.config.is_ffprobe_enabled().await {
        return;
    }

    let input_name = fpl.input.name.clone();
    // The first `should_skip_enqueue` for an input needs its persisted enqueue
    // state on disk; inputs where no item reaches that check must not pay for
    // the load, so it happens on first use rather than here.
    let mut enqueue_state_prepared = false;
    let effective_input_type = fpl.input.get_download_input_type();
    let xtream_probe_handled = effective_input_type.is_xtream() && target.get_xtream_output().is_some();
    let live_probe_settings = if probe_live_enabled {
        get_live_probe_interval_settings(target, effective_input_type, Some(opts)).map(|(delay, interval_secs)| {
            let interval_signed = i64::try_from(interval_secs).unwrap_or(i64::MAX);
            let cutoff_ts = chrono::Utc::now().timestamp().saturating_sub(interval_signed);
            (delay, interval_secs, cutoff_ts)
        })
    } else {
        None
    };

    let mut queued_probe_keys: HashSet<(Arc<str>, String)> = HashSet::new();
    let mut queued_live_keys: HashSet<ProviderIdType> = HashSet::new();
    let mut queued_live_count = 0usize;
    let mut queued_stream_count = 0usize;

    let probe_filter = fpl.input.options.as_ref().and_then(|o| o.probe_filter.as_ref());

    for item in fpl.items() {
        if !is_probe_supported_item_type(item.header.item_type) {
            continue;
        }
        match item.header.item_type {
            PlaylistItemType::Live => {
                if !probe_live_enabled {
                    continue;
                }
            }
            PlaylistItemType::Video | PlaylistItemType::LocalVideo | PlaylistItemType::LocalAudio => {
                if !probe_vod_enabled {
                    continue;
                }
            }
            PlaylistItemType::Series | PlaylistItemType::LocalSeries => {
                if !probe_series_enabled {
                    continue;
                }
            }
            _ => continue,
        }

        // If input has a probe filter and this item doesn't match, skip probing
        if let Some(p_filter) = probe_filter {
            let provider = ValueProvider { pli: &item, match_as_ascii: false };
            if !p_filter.filter(&provider) {
                continue;
            }
        }

        match item.header.item_type {
            PlaylistItemType::Live => {
                if let Some((probe_delay, interval_secs, cutoff_ts)) = live_probe_settings {
                    if needs_live_probe(&item, cutoff_ts) {
                        if let Some(provider_id) = provider_id_from_item(&item) {
                            if queued_live_keys.insert(provider_id.clone()) {
                                let task = UpdateTask::ProbeLive {
                                    id: provider_id.clone(),
                                    reason: ResolveReason::Probe.into(),
                                    delay: probe_delay,
                                    interval: interval_secs,
                                };
                                if !enqueue_state_prepared {
                                    mgr.prepare_enqueue_state(input_name.clone()).await;
                                    enqueue_state_prepared = true;
                                }
                                if mgr.should_skip_enqueue(&input_name, &task) {
                                    continue;
                                }
                                if log_enabled!(Level::Debug) {
                                    let last_probed = match item.header.additional_properties.as_ref() {
                                        Some(StreamProperties::Live(props)) => props.last_probed_timestamp,
                                        _ => None,
                                    };
                                    debug!(
                                        "[Task] Creating ProbeLive task for input {}: id={}, last_probed_ts={:?}, cutoff_ts={}, interval={}s, title=\"{}\"",
                                        input_name,
                                        provider_id,
                                        last_probed,
                                        cutoff_ts,
                                        interval_secs,
                                        item.header.title
                                    );
                                }
                                Arc::clone(mgr).queue_task_background(input_name.clone(), task);
                                queued_live_count += 1;
                            }
                        }
                    }
                    continue;
                }
                // If live probes are enabled but no live-specific settings are available, fall through to the
                // generic probe path to keep behaviour consistent with non-xtream outputs.
            }
            PlaylistItemType::Video | PlaylistItemType::LocalVideo | PlaylistItemType::LocalAudio => {
                // Xtream outputs handle VOD probe as part of the resolve pipeline (after resolve).
                if xtream_probe_handled {
                    continue;
                }
            }
            PlaylistItemType::Series | PlaylistItemType::LocalSeries => {
                // Xtream outputs handle Series probe as part of the resolve pipeline (after resolve).
                if xtream_probe_handled {
                    continue;
                }
            }
            _ => continue,
        }

        if has_probe_details(&item) {
            continue;
        }

        // For M3U, ID is a provider id; for the library inputs, ID is UUID.
        let unique_id = if matches!(effective_input_type, InputType::Library | InputType::MusicLibrary) {
            item.header.uuid.to_valid_uuid()
        } else {
            item.header.id.to_string()
        };
        let probe_scope =
            if item.header.input_name.is_empty() { input_name.clone() } else { item.header.input_name.clone() };

        if !queued_probe_keys.insert((probe_scope.clone(), unique_id.clone())) {
            continue;
        }

        let task = UpdateTask::ProbeStream {
            probe_scope: probe_scope.clone(),
            unique_id: unique_id.clone(),
            url: item.header.url.to_string(),
            item_type: item.header.item_type,
            reason: ResolveReason::MissingDetails.into(),
            delay: opts.probe_delay,
        };
        if !enqueue_state_prepared {
            mgr.prepare_enqueue_state(input_name.clone()).await;
            enqueue_state_prepared = true;
        }
        if mgr.should_skip_enqueue(&input_name, &task) {
            continue;
        }
        debug!(
            "[Task] Creating ProbeStream task for input {}: scope={}, unique_id={}, item_type={:?}, title=\"{}\"",
            input_name, probe_scope, unique_id, item.header.item_type, item.header.title
        );
        Arc::clone(mgr).queue_task_background(input_name.clone(), task);
        queued_stream_count += 1;
    }

    if queued_live_count > 0 || queued_stream_count > 0 {
        info!(
            "Queued probe tasks for input {input_name} (live_interval={queued_live_count}, generic={queued_stream_count})"
        );
    }
}

fn has_fixed_epg_id(item: &PlaylistItem, fixed: &HashSet<UUIDType>) -> bool {
    !fixed.is_empty()
        && (resolve_item_uuid(item).is_some_and(|id| fixed.contains(&id))
            || item.header.failover_group_uuid.is_some_and(|id| fixed.contains(&id)))
}

/// Reconcile the live references only after the cross-input merge has chosen the published ID.
/// An explicit target EPG edit (including one inherited by a copy) is not a guide assignment.
fn adopt_published_guide_ids(
    guide: &Epg,
    base: &mut [PlaylistGroup],
    xtream: Option<&mut [PlaylistGroup]>,
    fixed: &HashSet<UUIDType>,
) {
    let items = base.iter_mut().chain(xtream.into_iter().flatten()).flat_map(|group| &mut group.channels);
    crate::processor::epg::adopt_matching_guide_ids(
        items.filter(|item| !has_fixed_epg_id(item, fixed)),
        std::slice::from_ref(guide),
    );
}

pub fn process_favourites(playlist: &mut Vec<PlaylistGroup>, favourites_cfg: Option<&[ConfigFavourites]>) {
    if let Some(favourites) = favourites_cfg {
        copy_favourites(playlist, favourites, |_, _| {});
    }
}

fn copy_favourites(
    playlist: &mut Vec<PlaylistGroup>,
    favourites: &[ConfigFavourites],
    mut on_copy: impl FnMut(&PlaylistItem, UUIDType),
) {
    let mut fav_groups: IndexMap<CategoryKey, Vec<PlaylistItem>> = IndexMap::new();
    for pg in playlist.iter() {
        for pli in &pg.channels {
            // series episodes can't be included in favourites
            if pli.header.item_type == PlaylistItemType::Series || pli.header.item_type == PlaylistItemType::LocalSeries
            {
                continue;
            }
            for fav in favourites {
                if pli.header.xtream_cluster == fav.cluster && is_valid(pli, &fav.filter, fav.match_as_ascii) {
                    let mut channel = pli.clone();
                    channel.header.group.clone_from(&fav.group);
                    // Update UUID to be an alias of the original
                    channel.header.uuid = create_alias_uuid(&pli.header.uuid, &fav.group);
                    on_copy(pli, channel.header.uuid);
                    fav_groups.entry((fav.cluster, fav.group.clone())).or_default().push(channel);
                }
            }
        }
    }

    for ((xtream_cluster, title), channels) in fav_groups {
        playlist.push(PlaylistGroup { id: 0, title, channels, xtream_cluster });
    }
}

#[derive(Debug)]
pub(crate) struct TargetPlaylistViews {
    pub(crate) base: Vec<PlaylistGroup>,
    pub(crate) xtream: Option<Vec<PlaylistGroup>>,
    pub(crate) publication_plan: PlaylistPublicationPlan,
    curation_failure: Option<&'static str>,
    pub(crate) failover_groups: FailoverGroupBatch,
}

/// Builds the curated playlist views for base and Xtream outputs.
///
/// Note on curated Xtream categories: items copied into curated categories (or cloned
/// for the Xtream base catalog) are created after the pipeline re-apply stage and therefore
/// inherit any locked override values. Both `views.base` and `views.xtream` then pass through
/// subsequent finalization stages where locked overrides continue to be re-applied.
pub(crate) fn build_curated_playlist_views(
    playlist: Vec<PlaylistGroup>,
    evaluation: &CurationEvaluation,
    config: &CurationConfig,
    appearance_filter_configured: bool,
    has_xtream_output: bool,
) -> TargetPlaylistViews {
    let curated_catalog = config.catalog_selection.is_curated();
    let categories = has_xtream_output.then(|| project_curation_categories(evaluation, &playlist, config));
    let base = select_target_catalog(playlist, evaluation, curated_catalog);
    let xtream = categories.map(|mut categories| {
        let mut view = if config.include_xtream_base_categories { base.clone() } else { live_only(&base) };
        view.append(&mut categories);
        view
    });
    TargetPlaylistViews {
        base,
        xtream,
        publication_plan: PlaylistPublicationPlan::complete_curation_with_filter(
            curated_catalog,
            has_xtream_output && !config.include_xtream_base_categories,
            appearance_filter_configured,
        ),
        curation_failure: None,
        failover_groups: FailoverGroupBatch::default(),
    }
}

pub(crate) async fn prepare_target_playlist_views(
    client: &reqwest::Client,
    tmdb_client: Option<&reqwest::Client>,
    target: &ConfigTarget,
    playlist: Vec<PlaylistGroup>,
) -> TargetPlaylistViews {
    let Some(config) = target.effective_curation() else {
        return TargetPlaylistViews {
            base: playlist,
            xtream: None,
            publication_plan: PlaylistPublicationPlan::Ordinary,
            curation_failure: None,
            failover_groups: FailoverGroupBatch::default(),
        };
    };

    let outcome = evaluate_curation(client, tmdb_client, &playlist, &target.name, &config).await;
    curation_playlist_views(target, playlist, &config, outcome)
}

pub(super) fn curation_playlist_views(
    target: &ConfigTarget,
    playlist: Vec<PlaylistGroup>,
    config: &CurationConfig,
    outcome: CurationRunOutcome,
) -> TargetPlaylistViews {
    match outcome {
        CurationRunOutcome::NotConfigured => TargetPlaylistViews {
            base: playlist,
            xtream: None,
            publication_plan: PlaylistPublicationPlan::Ordinary,
            curation_failure: None,
            failover_groups: FailoverGroupBatch::default(),
        },
        CurationRunOutcome::Failed(failure) => {
            warn_curation_failure(&target.name, &failure);
            // Discovery is optional; unavailable selections must not suppress the source catalog or EPG.
            TargetPlaylistViews {
                base: playlist,
                xtream: None,
                publication_plan: PlaylistPublicationPlan::Ordinary,
                curation_failure: Some("Target curation did not complete"),
                failover_groups: FailoverGroupBatch::default(),
            }
        }
        CurationRunOutcome::Complete(evaluation) => {
            let views = build_curated_playlist_views(
                playlist,
                &evaluation,
                config,
                target.filter.persist.is_some(),
                target.get_xtream_output().is_some(),
            );
            info!(
                "Target '{}' curation completed with {} memberships and {} Xtream groups",
                target.name,
                evaluation.memberships.len(),
                views.xtream.as_deref().map_or(0, <[PlaylistGroup]>::len)
            );
            views
        }
    }
}
fn warn_curation_failure(target_name: &str, failure: &CurationFailure) {
    let mut complete = 0usize;
    let mut incomplete = 0usize;
    let mut unavailable = 0usize;
    for outcome in &failure.selector_outcomes {
        match outcome {
            SelectorOutcome::Complete { .. } => complete += 1,
            SelectorOutcome::Incomplete { .. } => incomplete += 1,
            SelectorOutcome::Unavailable { .. } => unavailable += 1,
        }
    }
    warn!(
        "Target '{target_name}' curation refresh failed (complete selectors: {complete}, incomplete: {incomplete}, unavailable: {unavailable}); continuing with the regular catalog"
    );
}

fn item_subject_uuid(item: &PlaylistItem) -> UUIDType {
    if item.header.uuid == UUIDType::default() {
        item.get_uuid()
    } else {
        item.header.uuid
    }
}

fn selected_series_parent_keys(playlist: &[PlaylistGroup], selected_subjects: &HashSet<UUIDType>) -> HashSet<Arc<str>> {
    let mut parent_keys = HashSet::new();
    for item in playlist.iter().flat_map(|group| &group.channels) {
        if !item.header.item_type.is_series_info() || !selected_subjects.contains(&item_subject_uuid(item)) {
            continue;
        }
        parent_keys.insert(item.get_uuid().intern());
        if item.header.uuid != UUIDType::default() {
            parent_keys.insert(item.header.uuid.intern());
        }
        if item.header.virtual_id.get() != 0 {
            parent_keys.insert(item.header.virtual_id.get().to_string().intern());
        }
        if item.header.item_type == PlaylistItemType::LocalSeriesInfo && !item.header.id.is_empty() {
            parent_keys.insert(Arc::clone(&item.header.id));
        }
    }
    parent_keys
}

pub(crate) fn select_target_catalog(
    mut playlist: Vec<PlaylistGroup>,
    evaluation: &CurationEvaluation,
    enabled: bool,
) -> Vec<PlaylistGroup> {
    if !enabled {
        return playlist;
    }

    let selected_subjects =
        evaluation.memberships.iter().map(|membership| membership.subject_uuid).collect::<HashSet<_>>();
    let selected_parent_keys = selected_series_parent_keys(&playlist, &selected_subjects);

    for group in &mut playlist {
        group.channels.retain(|item| {
            if item.header.xtream_cluster == XtreamCluster::Live {
                return true;
            }
            match item.header.item_type {
                PlaylistItemType::Video
                | PlaylistItemType::LocalVideo
                | PlaylistItemType::SeriesInfo
                | PlaylistItemType::LocalSeriesInfo => selected_subjects.contains(&item_subject_uuid(item)),
                // Curation selects movies and series; music tracks are
                // outside that selection and pass through untouched.
                PlaylistItemType::LocalAudio => true,
                PlaylistItemType::Series | PlaylistItemType::LocalSeries => {
                    selected_parent_keys.contains(&item.header.parent_code)
                }
                _ => false,
            }
        });
    }
    playlist.retain(|group| group.xtream_cluster == XtreamCluster::Live || !group.channels.is_empty());
    playlist
}

fn live_only(playlist: &[PlaylistGroup]) -> Vec<PlaylistGroup> {
    playlist
        .iter()
        .filter_map(|group| {
            let mut live_group = group.clone();
            live_group.channels.retain(|item| item.header.xtream_cluster == XtreamCluster::Live);
            (group.xtream_cluster == XtreamCluster::Live || !live_group.channels.is_empty()).then_some(live_group)
        })
        .collect()
}

pub(crate) fn target_watch_view<'playlist>(
    base: &'playlist [PlaylistGroup],
    xtream: Option<&'playlist [PlaylistGroup]>,
) -> &'playlist [PlaylistGroup] {
    xtream.unwrap_or(base)
}

pub(crate) async fn process_watch<E: EventSink>(
    app_config: &Arc<AppConfig>,
    events: &E,
    target: &ConfigTarget,
    new_playlist: &[PlaylistGroup],
) -> bool {
    let Some(watches) = &target.watch else {
        return false;
    };

    // Configured, but every pattern failed to compile. Silently doing
    // nothing here is what made a typo in `watch` indistinguishable from a
    // playlist that never changes.
    if watches.is_empty() {
        error!("target '{}' configured watch patterns but none of them compiled", target.name);
        events.emit(EventMessage::PlaylistWatchDisabled(WatchDisabled::new(
            target.name.clone(),
            WatchDisabledReason::InvalidPatterns,
        )));
        return false;
    }

    if default_as_default().eq_ignore_ascii_case(&target.name) {
        error!("can't watch a target with no unique name");
        events.emit(EventMessage::PlaylistWatchDisabled(WatchDisabled::new(
            target.name.clone(),
            WatchDisabledReason::UnnamedTarget,
        )));
        return false;
    }

    // One snapshot for the whole refresh rather than a config load per group.
    let config = app_config.config.load_full();
    let storage_dir = config.storage_dir.as_str();

    // Before the per-group fan-out: this is about which groups exist, not
    // what is inside the ones the patterns name, so it must see every group
    // rather than only the watched ones.
    let group_changes = diff_target_groups(storage_dir, events, &target.name, new_playlist, watches).await;

    // Only `channels` entries are matched against the current groups: they
    // pick the groups to diff, and they are the only ones the unmatched
    // warning reports on (`ConfigWatch::reports_unmatched`). Once a group is
    // watched, an entry that already matched elsewhere needs no regex run.
    let mut matched = vec![false; watches.len()];
    let mut group_watches = Vec::new();
    for group in new_playlist {
        let mut watch_channels = false;
        for (index, watch) in watches.iter().enumerate() {
            if !watch.contexts.contains(WatchContext::Channels) || (watch_channels && matched[index]) {
                continue;
            }
            if watch.pattern.is_match(&group.title) {
                matched[index] = true;
                watch_channels = true;
            }
        }
        if watch_channels {
            // Futures built up front: a lazy `map` closure over borrowed state
            // trips the higher-ranked `Send` check of the spawned pipeline task.
            group_watches.push(process_group_watch(storage_dir, events, &target.name, group));
        }
    }

    // A channel pattern that matches nothing looks exactly like a group that
    // has not changed, so a typo must surface. Entries waiting for a group to
    // appear, and removal-only entries, match nothing by design.
    // `EventKindMask::from_wire_names` reports unmatched names for the same reason.
    let unmatched: Vec<String> = watches
        .iter()
        .zip(&matched)
        .filter(|(watch, matched)| !**matched && watch.reports_unmatched())
        .map(|(watch, _)| watch.pattern.as_str().to_string())
        .collect();
    if !unmatched.is_empty() {
        warn!("target '{}' has {} watch pattern(s) matching no group", target.name, unmatched.len());
        events.emit(EventMessage::PlaylistWatchUnmatched(WatchUnmatched::new(
            target.name.clone(),
            unmatched,
            new_playlist.len(),
        )));
    }

    let channel_diffs: Vec<_> =
        futures::stream::iter(group_watches).buffer_unordered(16).filter_map(futures::future::ready).collect().await;

    if let Some(changes) = assemble_watch_changes(&target.name, group_changes, channel_diffs) {
        events.emit(EventMessage::PlaylistWatchChanged(changes));
    }

    true
}

#[cfg(test)]
pub(crate) async fn run_finalize_until_persist(
    target: &ConfigTarget,
    playlist: Vec<PlaylistGroup>,
) -> (Vec<PlaylistGroup>, Vec<tuliprox_repository::PendingFailoverGroup>) {
    run_finalize_until_persist_with_locked(target, playlist, HashMap::new()).await
}

#[cfg(test)]
pub(crate) async fn run_finalize_until_persist_with_locked(
    target: &ConfigTarget,
    mut playlist: Vec<PlaylistGroup>,
    mut locked: HashMap<UUIDType, Arc<ItemOverride>>,
) -> (Vec<PlaylistGroup>, Vec<tuliprox_repository::PendingFailoverGroup>) {
    let mut step = StepMeasure::new("test", |_, _| {});
    let pending = if let Some(target_cfg) = target.execution_plan.failover_groups.as_ref() {
        let cg_cfg = shared::model::FailoverGroupsConfig::default().for_target(target_cfg);
        crate::processor::failover_group::group_playlist(&cg_cfg, None, &target.name, &mut playlist).groups
    } else {
        Vec::new()
    };
    lock_group_representatives(&pending, &mut locked);
    if target.favourites.is_some() {
        process_favourites(&mut playlist, target.favourites.as_deref());
    }
    let group_uuids: HashSet<UUIDType> = pending.iter().map(|p| p.group_uuid).collect();
    let mut report = PluginRunReport::default();
    let eligible = prepare_eligible_catalog(&NoPlugins, target, playlist, &group_uuids, &mut step, &mut report, None)
        .await
        .expect("no plugin to abort");
    let mut finalized = finalize_playlist_view(
        &NoPlugins,
        target,
        eligible,
        &mut step,
        PlaylistViewKind::Base,
        &mut PluginChnos::default(),
        &mut report,
        Some(&locked),
        None,
        &pending,
    )
    .await
    .expect("no plugin to abort");
    apply_persist_filter(target, &mut finalized);
    (finalized, pending)
}

/// One binding's reconciled contribution, grouped by the input that owns each item.
struct ManagedContribution {
    stage: shared::model::ManagedChannelStage,
    items: HashMap<Arc<str>, Vec<PlaylistItem>>,
    programmes: Vec<shared::model::EpgProgramme>,
    guide_channels: Vec<shared::model::PluginEpgChannel>,
}

/// Reconcile each binding once for the entire target, then preserve its per-input playback origin.
///
/// A binding's guide channels belong to the input that receives managed data: one of its own item
/// inputs, else an input another binding feeds (EPG-only managed data counts), else the first input.
pub(crate) async fn reconcile_target_managed<P: PluginHost>(
    plugins: &P,
    target: &ConfigTarget,
    inputs: &[&tuliprox_core::model::ConfigInput],
    bouquet_filter: Option<&tuliprox_core::model::TargetBouquetFilter>,
    report: &mut PluginRunReport,
) -> Result<HashMap<Arc<str>, ManagedStageItems>, PluginAbort> {
    if target.managed_channels.is_empty() {
        return Ok(HashMap::new());
    }
    let allowed_inputs: Vec<String> = inputs
        .iter()
        .filter(|input| !super::ingest::collect_effective_skip_clusters(input).contains(&XtreamCluster::Live))
        .map(|input| input.name.to_string())
        .collect();
    let mut contributions = Vec::with_capacity(target.managed_channels.len());
    for binding in &target.managed_channels {
        let request = shared::model::ManagedChannelRequest {
            destination: shared::model::ManagedDestination::Target,
            name: &target.name,
            stage: Some(binding.stage),
            inputs: &allowed_inputs,
        };
        let contribution = plugins.managed_channels(binding.plugin.id(), &request, report).await?;
        let mut binding_items: HashMap<Arc<str>, Vec<PlaylistItem>> = HashMap::new();
        for mut item in contribution.items {
            if !allowed_inputs.iter().any(|input| input.as_str() == &*item.header.input_name) {
                return Err(PluginAbort {
                    plugin: binding.plugin.id().intern(),
                    hook: PluginHook::ManagedChannels,
                    reason: "managed channel source input is not available to this target".to_string(),
                });
            }
            if bouquet_filter.as_ref().is_some_and(|filter| !filter.allows_item(&item.header)) {
                continue;
            }
            item.header.source_ordinal = u32::MAX;
            binding_items.entry(Arc::clone(&item.header.input_name)).or_default().push(item);
        }
        contributions.push(ManagedContribution {
            stage: binding.stage,
            items: binding_items,
            programmes: contribution.programmes,
            guide_channels: contribution.guide_channels,
        });
    }

    // Every input that receives managed items, from any binding: the guide owner must not depend on
    // the order the bindings are listed in.
    let item_inputs: HashSet<Arc<str>> =
        contributions.iter().flat_map(|contribution| contribution.items.keys().cloned()).collect();

    let mut managed: HashMap<Arc<str>, ManagedStageItems> = HashMap::new();
    for contribution in &mut contributions {
        if contribution.programmes.is_empty() {
            continue;
        }
        let programmes = std::mem::take(&mut contribution.programmes);
        // Items enter the stages after this pass, so `managed` holds EPG-only data here; an input that
        // carries any managed data accepts the guide, items from later bindings included.
        let guide_owner_input = inputs
            .iter()
            .find(|input| contribution.items.contains_key(&input.name))
            .or_else(|| {
                inputs.iter().find(|input| {
                    item_inputs.contains(input.name.as_ref())
                        || managed.get(&input.name).is_some_and(|stages| !stages.is_empty() || !stages.epg.is_empty())
                })
            })
            .or_else(|| inputs.first())
            .map(|input| &input.name);

        let mut item_refs: Vec<Vec<&PlaylistItem>> = Vec::with_capacity(inputs.len());
        let mut guide_sets: Vec<&[shared::model::PluginEpgChannel]> = Vec::with_capacity(inputs.len());
        let mut owners: Vec<&Arc<str>> = Vec::with_capacity(inputs.len());
        for input in inputs {
            let slice_items = contribution.items.get(&input.name).map_or(&[][..], Vec::as_slice);
            let slice_guides =
                if guide_owner_input == Some(&input.name) { contribution.guide_channels.as_slice() } else { &[] };
            if slice_items.is_empty() && slice_guides.is_empty() {
                continue;
            }
            owners.push(&input.name);
            item_refs.push(slice_items.iter().collect());
            guide_sets.push(slice_guides);
        }
        let slices: Vec<crate::processor::epg::ManagedEpgSlice<'_>> = item_refs
            .iter()
            .zip(guide_sets)
            .map(|(items, guide_channels)| crate::processor::epg::ManagedEpgSlice { items, guide_channels })
            .collect();
        let built = crate::processor::epg::build_managed_epg_channels(&slices, programmes);
        for (owner, mut slice_epg) in owners.into_iter().zip(built) {
            if !slice_epg.is_empty() {
                managed.entry(Arc::clone(owner)).or_default().epg.append(&mut slice_epg);
            }
        }
    }

    // Items enter their stage after the guide placement, so a later binding's data cannot hide them.
    for contribution in &mut contributions {
        let stage = contribution.stage;
        for (input_name, items) in std::mem::take(&mut contribution.items) {
            let stages = managed.entry(input_name).or_default();
            match stage {
                shared::model::ManagedChannelStage::BeforeFilter => stages.before.extend(items),
                shared::model::ManagedChannelStage::AfterFilter => stages.after.extend(items),
            }
        }
    }
    Ok(managed)
}

#[cfg(test)]
mod filter_plugin_tests {
    use super::*;
    use shared::model::NoPlugins;
    use tuliprox_core::model::ConfigTarget;

    fn target_with_filter(filter: &str) -> ConfigTarget {
        let mut dto: shared::model::ConfigTargetDto =
            serde_json::from_value(serde_json::json!({"name": "t1"})).expect("target fixture");
        dto.filter.t_processing =
            Some(shared::foundation::get_target_processing_filter(filter, None).expect("filter compiles"));
        ConfigTarget::from(&dto)
    }

    /// A filter term whose plugin is gone must not empty the target behind a `success`: the target
    /// fails, keeps its previous output, and the message names the plugin.
    #[test]
    fn a_filter_term_without_its_plugin_fails_the_target() {
        let target = target_with_filter(r#"Group ~ ".*" and plugin.youtube-input.is_live("News")"#);

        let err = ensure_filter_plugins_available(&NoPlugins, &target).expect_err("the target cannot run");

        let message = err.to_string();
        assert!(message.contains("target 't1' is inactive"), "{message}");
        assert!(message.contains("youtube-input"), "{message}");
    }

    #[test]
    fn a_filter_without_plugin_terms_runs() {
        let target = target_with_filter(r#"Group ~ "News""#);
        assert!(ensure_filter_plugins_available(&NoPlugins, &target).is_ok());
    }
}
