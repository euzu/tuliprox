use super::{
    analytics::{
        compute_target_analytics_with_generated, persist_target_analytics, CatchupLossData, CatchupOutputSpec,
        TargetAnalyticsInput, TargetAnalyticsOutcome,
    },
    overrides::{ChannelOrderSet, TargetOverrideSet},
    persist_ordinary_playlist_views, persist_playlist_views_with_outputs, process_watch,
    retain_epg_referenced_by_groups,
    target::{
        admitted_hidden_per_view, adopt_published_guide_ids, apply_persist_filter_with_loss_tracker,
        collect_music_track_ids, copy_favourites, finalize_playlist_view, has_fixed_epg_id, lock_group_representatives,
        log_empty_playlist, merge_target_epg, merged_catchup_members, prepare_eligible_catalog,
        prepare_target_playlist_views, process_target_failover_groups, publishes, reapply_to_groups,
        record_unchanged_target_analytics, target_watch_view, PlaylistViewKind, PluginChnos, PreparedTarget,
        TargetPlaylistViews,
    },
    CatchupLossTracker, MetadataUpdateSink, PlaylistProcessingContext, TargetPlaylistPersistOptions,
};
use crate::processor::generated_epg::{
    attach_generated_epg, retain_generated_epg_referenced_by_groups, GeneratedEpgOrigins,
};
use shared::{
    error::TuliproxError,
    foundation::ValueProvider,
    model::{
        ClusterFlags, ConfigTargetOptions, EventSink, PlaylistGroup, PlaylistItem, PluginHost, PluginRunReport,
        TargetAnalyticsDto, TargetType, UUIDType, XtreamCluster,
    },
};
use std::{collections::HashSet, sync::Arc};
use tuliprox_core::{
    model::{Config, ConfigTarget, Epg, GeneratedGuide},
    utils::{log_memory_snapshot, StepMeasure},
};
use tuliprox_repository::{FailoverGroupBatch, PlaylistPublicationPlan};

pub(super) struct FinalizedTargetViews {
    pub(super) base: Vec<PlaylistGroup>,
    pub(super) xtream: Option<Vec<PlaylistGroup>>,
    pub(super) publication_plan: PlaylistPublicationPlan,
    pub(super) failover_groups: FailoverGroupBatch,
    pub(super) persist_admitted_hidden_owned: Vec<PlaylistItem>,
    pub(super) persist_admitted_xtream_owned: Option<Vec<PlaylistItem>>,
}

pub(super) enum FinalizeStageOutcome<T> {
    Continue(T),
    Return((Result<(), Vec<TuliproxError>>, Vec<TuliproxError>)),
}

pub(super) fn prepare_target_failover_and_favourites<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    prepared: &mut PreparedTarget,
    step: &mut StepMeasure,
    errors: &mut Vec<TuliproxError>,
) -> (FailoverGroupBatch, HashSet<UUIDType>) {
    let pending_failover_groups =
        process_target_failover_groups(&ctx.config, target, &mut prepared.playlist, step, errors);
    // Members folded into their group channel are a merge, not a loss.
    if prepared.catchup_loss.is_active() {
        let merged_catchup_members = merged_catchup_members(&pending_failover_groups.groups);
        prepared.catchup_loss.record_failover_merge(merged_catchup_members);
    }
    let mut fixed_epg_ids = {
        let mut locked = prepared.overrides.target_locked();
        lock_group_representatives(&pending_failover_groups.groups, &mut locked);
        locked.iter().filter_map(|(id, ov)| (!ov.epg_channel_id.is_keep()).then_some(*id)).collect::<HashSet<_>>()
    };

    if let Some(favourites) = target.favourites.as_deref() {
        step.broadcast("Processing favourites for '{}' playlist", &target.name);
        copy_favourites(&mut prepared.playlist, favourites, |source, alias| {
            if has_fixed_epg_id(source, &fixed_epg_ids) {
                fixed_epg_ids.insert(alias);
            }
            prepared.catchup_loss.note_copy(alias);
        });
        log_memory_snapshot(format!("target '{}' after_favourites", target.name).as_str());
    }

    (pending_failover_groups, fixed_epg_ids)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_and_finalize_target_views<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    config: &Config,
    target: &ConfigTarget,
    new_playlist: Vec<PlaylistGroup>,
    hidden_eligible_items: &[PlaylistItem],
    channel_order: Option<&ChannelOrderSet>,
    overrides: &TargetOverrideSet,
    pending_failover_groups: FailoverGroupBatch,
    library_empty: &tuliprox_repository::LibraryEmptyPublication,
    accepted_empty_clusters: ClusterFlags,
    intentional_empty: bool,
    analytics_input: &TargetAnalyticsInput,
    catchup_loss: &mut CatchupLossTracker,
    tmdb_client: Option<&reqwest::Client>,
    step: &mut StepMeasure,
    report: &mut PluginRunReport,
    errors: Vec<TuliproxError>,
) -> FinalizeStageOutcome<(FinalizedTargetViews, Vec<TuliproxError>)> {
    let group_uuids: HashSet<UUIDType> = pending_failover_groups.groups.iter().map(|p| p.group_uuid).collect();
    let eligible_catalog = match prepare_eligible_catalog(
        &ctx.plugins,
        target,
        new_playlist,
        &group_uuids,
        step,
        report,
        Some(catchup_loss),
    )
    .await
    {
        Ok(catalog) => catalog,
        Err(abort) => {
            step.stop("");
            return FinalizeStageOutcome::Return((Err(vec![TuliproxError::Plugin(abort.to_string())]), errors));
        }
    };
    let mut views = prepare_target_playlist_views(&ctx.client, tmdb_client, target, eligible_catalog).await;
    views.failover_groups = pending_failover_groups;
    if ctx.replace_target_contents {
        if !errors.is_empty() {
            return FinalizeStageOutcome::Return((Err(errors), Vec::new()));
        }
        if let Some(reason) = views.curation_failure {
            return FinalizeStageOutcome::Return((
                Err(vec![TuliproxError::RepositoryPlaylist(reason.to_string())]),
                errors,
            ));
        }
    }

    if !ctx.replace_target_contents
        && views.base.is_empty()
        && views.xtream.is_none()
        && views.publication_plan == PlaylistPublicationPlan::Ordinary
        && accepted_empty_clusters.is_empty()
        && !intentional_empty
        && !library_empty.replaces_empty_target()
    {
        step.stop("");
        log_empty_playlist(&ctx.config, &target.name).await;
        record_unchanged_target_analytics(config, &target.name, analytics_input).await;
        return FinalizeStageOutcome::Return((Ok(()), errors));
    }

    finalize_views_with_plugins(
        ctx,
        target,
        views,
        hidden_eligible_items,
        channel_order,
        overrides,
        catchup_loss,
        step,
        report,
        errors,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finalize_views_with_plugins<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    mut views: TargetPlaylistViews,
    hidden_eligible_items: &[PlaylistItem],
    channel_order: Option<&ChannelOrderSet>,
    overrides: &TargetOverrideSet,
    catchup_loss: &mut CatchupLossTracker,
    step: &mut StepMeasure,
    report: &mut PluginRunReport,
    errors: Vec<TuliproxError>,
) -> FinalizeStageOutcome<(FinalizedTargetViews, Vec<TuliproxError>)> {
    let locked_map = overrides.target_locked.lock().clone();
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
    let finalized_base = match finalize_playlist_view(
        &ctx.plugins,
        target,
        views.base,
        step,
        PlaylistViewKind::Base,
        &mut chnos,
        report,
        locked,
        channel_order,
        &views.failover_groups.groups,
    )
    .await
    {
        Ok(playlist) => playlist,
        Err(abort) => {
            step.stop("");
            return FinalizeStageOutcome::Return((Err(vec![TuliproxError::Plugin(abort.to_string())]), errors));
        }
    };
    let mut finalized_xtream = match views.xtream {
        Some(playlist) => {
            match finalize_playlist_view(
                &ctx.plugins,
                target,
                playlist,
                step,
                PlaylistViewKind::Xtream,
                &mut chnos,
                report,
                locked,
                channel_order,
                &views.failover_groups.groups,
            )
            .await
            {
                Ok(playlist) => Some(playlist),
                Err(abort) => {
                    step.stop("");
                    return FinalizeStageOutcome::Return((Err(vec![TuliproxError::Plugin(abort.to_string())]), errors));
                }
            }
        }
        None => None,
    };
    if ctx.replace_target_contents && report.hooks.iter().any(|hook| hook.errors > 0) {
        return FinalizeStageOutcome::Return((
            Err(vec![TuliproxError::Plugin("A target finalization plugin failed".to_string())]),
            errors,
        ));
    }
    // Judge hidden candidates at their finalized channel numbers,
    // not the raw numbers they kept when the partition took them
    // out of the pipeline.
    let (persist_admitted_hidden_owned, persist_admitted_xtream_owned) = admitted_hidden_per_view(
        hidden_eligible_items,
        &finalized_base,
        finalized_xtream.as_deref(),
        target.filter.persist.as_ref(),
        chnos.as_ref(),
        locked,
    );
    let mut finalized_base = finalized_base;
    let watch_is_xtream = finalized_xtream.is_some();
    apply_persist_filter_with_loss_tracker(
        target,
        &mut finalized_base,
        (!watch_is_xtream).then_some(&mut *catchup_loss),
    );
    if let Some(xtream) = &mut finalized_xtream {
        apply_persist_filter_with_loss_tracker(target, xtream, watch_is_xtream.then_some(catchup_loss));
    }
    drop(locked_map);

    FinalizeStageOutcome::Continue((
        FinalizedTargetViews {
            base: finalized_base,
            xtream: finalized_xtream,
            publication_plan: views.publication_plan,
            failover_groups: views.failover_groups,
            persist_admitted_hidden_owned,
            persist_admitted_xtream_owned,
        },
        errors,
    ))
}

pub(super) fn compute_hidden_emptied_outputs(
    target: &ConfigTarget,
    finalized_base: &[PlaylistGroup],
    finalized_xtream: Option<&[PlaylistGroup]>,
    persist_admitted_hidden: &[&PlaylistItem],
    persist_admitted_xtream: Option<&[&PlaylistItem]>,
) -> Vec<bool> {
    if persist_admitted_hidden.is_empty() && persist_admitted_xtream.is_none_or(<[&PlaylistItem]>::is_empty) {
        return vec![false; target.output.len()];
    }
    target
        .output
        .iter()
        .map(|output| {
            let Some(filter) = output.filter() else { return false };
            let source: &[PlaylistGroup] = if matches!(output, tuliprox_core::model::TargetOutput::Xtream(_)) {
                finalized_xtream.unwrap_or(finalized_base)
            } else {
                finalized_base
            };
            let filtered_has_items = source
                .iter()
                .flat_map(|group| &group.channels)
                .any(|item| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }));
            if filtered_has_items {
                return false;
            }
            let admitted_hidden: &[&PlaylistItem] = if matches!(output, tuliprox_core::model::TargetOutput::Xtream(_)) {
                persist_admitted_xtream.unwrap_or(persist_admitted_hidden)
            } else {
                persist_admitted_hidden
            };
            admitted_hidden.iter().any(|item| filter.filter(&ValueProvider { pli: item, match_as_ascii: false }))
        })
        .collect()
}

pub(super) fn compute_hidden_emptied_output_clusters(
    target: &ConfigTarget,
    finalized_base: &[PlaylistGroup],
    finalized_xtream: Option<&[PlaylistGroup]>,
    persist_admitted_hidden: &[&PlaylistItem],
    persist_admitted_xtream: Option<&[&PlaylistItem]>,
) -> Vec<ClusterFlags> {
    if persist_admitted_hidden.is_empty() && persist_admitted_xtream.is_none_or(<[&PlaylistItem]>::is_empty) {
        return vec![ClusterFlags::empty(); target.output.len()];
    }
    target
        .output
        .iter()
        .map(|output| {
            if !matches!(output, tuliprox_core::model::TargetOutput::Xtream(_)) {
                return ClusterFlags::empty();
            }
            let source: &[PlaylistGroup] = finalized_xtream.unwrap_or(finalized_base);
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
            let admitted_hidden: &[&PlaylistItem] = persist_admitted_xtream.unwrap_or(persist_admitted_hidden);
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
}

#[allow(clippy::too_many_arguments)]
fn build_target_persist_options<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    finalized_base: &[PlaylistGroup],
    finalized_xtream: Option<&[PlaylistGroup]>,
    publication_plan: PlaylistPublicationPlan,
    accepted_empty_clusters: ClusterFlags,
    prepared_intentional_empty: bool,
    library_empty: tuliprox_repository::LibraryEmptyPublication,
    persist_admitted_hidden: &[&PlaylistItem],
    persist_admitted_xtream: Option<&[&PlaylistItem]>,
    lineup_written: Arc<std::sync::atomic::AtomicBool>,
) -> TargetPlaylistPersistOptions {
    let hidden_emptied_outputs = compute_hidden_emptied_outputs(
        target,
        finalized_base,
        finalized_xtream,
        persist_admitted_hidden,
        persist_admitted_xtream,
    );
    let hidden_emptied_output_clusters = compute_hidden_emptied_output_clusters(
        target,
        finalized_base,
        finalized_xtream,
        persist_admitted_hidden,
        persist_admitted_xtream,
    );
    let finalized_empty = !finalized_base.iter().any(|group| !group.channels.is_empty())
        && finalized_xtream.is_none_or(|xtream| !xtream.iter().any(|group| !group.channels.is_empty()));
    let intentional_empty = (prepared_intentional_empty
        && (target.filter.persist.is_none() || !persist_admitted_hidden.is_empty()))
        || (finalized_empty && target.filter.persist.is_some() && !persist_admitted_hidden.is_empty());
    TargetPlaylistPersistOptions {
        accepted_empty_clusters,
        replace_target_contents: ctx.replace_target_contents,
        replacement_deadline: ctx.publication_deadline.clone().filter(|_| ctx.replace_target_contents),
        library_empty,
        intentional_empty,
        hidden_emptied_outputs,
        hidden_emptied_output_clusters,
        publication_plan,
        music_track_ids: Some(collect_music_track_ids(finalized_base)),
        lineup_written,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn merge_and_adopt_target_epg(
    config: &Config,
    target: &ConfigTarget,
    mut new_epg: Vec<Epg>,
    mut generated_epg: GeneratedGuide,
    generated_origins: &GeneratedEpgOrigins,
    finalized_base: &mut [PlaylistGroup],
    finalized_xtream: Option<&mut [PlaylistGroup]>,
    analytics_input: &TargetAnalyticsInput,
    catchup_loss: &CatchupLossTracker,
    fixed_epg_ids: &HashSet<UUIDType>,
    step: &mut StepMeasure,
    errors: &mut Vec<TuliproxError>,
) -> Result<(Option<Epg>, TargetAnalyticsDto, String, String, String), TuliproxError> {
    let adopt_guide_ids = target.options.as_ref().is_none_or(ConfigTargetOptions::adopt_guide_epg_id_case);
    retain_epg_referenced_by_groups(finalized_base, &mut new_epg);
    retain_generated_epg_referenced_by_groups(finalized_base, &mut generated_epg);

    let watch_playlist = target_watch_view(finalized_base, finalized_xtream.as_deref());
    let output_specs: Vec<CatchupOutputSpec> = target
        .output
        .iter()
        .map(|output| CatchupOutputSpec { output: TargetType::from(output), filter: output.filter().cloned() })
        .collect();
    let loss_data = CatchupLossData { summary: catchup_loss.summary(), outputs: output_specs };
    let (analytics_dto, unmapped_csv, catchup_without_epg_csv, catchup_loss_csv) =
        compute_target_analytics_with_generated(
            &config.storage_dir,
            analytics_input,
            finalized_base,
            watch_playlist,
            &new_epg,
            Some((&generated_epg, generated_origins)),
            Some(&loss_data),
        );

    // Merging a guide takes seconds and may write temp files, so it stays off the async threads.
    let guide_target = target.clone();
    let on_disk = config.disk_based_processing;
    let merged = tokio::task::spawn_blocking(move || merge_target_epg(&guide_target, new_epg, on_disk))
        .await
        .unwrap_or_else(|err| Err(TuliproxError::RepositoryXtream(format!("EPG merge task failed: {err}"))));
    let merged_epg = match merged {
        Ok(epg) => attach_generated_epg(epg, generated_epg),
        Err(err) => {
            let result_error = TuliproxError::new(err.kind(), err.message());
            errors.push(err);
            persist_target_analytics(
                config,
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
            return Err(result_error);
        }
    };
    if let Some(guide) = merged_epg.as_ref().filter(|_| adopt_guide_ids) {
        adopt_published_guide_ids(guide, finalized_base, finalized_xtream, fixed_epg_ids);
    }
    Ok((merged_epg, analytics_dto, unmapped_csv, catchup_without_epg_csv, catchup_loss_csv))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_finalized_target_views<
    E: EventSink + Clone + 'static,
    M: MetadataUpdateSink,
    P: PluginHost,
>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    config: &Config,
    target: &ConfigTarget,
    mut finalized_base: Vec<PlaylistGroup>,
    mut finalized_xtream: Option<Vec<PlaylistGroup>>,
    merged_epg: Option<Epg>,
    mut failover_groups: FailoverGroupBatch,
    publication_plan: PlaylistPublicationPlan,
    accepted_empty_clusters: ClusterFlags,
    prepared_intentional_empty: bool,
    library_empty: tuliprox_repository::LibraryEmptyPublication,
    persist_admitted_hidden: &[&PlaylistItem],
    persist_admitted_xtream: Option<&[&PlaylistItem]>,
    analytics_dto: TargetAnalyticsDto,
    unmapped_csv: &str,
    catchup_without_epg_csv: &str,
    catchup_loss_csv: &str,
    step: &mut StepMeasure,
) -> Result<(), Vec<TuliproxError>> {
    let stage_plugins =
        |playlist: &[PlaylistGroup], target_dir: &std::path::Path| -> futures::future::BoxFuture<'_, _> {
            Box::pin(super::plugin_output::stage_replacement_outputs(
                ctx.plugins.clone(),
                target.clone(),
                playlist.to_vec(),
                target_dir.to_path_buf(),
            ))
        };
    let lineup_written = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let options = build_target_persist_options(
        ctx,
        target,
        &finalized_base,
        finalized_xtream.as_deref(),
        publication_plan,
        accepted_empty_clusters,
        prepared_intentional_empty,
        library_empty,
        persist_admitted_hidden,
        persist_admitted_xtream,
        Arc::clone(&lineup_written),
    );
    let result = if let Some(deadline) = ctx.publication_deadline.as_ref().filter(|_| !ctx.replace_target_contents) {
        let (plugins, app_config, plugin_target) = (ctx.plugins.clone(), ctx.config.clone(), target.clone());
        let (published_views, result) = persist_ordinary_playlist_views(
            &ctx.config,
            (finalized_base, finalized_xtream),
            merged_epg,
            target,
            ctx.playlist_state.as_ref(),
            options,
            failover_groups,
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
            &mut failover_groups,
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
        config,
        &target.name,
        analytics_dto,
        unmapped_csv,
        catchup_without_epg_csv,
        catchup_loss_csv,
        outcome,
    )
    .await;
    let watch_playlist = target_watch_view(&finalized_base, finalized_xtream.as_deref());
    if result.is_ok() && process_watch(&ctx.config, &ctx.events, target, watch_playlist).await {
        step.tick("group watches");
        log_memory_snapshot(format!("target '{}' after_group_watches", target.name).as_str());
    }
    result
}
