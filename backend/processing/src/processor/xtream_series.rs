use crate::{
    fetched_playlist::FetchedPlaylist,
    metadata_sink::MetadataUpdateSink,
    processor::{
        create_resolve_options_function_for_xtream_target,
        playlist::{execute_pipeline_on_groups_with_filter_calls, PlaylistProcessingContext, ProcessingPipe},
        process_foreground_retry_once, select_cancel_token,
        xtream::{
            acquire_probe_handle, build_metadata_resolver, execute_xtream_probe, load_existing_xtream_item,
            probe_only_unresolved_error, record_probe_failure,
        },
        xtream_vod::{enrich_resolved_metadata, metadata_hook_item, EnrichableMetadata},
        ResolveOptions, ResolveOptionsFlags, FOREGROUND_BATCH_SIZE as BATCH_SIZE, FOREGROUND_MIN_RETRY_DELAY_SECS,
        FOREGROUND_RETRY_BATCH_MAX_SIZE as RETRY_BATCH_MAX_SIZE,
    },
};
use log::{debug, error, info, log_enabled, trace, warn, Level};
use parking_lot::Mutex;
use shared::{
    defaults::default_probe_user_priority,
    error::TuliproxError,
    foundation::ValueProvider,
    model::{
        EventSink, MediaQuality, PlaylistEntry, PlaylistGroup, PlaylistItem, PlaylistItemType, PluginHost,
        PluginRunReport, SeriesStreamDetailEpisodeProperties, SeriesStreamProperties, StreamProperties, XtreamCluster,
        XtreamPlaylistItem, XtreamSeriesInfo,
    },
};
use std::{
    collections::HashSet,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tuliprox_core::{
    model::{
        AppConfig, ConfigInput, ConfigInputFlags, ConfigTarget, InputSource, MetadataUpdateConfig, ProviderHandle,
        ProviderIdType, ResolveReason, ResolveReasonSet, UpdateTask,
    },
    utils::{
        debug_if_enabled,
        ffmpeg::{is_supported_probe_url, ProbeFailureKind, ProbeParams, ProbeUrlOutcome},
    },
};
use tuliprox_iptv::xtream;
use tuliprox_library::media_enrichment::{
    policy::MissingFactEnrichmentPolicy,
    xtream::{apply_fact_patch_to_series, series_fact_patch_from_metadata, series_fact_patch_from_title_candidates},
};
use tuliprox_parser::xtream::{create_xtream_series_episode_url, parse_xtream_series_info};
use tuliprox_repository::{
    get_input_storage_path, persist_input_series_info_batch, persists_input_series_info, xtream_get_file_path,
    BPlusTreeQuery,
};
use tuliprox_session::ActiveProviderManager;

create_resolve_options_function_for_xtream_target!(series);

#[derive(Debug, Clone, Copy)]
pub struct SeriesProbeSettings {
    pub timeout_secs: u64,
    pub analyze_duration_micros: u64,
    pub probe_size_bytes: u64,
}

impl SeriesProbeSettings {
    pub fn from_metadata_update(metadata_update: Option<&MetadataUpdateConfig>) -> Self {
        let defaults = MetadataUpdateConfig::default();
        Self {
            timeout_secs: metadata_update.and_then(|cfg| cfg.ffprobe.timeout).unwrap_or(60),
            analyze_duration_micros: metadata_update
                .map_or(defaults.ffprobe.analyze_duration_micros, |cfg| cfg.ffprobe.analyze_duration_micros),
            probe_size_bytes: metadata_update
                .map_or(defaults.ffprobe.probe_size_bytes.get(), |cfg| cfg.ffprobe.probe_size_bytes.get()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn playlist_resolve_series<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    errors: &mut Vec<TuliproxError>,
    pipe: &ProcessingPipe,
    provider_fpl: &mut FetchedPlaylist<'_>,
    processed_fpl: &mut FetchedPlaylist<'_>,
) -> PluginRunReport {
    // Skip-flag is the kill-switch: no resolve, no probe, no iteration.
    if processed_fpl.input.has_flag(ConfigInputFlags::SkipSeries) {
        return PluginRunReport::default();
    }

    let mut resolve_options = get_resolve_series_options(target, processed_fpl);

    if !ctx.config.is_ffprobe_enabled().await {
        resolve_options.unset_flag(ResolveOptionsFlags::Probe);
    }
    provider_fpl.source.release_resources(XtreamCluster::Series);

    let episode_report = playlist_resolve_series_info(ctx, errors, processed_fpl, resolve_options, pipe, target).await;

    if provider_fpl.is_memory() {
        sync_resolved_series_properties(provider_fpl, processed_fpl);
    }

    if let Err(err) = provider_fpl.source.obtain_resources().await {
        errors.push(err);
    }
    episode_report
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn playlist_resolve_series_info<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    _errors: &mut Vec<TuliproxError>,
    fpl: &mut FetchedPlaylist<'_>,
    resolve_options: ResolveOptions,
    pipe: &ProcessingPipe,
    target: &ConfigTarget,
) -> PluginRunReport {
    let filter = |pli: &PlaylistItem| {
        pli.header.xtream_cluster == XtreamCluster::Series && pli.header.item_type == PlaylistItemType::SeriesInfo
    };

    // Skip if nothing to do
    let skip_resolve = !resolve_options.has_flag(ResolveOptionsFlags::Resolve)
        && !resolve_options.has_flag(ResolveOptionsFlags::Probe)
        && !resolve_options.has_flag(ResolveOptionsFlags::TmdbMissing);

    let resolve_tmdb_enabled = fpl.input.has_flag(ConfigInputFlags::ResolveTmdb);
    let resolve_tmdb_rating = resolve_tmdb_enabled
        && ctx.config.config.load().metadata_update.as_ref().is_some_and(MetadataUpdateConfig::resolves_tmdb_rating);

    let groups_to_add = if resolve_options.has_flag(ResolveOptionsFlags::Background) && ctx.metadata_manager.is_some() {
        queue_background_series_info(
            ctx,
            fpl,
            filter,
            &resolve_options,
            skip_resolve,
            resolve_tmdb_enabled,
            resolve_tmdb_rating,
        )
    } else {
        process_immediate_series_info(
            ctx,
            fpl,
            filter,
            &resolve_options,
            skip_resolve,
            resolve_tmdb_enabled,
            resolve_tmdb_rating,
        )
        .await
    };

    // Apply pipe transformations to new groups. No stage hooks here; filter
    // plugin terms are evaluated for the episodes.
    let (new_playlist, pipeline_outcome) =
        execute_pipeline_on_groups_with_filter_calls(groups_to_add, target, &fpl.input.name, pipe, &ctx.plugins, None)
            .await;
    debug!("Resolved series pipeline outcome: {pipeline_outcome:?}");

    // Apply resolved episodes to playlist
    fpl.extend_playlist(new_playlist);
    // The episodes' filter-call stats belong to the target's report.
    pipeline_outcome.plugins
}

fn sync_resolved_series_properties(provider_fpl: &mut FetchedPlaylist<'_>, processed_fpl: &mut FetchedPlaylist<'_>) {
    crate::processor::xtream::sync_resolved_xtream_properties(
        provider_fpl,
        processed_fpl,
        XtreamCluster::Series,
        PlaylistItemType::SeriesInfo,
        |props| match props {
            StreamProperties::Series(s) => Some(s.as_ref()),
            _ => None,
        },
        StreamProperties::Series,
    );
}

pub(crate) fn apply_resolved_series_properties(pli: &mut PlaylistItem, updated_props: &SeriesStreamProperties) {
    let mut in_memory_props = updated_props.clone();
    if let Some(StreamProperties::Series(current)) = pli.header.additional_properties.as_ref() {
        in_memory_props.copy_imdb_fields_from(current);
        in_memory_props.fill_genre_from(current);
    }
    pli.header.additional_properties = Some(StreamProperties::Series(Box::new(in_memory_props)));
}

fn queue_background_series_info<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    fpl: &mut FetchedPlaylist<'_>,
    filter: impl Fn(&PlaylistItem) -> bool,
    resolve_options: &ResolveOptions,
    skip_resolve: bool,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
) -> Vec<PlaylistGroup> {
    let mut groups_to_add = Vec::new();
    let Some(mgr) = ctx.metadata_manager.as_ref() else {
        return groups_to_add;
    };

    let input = fpl.input;
    let input_name_arc = input.name.clone();
    // Extract filter before iterating to avoid borrow conflict
    let resolve_filter = fpl.input.options.as_ref().and_then(|o| o.resolve_filter.as_ref());

    let stage_started = Instant::now();
    let mut total = 0usize;
    let mut skipped_filter = 0usize;
    let mut skipped_resolve_filter = 0usize;
    let mut queued = 0usize;
    let mut expanded = 0usize;
    for pli in fpl.items_mut() {
        total += 1;
        if !filter(pli) {
            skipped_filter += 1;
            continue;
        }

        // If input has a resolve filter and this item doesn't match, skip processing
        if let Some(r_filter) = resolve_filter {
            let provider = ValueProvider { pli, match_as_ascii: false };
            if !r_filter.filter(&provider) {
                skipped_resolve_filter += 1;
                continue;
            }
        }

        let provider_id = if let Ok(uid) = pli.header.id.parse::<u32>() {
            ProviderIdType::Id(uid)
        } else {
            ProviderIdType::from(pli.header.id.to_string())
        };

        if !skip_resolve {
            let reasons = check_resolve_reasons(resolve_options, resolve_tmdb_enabled, resolve_tmdb_rating, pli);

            if !reasons.is_empty() {
                let task = UpdateTask::ResolveSeries {
                    id: provider_id.clone(),
                    reason: reasons,
                    delay: resolve_options.resolve_delay,
                    source_last_modified: pli
                        .header
                        .additional_properties
                        .as_ref()
                        .and_then(StreamProperties::get_last_modified),
                };
                if log_enabled!(Level::Debug) {
                    let has_details = pli.has_details();
                    let (has_tmdb, has_date) = match pli.header.additional_properties.as_ref() {
                        Some(StreamProperties::Series(props)) => (props.tmdb.is_some(), props.release_date.is_some()),
                        _ => (false, false),
                    };
                    debug!(
                        "[Task] Creating ResolveSeries task for input {}: id={}, reasons={}, has_details={}, has_tmdb={}, has_date={}, title=\"{}\"",
                        input_name_arc, provider_id, reasons, has_details, has_tmdb, has_date, pli.header.title
                    );
                }
                Arc::clone(mgr).queue_task_background(input_name_arc.clone(), task);
                queued += 1;
            }
        }

        if let Some(group_obj) = expand_series_item(pli, input) {
            groups_to_add.push(group_obj);
            expanded += 1;
        }
    }

    if log_enabled!(Level::Debug) {
        debug!(
            "[Task] Series resolve queueing summary for input {input_name_arc}: total={total}, queued={queued}, expanded={expanded}, skipped_filter={skipped_filter}, skipped_resolve_filter={skipped_resolve_filter}, elapsed_ms={}",
            stage_started.elapsed().as_millis()
        );
    }
    groups_to_add
}

#[allow(clippy::too_many_lines)]
async fn process_immediate_series_info<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    fpl: &mut FetchedPlaylist<'_>,
    filter: impl Fn(&PlaylistItem) -> bool,
    resolve_options: &ResolveOptions,
    skip_resolve: bool,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
) -> Vec<PlaylistGroup> {
    let input = fpl.input;
    let storage_dir = &ctx.config.config.load().storage_dir;
    let storage_path = match get_input_storage_path(&input.name, storage_dir).await {
        Ok(path) => path,
        Err(err) => {
            error!("Can't resolve series, input storage directory for input '{}' failed: {err}", input.name);
            return Vec::new();
        }
    };

    // Keep an optional read query open and reopen lazily only when needed.
    let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Series);
    let mut db_query_holder: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>> = None;
    let mut _db_lock_holder = None;

    let mut groups_to_add = Vec::new();
    let mut batch: Vec<(ProviderIdType, SeriesStreamProperties)> = Vec::with_capacity(BATCH_SIZE);
    let mut retry_once_ids: HashSet<ProviderIdType> = HashSet::new();
    let mut processed_count = 0;
    let mut last_log_time = Instant::now();
    let series_probe_settings = {
        let config = ctx.config.config.load();
        SeriesProbeSettings::from_metadata_update(config.metadata_update.as_ref())
    };

    // Extract filter before iterating to avoid borrow conflict
    let resolve_filter = fpl.input.options.as_ref().and_then(|o| o.resolve_filter.as_ref());

    for pli in fpl.items_mut() {
        if !filter(pli) {
            continue;
        }

        // If input has a resolve filter and this item doesn't match, skip processing
        if let Some(r_filter) = resolve_filter {
            let provider = ValueProvider { pli, match_as_ascii: false };
            if !r_filter.filter(&provider) {
                continue;
            }
        }

        let provider_id = if let Ok(uid) = pli.header.id.parse::<u32>() {
            ProviderIdType::Id(uid)
        } else {
            ProviderIdType::from(&*pli.header.id)
        };
        let mut defer_expand = false;

        if !skip_resolve {
            let reasons = check_resolve_reasons(resolve_options, resolve_tmdb_enabled, resolve_tmdb_rating, pli);

            if !reasons.is_empty() {
                if let Some(active_provider) = ctx.provider_manager.as_ref() {
                    if db_query_holder.is_none() && xtream_path.exists() {
                        let file_lock = ctx.config.file_locks.read_lock(&xtream_path).await;
                        let xtream_path = xtream_path.clone();
                        let query = match tokio::task::spawn_blocking(move || {
                            BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&xtream_path)
                        })
                        .await
                        {
                            Ok(Ok(query)) => Some((query, file_lock)),
                            Ok(Err(err)) => {
                                error!("Failed to open BPlusTreeQuery for Series: {err}");
                                None
                            }
                            Err(err) => {
                                error!("Failed to open BPlusTreeQuery for Series: {err}");
                                None
                            }
                        };

                        if let Some((query, guard)) = query {
                            db_query_holder = Some(Arc::new(Mutex::new(query)));
                            _db_lock_holder = Some(guard);
                        }
                    }
                    // Pass the optional reference to the query
                    let db_query_ref = db_query_holder.as_ref().map(Arc::clone);

                    match update_series_info_immediate(
                        ctx,
                        active_provider,
                        input,
                        pli,
                        provider_id.clone(),
                        &reasons,
                        db_query_ref,
                        series_probe_settings,
                    )
                    .await
                    {
                        Ok(Some(updated_props)) => {
                            apply_resolved_series_properties(pli, &updated_props);
                            batch.push((provider_id.clone(), updated_props));

                            if batch.len() >= BATCH_SIZE {
                                // Release lock before persisting to avoid deadlock (persist needs write lock)
                                db_query_holder = None;
                                _db_lock_holder = None;

                                let updates: Vec<(u32, SeriesStreamProperties)> = batch
                                    .iter()
                                    .filter_map(|(id, props)| {
                                        if let ProviderIdType::Id(vid) = id {
                                            Some((*vid, props.clone()))
                                        } else {
                                            None
                                        }
                                    })
                                    .collect();

                                if updates.is_empty() {
                                    batch.clear();
                                } else {
                                    match persist_input_series_info_batch(
                                        &ctx.config,
                                        &storage_path,
                                        XtreamCluster::Series,
                                        &input.name,
                                        updates,
                                    )
                                    .await
                                    {
                                        Ok(()) => batch.clear(),
                                        Err(err) => {
                                            error!(
                                                "persist_input_series_info_batch failed for XtreamCluster::Series on input '{}'. batch.clear() skipped. Error: {}",
                                                input.name, err
                                            );
                                        }
                                    }
                                }
                            }

                            processed_count += 1;
                            if resolve_options.resolve_delay > 0 {
                                // Others may write the file during the pause.
                                db_query_holder = None;
                                _db_lock_holder = None;
                                tokio::time::sleep(Duration::from_secs(u64::from(resolve_options.resolve_delay))).await;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            error!("Failed to update Series metadata for {}: {e}", pli.header.title);
                            retry_once_ids.insert(provider_id.clone());
                            defer_expand = true;
                        }
                    }
                }
            }
        }

        if !defer_expand {
            if let Some(group_obj) = expand_series_item(pli, input) {
                groups_to_add.push(group_obj);
            }
        }

        if log_enabled!(Level::Info) && last_log_time.elapsed().as_secs() >= 30 {
            info!("resolved {processed_count} series info");
            last_log_time = Instant::now();
        }
    }

    if !retry_once_ids.is_empty() {
        let retry_delay_secs = u64::from(resolve_options.resolve_delay).max(FOREGROUND_MIN_RETRY_DELAY_SECS);
        process_foreground_retry_once!(
            ctx: ctx,
            fpl: fpl,
            filter: filter,
            retry_once_ids: retry_once_ids,
            retry_delay_secs: retry_delay_secs,
            xtream_path: xtream_path,
            db_query_holder: db_query_holder,
            db_lock_holder: _db_lock_holder,
            batch: batch,
            batch_size: BATCH_SIZE,
            retry_batch_max_len: RETRY_BATCH_MAX_SIZE,
            processed_count: processed_count,
            query_error_context: "Series retry",
            reasons: |retry_pli| {
                if skip_resolve {
                    ResolveReasonSet::new()
                } else {
                    check_resolve_reasons(resolve_options, resolve_tmdb_enabled, resolve_tmdb_rating, retry_pli)
                }
            },
            update: |active_provider, retry_pli, provider_id, reasons, db_query_ref| update_series_info_immediate(
                ctx,
                active_provider,
                input,
                retry_pli,
                provider_id,
                reasons,
                db_query_ref,
                series_probe_settings,
            ),
            apply_properties: |retry_pli, updated_props| {
                apply_resolved_series_properties(retry_pli, updated_props);
            },
            persist: |updates| persist_input_series_info_batch(
                &ctx.config,
                &storage_path,
                XtreamCluster::Series,
                &input.name,
                updates,
            ),
            on_persist_error: |err| {
                error!("persist_input_series_info_batch failed for Series retry on input '{}'. Error: {}", input.name, err);
            },
            on_retry_error: |retry_pli, err| {
                error!("Foreground retry failed for Series {}: {err}", retry_pli.header.title);
            },
            on_after_attempt: |retry_pli, _retry_succeeded| {
                if let Some(group_obj) = expand_series_item(retry_pli, input) {
                    groups_to_add.push(group_obj);
                }
            },
        );
    }

    if !batch.is_empty() {
        // Release the open query (its shared sidecar lock) and the file lock before the
        // final persist: the writer's exclusive sidecar lock would otherwise wait forever.
        drop(db_query_holder.take());
        _db_lock_holder = None;

        let updates: Vec<(u32, SeriesStreamProperties)> = batch
            .into_iter()
            .filter_map(|(id, props)| if let ProviderIdType::Id(vid) = id { Some((vid, props)) } else { None })
            .collect();

        if !updates.is_empty() {
            if let Err(err) =
                persist_input_series_info_batch(&ctx.config, &storage_path, XtreamCluster::Series, &input.name, updates)
                    .await
            {
                error!("Failed to persist final batch series info: {err}");
            }
        }
    }

    if processed_count > 0 {
        info!("Processed {processed_count} series info");
    }

    groups_to_add
}

fn expand_series_item(pli: &PlaylistItem, input: &ConfigInput) -> Option<PlaylistGroup> {
    if let Some(StreamProperties::Series(properties)) = pli.header.additional_properties.as_ref() {
        let global_release_date = properties.release_date.clone();
        let (group, series_name) = {
            let header = &pli.header;
            (header.group.clone(), header.get_name())
        };

        if let Some(episodes) = parse_xtream_series_info(
            &pli.get_uuid(),
            properties,
            &group,
            &series_name,
            input,
            global_release_date.as_ref(),
            pli.header.source_ordinal,
        ) {
            return Some(PlaylistGroup {
                id: pli.header.category_id,
                title: pli.header.group.clone(),
                channels: episodes,
                xtream_cluster: XtreamCluster::Series,
            });
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn update_series_info_immediate<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    active_provider: &Arc<ActiveProviderManager>,
    input: &ConfigInput,
    pli: &PlaylistItem,
    id: ProviderIdType,
    reasons: &ResolveReasonSet,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
    probe_settings: SeriesProbeSettings,
) -> Result<Option<SeriesStreamProperties>, TuliproxError> {
    let fetch_info = reasons.contains(ResolveReason::Info);
    let resolve_missing_facts = reasons.contains(ResolveReason::Tmdb)
        || reasons.contains(ResolveReason::Date)
        || reasons.contains(ResolveReason::Genre);
    let resolve_tmdb_rating = reasons.contains(ResolveReason::TmdbRating);

    let route = ctx.route_for(input)?;
    let provider_client = tuliprox_core::model::client_for_route(route.as_deref(), &ctx.client);
    update_series_metadata(
        &ctx.plugins,
        &ctx.config,
        &provider_client,
        route.as_deref(),
        &ctx.client,
        input,
        id,
        active_provider,
        None, // active_handle
        Some(&pli.header.title),
        false, // save (we batch in caller)
        fetch_info,
        resolve_missing_facts,
        resolve_tmdb_rating,
        reasons.contains(ResolveReason::Probe),
        probe_settings,
        db_query,
        None,
        None,
    )
    .await
}

fn check_resolve_reasons(
    resolve_options: &ResolveOptions,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
    pli: &PlaylistItem,
) -> ResolveReasonSet {
    let mut reasons = ResolveReasonSet::new();

    check_needs_info(resolve_options, pli, &mut reasons);
    check_resolve_tmdb(resolve_options, resolve_tmdb_enabled, resolve_tmdb_rating, pli, &mut reasons);

    if resolve_options.has_flag(ResolveOptionsFlags::Probe) {
        check_needs_probe(pli, &mut reasons);
    }
    reasons
}

fn check_needs_info(resolve_options: &ResolveOptions, pli: &PlaylistItem, reasons: &mut ResolveReasonSet) {
    let needs_info = resolve_options.has_flag(ResolveOptionsFlags::Resolve) && !pli.has_details();
    if needs_info {
        reasons.set(ResolveReason::Info);
    }
}

fn check_resolve_tmdb(
    resolve_options: &ResolveOptions,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
    pli: &PlaylistItem,
    reasons: &mut ResolveReasonSet,
) {
    if resolve_tmdb_enabled && resolve_options.has_flag(ResolveOptionsFlags::TmdbMissing) {
        let (has_tmdb, has_date, has_tmdb_rating, has_genre, title_present) =
            match pli.header.additional_properties.as_ref() {
                Some(StreamProperties::Series(series_stream_props)) => (
                    series_stream_props.tmdb.is_some(),
                    series_stream_props.release_date.is_some(),
                    series_stream_props.tmdb_rating.is_some(),
                    series_stream_props.filled_genre().is_some(),
                    !series_stream_props.name.is_empty() || !pli.header.title.is_empty(),
                ),
                None => (false, false, false, false, !pli.header.title.is_empty()),
                _ => return,
            };

        if title_present {
            if !has_tmdb {
                reasons.set(ResolveReason::Tmdb);
            }
            if !has_date {
                reasons.set(ResolveReason::Date);
            }
            if !has_genre {
                reasons.set(ResolveReason::Genre);
            }
            if resolve_tmdb_rating && !has_tmdb_rating {
                reasons.set(ResolveReason::TmdbRating);
            }
        }
    }
}

fn check_needs_probe(pli: &PlaylistItem, reasons: &mut ResolveReasonSet) {
    let needs_probe = match pli.header.additional_properties.as_ref() {
        Some(StreamProperties::Series(series_stream_props)) => {
            series_stream_props.details.as_ref().and_then(|d| d.episodes.as_ref()).is_some_and(|episodes| {
                episodes.iter().any(|ep| {
                    let missing_video = !MediaQuality::is_valid_media_info(ep.video.as_deref());
                    let missing_audio = !MediaQuality::is_valid_media_info(ep.audio.as_deref());
                    missing_video || missing_audio
                })
            })
        }
        _ => false,
    };

    if needs_probe {
        reasons.set(ResolveReason::Probe);
    }
}
/// Parses a provider `get_series_info` answer into series properties.
fn series_properties_from_provider_info(
    content: &str,
    canonical_series_id: u32,
) -> Result<SeriesStreamProperties, String> {
    let info = serde_json::from_str::<XtreamSeriesInfo>(content)
        .map_err(|e| format!("failed to parse XtreamSeriesInfo: {e}. Raw response: {content}"))?;
    Ok(SeriesStreamProperties::from_info_without_existing(&info, canonical_series_id))
}

fn merge_existing_series_facts(target: &mut SeriesStreamProperties, prev: &SeriesStreamProperties) {
    if target.tmdb.is_none() {
        target.tmdb = prev.tmdb;
    }
    target.copy_imdb_fields_from(prev);
    target.fill_genre_from(prev);
    if target.release_date.as_deref().is_none_or(str::is_empty)
        && prev.release_date.as_deref().is_some_and(|d| !d.is_empty())
    {
        target.release_date.clone_from(&prev.release_date);
    }
}

/// Updates metadata for a single Series (Info + Episodes Probe) and persists it.
///
/// # Arguments
/// * `save` - If true, persists changes to the input database immediately (Instant strategy).
///   If false, returns the properties so the caller can batch persist them (Bundled strategy).
/// * `fetch_info` - If true, fetches details from Provider API. If false, uses existing/dummy data.
/// * `resolve_missing_facts` - If true, resolves missing TMDB/date/genre facts from available titles.
/// * `db_query` - Optional pre-opened DB handle to avoid re-opening file.
/// * `plugins` - runs `enrich-metadata` after the provider fetch and the TMDB fact patch and before
///   persistence, non-fatally (see `enrich_resolved_metadata`). Both callers reach it through the
///   `MaintenanceGate`: `playlist_resolve` skips inputs in maintenance (`target.rs`) and the background
///   worker requeues them (`task_processing.rs`).
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
pub async fn update_series_metadata<P: PluginHost>(
    plugins: &P,
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    tmdb_client: &reqwest::Client,
    input: &ConfigInput,
    id: ProviderIdType,
    active_provider: &Arc<ActiveProviderManager>,
    active_handle: Option<&ProviderHandle>,
    playlist_title: Option<&str>,
    save: bool,
    fetch_info: bool,
    resolve_missing_facts: bool,
    resolve_tmdb_rating: bool,
    do_probe: bool,
    probe_settings: SeriesProbeSettings,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
    tmdb_and_date_present_out: Option<&AtomicBool>,
    probe_pending_out: Option<&AtomicBool>,
) -> Result<Option<SeriesStreamProperties>, TuliproxError> {
    let storage_dir = &app_config.config.load().storage_dir;
    let storage_path = get_input_storage_path(&input.name, storage_dir)
        .await
        .map_err(|e| TuliproxError::Io(format!("Storage path error: {e}")))?;

    if input.has_flag(ConfigInputFlags::SkipSeries) {
        return Ok(None);
    }

    let series_id_opt = if let ProviderIdType::Id(vid) = id { Some(vid) } else { None };
    let display_id = series_id_opt.map_or_else(|| "StringID".to_string(), |v| v.to_string());
    let (existing_item, mut properties, fetched_new, mut properties_updated) = load_or_fetch_series_properties(
        app_config,
        client,
        route,
        input,
        &storage_path,
        series_id_opt,
        playlist_title,
        &display_id,
        fetch_info,
        db_query,
    )
    .await?;

    // Xtream's legacy ResolveTmdb input flag currently gates missing identity/temporal fact enrichment.
    let has_resolve_tmdb = input.has_flag(ConfigInputFlags::ResolveTmdb);
    if resolve_series_missing_facts(
        app_config,
        tmdb_client,
        &mut properties,
        playlist_title,
        existing_item.as_ref(),
        &display_id,
        has_resolve_tmdb,
        resolve_missing_facts,
        resolve_tmdb_rating,
    )
    .await
    {
        properties_updated = true;
    }

    properties_updated |= enrich_and_report_series_facts(
        plugins,
        input,
        &id,
        playlist_title,
        existing_item.as_ref(),
        &mut properties,
        fetch_info || resolve_missing_facts || resolve_tmdb_rating,
        resolve_tmdb_rating,
        resolve_missing_facts && has_resolve_tmdb,
        tmdb_and_date_present_out,
    )
    .await;

    let mut probe_failure: Option<ProbeFailureKind> = None;
    let mut probe_pending = false;
    if do_probe && app_config.is_ffprobe_enabled().await {
        let (updated, failure, pending) = probe_series_episodes(
            app_config,
            client,
            route,
            input,
            active_provider,
            active_handle,
            probe_settings,
            &display_id,
            &mut properties,
        )
        .await?;
        properties_updated |= updated;
        probe_failure = failure;
        probe_pending = pending;
    }

    if let Some(out) = probe_pending_out {
        out.store(probe_pending, Ordering::Relaxed);
    }

    let probe_only_unresolved =
        do_probe && !fetch_info && !resolve_missing_facts && !properties_updated && !fetched_new;
    probe_only_unresolved_error(probe_only_unresolved, probe_failure, "Series", &display_id)?;

    persist_series_metadata_if_needed(
        app_config,
        &storage_path,
        &input.name,
        series_id_opt,
        properties,
        properties_updated || fetched_new,
        save,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn load_or_fetch_series_properties(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    storage_path: &Path,
    series_id_opt: Option<u32>,
    playlist_title: Option<&str>,
    display_id: &str,
    fetch_info: bool,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
) -> Result<(Option<XtreamPlaylistItem>, SeriesStreamProperties, bool, bool), TuliproxError> {
    let (existing_item, mut props) =
        load_series_metadata_state(app_config, storage_path, series_id_opt, db_query).await;
    let mut fetched_new = false;
    let mut properties_updated = false;
    let should_fetch_info = fetch_info && props.as_ref().is_none_or(|p| p.details.is_none());
    if should_fetch_info {
        if let Some(series_id) = series_id_opt {
            if let Some(fetched) = fetch_series_provider_info(
                app_config,
                client,
                route,
                input,
                series_id,
                display_id,
                existing_item.as_ref(),
                props.as_ref(),
            )
            .await?
            {
                props = Some(fetched);
                fetched_new = true;
                properties_updated = true;
            }
        }
    }
    let properties =
        ensure_series_properties(props, playlist_title, existing_item.as_ref(), series_id_opt, display_id)?;
    Ok((existing_item, properties, fetched_new, properties_updated))
}

#[allow(clippy::too_many_arguments)]
async fn enrich_and_report_series_facts<P: PluginHost>(
    plugins: &P,
    input: &ConfigInput,
    id: &ProviderIdType,
    playlist_title: Option<&str>,
    existing_item: Option<&XtreamPlaylistItem>,
    properties: &mut SeriesStreamProperties,
    run_plugin: bool,
    resolve_tmdb_rating: bool,
    expect_genre: bool,
    tmdb_and_date_present_out: Option<&AtomicBool>,
) -> bool {
    let mut updated = false;
    if run_plugin {
        let title = playlist_title.map_or_else(|| properties.name.to_string(), ToString::to_string);
        let item = metadata_hook_item(input, XtreamCluster::Series, id, &title, existing_item);
        if enrich_resolved_metadata(plugins, &input.name, &item, properties).await {
            updated = true;
        }
    }
    if let Some(out) = tmdb_and_date_present_out {
        let has_tmdb = properties.tmdb.is_some();
        let has_date = properties.release_date.is_some();
        let has_rating = !resolve_tmdb_rating || properties.tmdb_rating.is_some();
        let has_genre = !expect_genre || properties.filled_genre().is_some();
        out.store(has_tmdb && has_date && has_rating && has_genre, Ordering::Relaxed);
    }
    updated
}

async fn persist_series_metadata_if_needed(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    input_name: &str,
    series_id_opt: Option<u32>,
    properties: SeriesStreamProperties,
    changed: bool,
    save: bool,
) -> Result<Option<SeriesStreamProperties>, TuliproxError> {
    if !changed {
        return Ok(None);
    }
    if save {
        if let Some(series_id) = series_id_opt {
            persists_input_series_info(
                app_config,
                storage_path,
                XtreamCluster::Series,
                input_name,
                series_id,
                &properties,
            )
            .await
            .map_err(|e| TuliproxError::Config(format!("Persist error: {e}")))?;

            debug_if_enabled!("Successfully updated Series metadata for ID {}", series_id);
        }
    }
    Ok(Some(properties))
}

async fn load_series_metadata_state(
    app_config: &AppConfig,
    storage_path: &Path,
    series_id_opt: Option<u32>,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
) -> (Option<XtreamPlaylistItem>, Option<SeriesStreamProperties>) {
    let Some(series_id) = series_id_opt else {
        return (None, None);
    };
    let Some(item) =
        load_existing_xtream_item(app_config, storage_path, XtreamCluster::Series, series_id, db_query, "Series", true)
            .await
    else {
        return (None, None);
    };
    let props = if let Some(StreamProperties::Series(p)) = item.additional_properties.as_ref() {
        Some(*p.clone())
    } else {
        None
    };
    (Some(item), props)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_series_provider_info(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    series_id: u32,
    display_id: &str,
    existing_item: Option<&XtreamPlaylistItem>,
    prev_props: Option<&SeriesStreamProperties>,
) -> Result<Option<SeriesStreamProperties>, TuliproxError> {
    let info_url = xtream::get_xtream_player_api_info_url(input, XtreamCluster::Series, series_id)
        .ok_or_else(|| TuliproxError::Config("Failed to build info URL".to_string()))?;

    let input_source = InputSource::for_request_url(input, info_url, None)?.with_route(route);
    let content = xtream::get_xtream_stream_info_content(app_config, client, &input_source, true)
        .await
        .map_err(|e| TuliproxError::Config(format!("{e}")))?;

    if content.is_empty() {
        debug!("Series {display_id}: provider returned empty content for info fetch");
        return Ok(None);
    }

    let canonical_series_id = existing_item.map_or(series_id, |item| item.get_virtual_id().get());
    match series_properties_from_provider_info(&content, canonical_series_id) {
        Ok(mut series_properties) => {
            if let Some(prev) = prev_props {
                merge_existing_series_facts(&mut series_properties, prev);
            }
            debug!("Series {display_id}: building props from info using canonical series id {canonical_series_id}");
            Ok(Some(series_properties))
        }
        Err(message) => Err(TuliproxError::Config(format!("Series {display_id}: {message}"))),
    }
}

fn ensure_series_properties(
    props: Option<SeriesStreamProperties>,
    playlist_title: Option<&str>,
    existing_item: Option<&XtreamPlaylistItem>,
    series_id_opt: Option<u32>,
    display_id: &str,
) -> Result<SeriesStreamProperties, TuliproxError> {
    if let Some(properties) = props {
        return Ok(properties);
    }
    if let Some(title) = playlist_title.or_else(|| existing_item.map(|i| i.title.as_ref())) {
        Ok(SeriesStreamProperties { name: title.into(), series_id: series_id_opt.unwrap_or(0), ..Default::default() })
    } else {
        Err(TuliproxError::Config(format!("No Series properties available and no title found for {display_id}")))
    }
}

#[allow(clippy::too_many_arguments)]
async fn resolve_series_missing_facts(
    app_config: &AppConfig,
    tmdb_client: &reqwest::Client,
    properties: &mut SeriesStreamProperties,
    playlist_title: Option<&str>,
    existing_item: Option<&XtreamPlaylistItem>,
    display_id: &str,
    has_resolve_tmdb: bool,
    resolve_missing_facts: bool,
    resolve_tmdb_rating: bool,
) -> bool {
    let missing_fact_policy = MissingFactEnrichmentPolicy::fill_missing(resolve_missing_facts && has_resolve_tmdb)
        .with_tmdb_rating(resolve_tmdb_rating && has_resolve_tmdb);

    let title_candidate = playlist_title.or_else(|| existing_item.map(|i| i.title.as_ref()));
    let has_title_candidate = title_candidate.is_some_and(|title| !title.is_empty()) || !properties.name.is_empty();
    let missing_tmdb = properties.tmdb.is_none();
    let missing_date = properties.release_date.is_none();
    let missing_tmdb_rating = properties.tmdb_rating.is_none();
    let missing_genre = properties.filled_genre().is_none();

    if !missing_fact_policy
        .should_resolve_missing_facts(missing_tmdb || missing_date || missing_genre, missing_tmdb_rating)
        || !has_title_candidate
    {
        return false;
    }

    let mut updated = false;
    if missing_fact_policy.should_try_parsed_title_supplier(missing_date) {
        let local_patch = {
            let candidates = [title_candidate, (!properties.name.is_empty()).then_some(properties.name.as_ref())];
            series_fact_patch_from_title_candidates(properties, candidates.into_iter().flatten())
        };
        if let Some((title, year, patch)) = local_patch {
            debug_if_enabled!("Parsed local year for Series '{}': {}", title, year);
            if apply_fact_patch_to_series(properties, &patch) {
                updated = true;
            }
        }
    }

    let still_missing_date = properties.release_date.is_none();
    if missing_fact_policy
        .should_try_tmdb_supplier(missing_tmdb || still_missing_date || missing_genre, missing_tmdb_rating)
    {
        let config = app_config.config.load();
        let meta_resolver = build_metadata_resolver(&config, tmdb_client);
        let mut meta = None;
        let mut tried_title = false;

        if let Some(title) = title_candidate {
            if !title.is_empty() {
                trace!("Resolving TMDB for Series using Playlist Title '{title}' (ID: {display_id})...");
                meta = meta_resolver.resolve_from_title(title, properties.tmdb, false, true).await;
                tried_title = true;
            }
        }

        if (meta.is_none() || (meta.as_ref().is_some_and(|m| m.tmdb_id().is_none()))) && !properties.name.is_empty() {
            let title_already_tried = if let Some(t) = title_candidate { t == properties.name.as_ref() } else { false };
            if !tried_title || !title_already_tried {
                debug!("Fallback to API Name '{}'...", properties.name);
                meta = meta_resolver.resolve_from_title(&properties.name, properties.tmdb, false, true).await;
            }
        }

        if let Some(m) = meta {
            let patch = series_fact_patch_from_metadata(properties, &m);
            if apply_fact_patch_to_series(properties, &patch) {
                updated = true;
                let id_display = properties.tmdb.map_or("None".to_string(), |id| id.to_string());
                debug_if_enabled!("Resolved TMDB for Series ID {}: {}", display_id, id_display);
            }
        }
    }

    updated
}

#[allow(clippy::too_many_arguments)]
async fn probe_series_episodes(
    app_config: &AppConfig,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    active_provider: &Arc<ActiveProviderManager>,
    active_handle: Option<&ProviderHandle>,
    probe_settings: SeriesProbeSettings,
    display_id: &str,
    properties: &mut SeriesStreamProperties,
) -> Result<(bool, Option<ProbeFailureKind>, bool), TuliproxError> {
    let Some(details) = properties.details.as_mut() else {
        debug!("Series probe skipped for ID {display_id} (no series details available)");
        return Ok((false, None, false));
    };
    let Some(episodes) = details.episodes.as_mut() else {
        debug!("Series probe skipped for ID {display_id} (no episode details available)");
        return Ok((false, None, false));
    };

    let config = app_config.config.load();
    let probe_priority =
        config.metadata_update.as_ref().map_or(default_probe_user_priority(), |cfg| cfg.probe.user_priority);
    let user_agent = config.default_user_agent.clone();

    let mut probed_count = 0;
    let mut missing_any = false;
    let mut properties_updated = false;
    let mut probe_failure: Option<ProbeFailureKind> = None;
    let mut probe_pending = false;

    for ep in episodes {
        let missing_video = !MediaQuality::is_valid_media_info(ep.video.as_deref());
        let missing_audio = !MediaQuality::is_valid_media_info(ep.audio.as_deref());
        if !missing_video && !missing_audio {
            continue;
        }
        missing_any = true;

        let temp_handle = acquire_probe_handle(active_handle, active_provider, &input.name, probe_priority);
        if active_handle.is_some() || temp_handle.is_some() {
            let outcome = probe_single_series_episode(
                client,
                &config,
                route,
                input,
                ep,
                missing_video,
                missing_audio,
                user_agent.as_deref(),
                probe_settings,
                temp_handle.as_ref().and_then(super::ProbeHandleGuard::handle),
                active_handle,
            )
            .await?;
            match outcome {
                EpisodeProbeOutcome::Skipped { failure, pending } => {
                    if let Some(kind) = failure {
                        if probe_failure.is_none() {
                            probe_failure = Some(kind);
                        }
                    }
                    probe_pending |= pending;
                }
                EpisodeProbeOutcome::Probed(ProbeUrlOutcome::Success(_quality, raw_video, raw_audio, _stats)) => {
                    if let Some(v) = raw_video {
                        ep.video = Some(v.to_string().into());
                        properties_updated = true;
                    }
                    if let Some(a) = raw_audio {
                        ep.audio = Some(a.to_string().into());
                        properties_updated = true;
                    }
                    probed_count += 1;
                }
                EpisodeProbeOutcome::Probed(ProbeUrlOutcome::Failed(kind)) => {
                    record_probe_failure(kind, &mut probe_failure, &mut probe_pending);
                }
            }
        } else {
            probe_pending = true;
            warn!("Skipping probe for series episode {} due to connection limits", ep.title);
        }

        if let Some(guard) = temp_handle {
            guard.release();
        }
    }

    if probed_count > 0 {
        info!("Probed {probed_count} episodes for Series ID {display_id}");
    } else if !missing_any {
        debug!("Series probe skipped for ID {display_id} (all episodes already have A/V details)");
    }

    Ok((properties_updated, probe_failure, probe_pending))
}

enum EpisodeProbeOutcome {
    Skipped { failure: Option<ProbeFailureKind>, pending: bool },
    Probed(ProbeUrlOutcome),
}

#[allow(clippy::too_many_arguments)]
async fn probe_single_series_episode(
    client: &reqwest::Client,
    config: &tuliprox_core::model::Config,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    ep: &SeriesStreamDetailEpisodeProperties,
    missing_video: bool,
    missing_audio: bool,
    user_agent: Option<&str>,
    probe_settings: SeriesProbeSettings,
    acquired_handle: Option<&ProviderHandle>,
    active_handle: Option<&ProviderHandle>,
) -> Result<EpisodeProbeOutcome, TuliproxError> {
    let input_url = input.url.as_str();
    let input_username = input.username.as_deref().unwrap_or("");
    let input_password = input.password.as_deref().unwrap_or("");
    let episode_url = create_xtream_series_episode_url(input_url, input_username, input_password, ep);
    let probe_url = match input.resolve_url(&episode_url) {
        Ok(url) => url,
        Err(err) => {
            let pending = if err.kind() == shared::error::ErrorKind::ConfigInput {
                debug!(
                    "Provider config resolution failed for series episode '{}' (S{}E{}): {err}",
                    ep.title, ep.season, ep.episode_num
                );
                false
            } else {
                warn!(
                    "Failed to resolve probe URL for series episode '{}' (S{}E{}): {err}",
                    ep.title, ep.season, ep.episode_num
                );
                true
            };
            return Ok(EpisodeProbeOutcome::Skipped { failure: Some(ProbeFailureKind::Other), pending });
        }
    };

    if !is_supported_probe_url(probe_url.as_ref()) {
        debug!(
            "Skipping unsupported series probe for episode '{}' (S{}E{}): {}",
            ep.title,
            ep.season,
            ep.episode_num,
            probe_url.as_ref()
        );
        return Ok(EpisodeProbeOutcome::Skipped { failure: None, pending: false });
    }

    let missing_reason = if missing_video && missing_audio {
        "video/audio"
    } else if missing_video {
        "video"
    } else {
        "audio"
    };
    debug!("Probing Series Episode '{}' (S{}E{}) - Missing {}", ep.title, ep.season, ep.episode_num, missing_reason);

    let cancel_token = select_cancel_token(acquired_handle, active_handle);
    let probe_params = ProbeParams {
        url: probe_url.as_ref(),
        user_agent,
        analyze_duration: probe_settings.analyze_duration_micros,
        probe_size: probe_settings.probe_size_bytes,
        timeout_secs: probe_settings.timeout_secs,
    };
    let outcome = execute_xtream_probe(client, config, route, &probe_params, cancel_token).await?;
    Ok(EpisodeProbeOutcome::Probed(outcome))
}

impl EnrichableMetadata for SeriesStreamProperties {
    fn restore_identity(&mut self, original: &Self) {
        self.series_id = original.series_id;
        self.category_id = original.category_id;
    }

    fn plugin_fingerprint(&self) -> Option<&str> { self.plugin_fingerprint.as_deref() }

    fn set_plugin_fingerprint(&mut self, fingerprint: Option<String>) -> bool {
        let fingerprint: Option<Arc<str>> = fingerprint.map(Arc::from);
        std::mem::replace(&mut self.plugin_fingerprint, fingerprint.clone()) != fingerprint
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{
        model::{PlaylistItemHeader, XtreamCluster},
        utils::Internable,
    };

    /// A provider `get_series_info` answer that carries the release date under `key`.
    fn provider_series_info(key: Option<&str>) -> String {
        let mut info = serde_json::json!({ "name": "The Show" });
        if let Some(key) = key {
            info[key] = serde_json::json!("2020-01-10");
        }
        serde_json::json!({ "seasons": [], "info": info, "episodes": [] }).to_string()
    }

    #[test]
    fn a_provider_release_date_reaches_the_series_properties() {
        for key in ["release_date", "releaseDate", "releasedate"] {
            let properties = series_properties_from_provider_info(&provider_series_info(Some(key)), 77)
                .expect("provider answer parses into series properties");
            assert_eq!(properties.release_date.as_deref(), Some("2020-01-10"), "{key}");
        }
    }

    #[test]
    fn a_series_without_a_provider_release_date_still_parses() {
        let properties = series_properties_from_provider_info(&provider_series_info(None), 77)
            .expect("provider answer parses into series properties");

        assert_eq!(properties.release_date.as_deref(), Some(""));
    }

    #[test]
    fn a_numeric_provider_release_date_reaches_the_series_properties() {
        let content = serde_json::json!({
            "seasons": [],
            "info": { "name": "The Show", "release_date": 2020 },
            "episodes": [],
        })
        .to_string();

        let properties = series_properties_from_provider_info(&content, 77).expect("provider answer parses");

        assert_eq!(properties.release_date.as_deref(), Some("2020"));
    }

    #[test]
    fn an_empty_release_date_does_not_hide_a_filled_provider_releasedate() {
        let content = serde_json::json!({
            "seasons": [],
            "info": { "name": "The Show", "release_date": "", "releasedate": "2020-01-10" },
            "episodes": [],
        })
        .to_string();

        let properties = series_properties_from_provider_info(&content, 77).expect("provider answer parses");

        assert_eq!(properties.release_date.as_deref(), Some("2020-01-10"));
    }

    #[test]
    fn apply_resolved_series_properties_preserves_in_memory_imdb_fields() {
        let mut pli = PlaylistItem {
            header: PlaylistItemHeader {
                title: "Series".intern(),
                xtream_cluster: XtreamCluster::Series,
                additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                    imdb: Some(7_654_321),
                    imdb_rating: Some(9.0),
                    imdb_votes: Some(50_000),
                    effective_rating: Some(9.0),
                    rating: 8.0,
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        let updated_props = SeriesStreamProperties {
            imdb: None,
            imdb_rating: None,
            imdb_votes: None,
            effective_rating: None,
            rating: 8.5,
            series_id: 99,
            ..Default::default()
        };

        apply_resolved_series_properties(&mut pli, &updated_props);

        // updated_props itself is not modified
        assert_eq!(updated_props.imdb, None);
        assert_eq!(updated_props.effective_rating, None);

        // pli has updated fields, but keeps IMDb fields from current in-memory properties
        let StreamProperties::Series(saved) = pli.header.additional_properties.as_ref().unwrap() else {
            panic!("expected series properties");
        };
        assert_eq!(saved.series_id, 99);
        assert_eq!(saved.imdb, Some(7_654_321));
        assert_eq!(saved.imdb_rating, Some(9.0));
        assert_eq!(saved.imdb_votes, Some(50_000));
        assert_eq!(saved.effective_rating, Some(9.0));
        assert_eq!(saved.rating, 8.5);
    }

    #[test]
    fn series_properties_from_provider_info_respects_variants_fallback_and_numeric_dates() {
        for payload in [
            r#"{
                "seasons": [{"season_number": 1, "name": "S1", "releaseDate": "2011-04-01"}],
                "info": {"name": "Show", "tmdb_id": "1399", "release_date": "", "releaseDate": "2011-04-17"},
                "episodes": {"1": [{"id": 101, "episode_num": 1, "season": 1, "title": "Pilot", "container_extension": "mkv", "info": {"releasedate": "2011-04-17"}}]}
            }"#,
            r#"{
                "seasons": [{"season_number": 1, "name": "S1", "releaseDate": "2011-04-01"}],
                "info": {"name": "Show", "tmdb_id": "1399", "release_date": "   ", "releasedate": "2011-04-17"},
                "episodes": {"1": [{"id": 101, "episode_num": 1, "season": 1, "title": "Pilot", "container_extension": "mkv", "info": {"releasedate": "2011-04-17"}}]}
            }"#,
        ] {
            let props = series_properties_from_provider_info(payload, 77).expect("fallback series info parses");
            assert_eq!(props.tmdb, Some(1399));
            assert_eq!(props.release_date.as_deref(), Some("2011-04-17"));
            let details = props.details.expect("details present");
            assert_eq!(details.year, Some(2011));
            assert_eq!(details.seasons.expect("seasons")[0].air_date.as_deref(), Some("2011-04-01"));
            assert_eq!(details.episodes.expect("episodes")[0].release_date.as_ref(), "2011-04-17");
        }

        let numeric_date = r#"{
            "info": {"name": "Numeric Show", "release_date": 2020},
            "episodes": {}
        }"#;
        let props = series_properties_from_provider_info(numeric_date, 78).expect("numeric series date parses");
        assert_eq!(props.release_date.as_deref(), Some("2020"));
        assert_eq!(props.details.expect("details present").year, Some(2020));
    }

    #[test]
    fn series_properties_from_provider_info_handles_non_scalar_release_dates() {
        let array_fallback = r#"{
            "info": {"name": "Array Date Show", "release_date": [], "releaseDate": "2022-05-01"},
            "episodes": {
                "1": [
                    {
                        "id": 201,
                        "episode_num": 1,
                        "title": "Ep1",
                        "container_extension": "mkv",
                        "info": {"air_date": {}, "releasedate": "2022-05-01"}
                    }
                ]
            }
        }"#;
        let props = series_properties_from_provider_info(array_fallback, 79).expect("array date falls back");
        assert_eq!(props.release_date.as_deref(), Some("2022-05-01"));
        let details = props.details.expect("details present");
        let episodes = details.episodes.expect("episodes present");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].release_date.as_ref(), "2022-05-01");

        for invalid in ["[]", "{}", "false"] {
            let payload = format!(
                r#"{{"info": {{"name": "Non-Scalar Show", "release_date": {invalid}}}, "episodes": {{"1": [{{"id": 202, "episode_num": 1, "title": "Ep1", "container_extension": "mkv", "info": {{"air_date": {invalid}}}}}]}}}}"#
            );
            let parsed = series_properties_from_provider_info(&payload, 80)
                .expect("non-scalar release_date without fallback still decodes series");
            assert_eq!(parsed.release_date.as_deref(), Some(""));
            let ep = parsed.details.expect("details present").episodes.expect("episodes present");
            assert_eq!(ep.len(), 1);
            assert_eq!(ep[0].release_date.as_ref(), "");
        }
    }

    #[test]
    fn check_resolve_tmdb_queues_tmdb_rating_only_when_enabled_and_missing() {
        let mut opts = ResolveOptions::default();
        opts.flags.set(ResolveOptionsFlags::TmdbMissing);

        let make_series_item = |tmdb_rating: Option<f32>| PlaylistItem {
            header: shared::model::PlaylistItemHeader {
                title: "Breaking Bad".into(),
                xtream_cluster: XtreamCluster::Series,
                item_type: shared::model::PlaylistItemType::SeriesInfo,
                additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                    name: "Breaking Bad".into(),
                    tmdb: Some(1396),
                    release_date: Some("2008-01-20".into()),
                    genre: Some("Drama".into()),
                    tmdb_rating,
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        let item_missing = make_series_item(None);
        let mut reasons = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, true, true, &item_missing, &mut reasons);
        assert!(!reasons.contains(ResolveReason::Tmdb));
        assert!(!reasons.contains(ResolveReason::Date));
        assert!(reasons.contains(ResolveReason::TmdbRating));

        let mut reasons_disabled = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, true, false, &item_missing, &mut reasons_disabled);
        assert!(reasons_disabled.is_empty());

        let item_present = make_series_item(Some(8.9));
        let mut reasons_present = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, true, true, &item_present, &mut reasons_present);
        assert!(reasons_present.is_empty());
    }

    #[test]
    fn merge_existing_series_facts_preserves_tmdb_rating_and_missing_facts() {
        let prev = SeriesStreamProperties {
            imdb: Some(903_747),
            imdb_rating: Some(9.5),
            imdb_votes: Some(2_300_000),
            effective_rating: Some(9.5),
            tmdb: Some(1396),
            release_date: Some("2008-01-20".into()),
            tmdb_rating: Some(8.9),
            ..Default::default()
        };
        let mut fetched = SeriesStreamProperties {
            name: "Breaking Bad".into(),
            series_id: 77,
            release_date: Some("".into()),
            ..Default::default()
        };

        merge_existing_series_facts(&mut fetched, &prev);

        assert_eq!(fetched.tmdb_rating, Some(8.9));
        assert_eq!(fetched.tmdb, Some(1396));
        assert_eq!(fetched.release_date.as_deref(), Some("2008-01-20"));
        assert_eq!(fetched.imdb, Some(903_747));
        assert_eq!(fetched.effective_rating, Some(9.5));
    }

    #[test]
    fn check_resolve_tmdb_queues_genre_only_when_enabled_and_missing() {
        let mut opts = ResolveOptions::default();
        opts.flags.set(ResolveOptionsFlags::TmdbMissing);

        let make_item = |genre: Option<Arc<str>>| PlaylistItem {
            header: shared::model::PlaylistItemHeader {
                title: "Breaking Bad".into(),
                xtream_cluster: XtreamCluster::Series,
                item_type: shared::model::PlaylistItemType::SeriesInfo,
                additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                    name: "Breaking Bad".into(),
                    tmdb: Some(1396),
                    release_date: Some("2008-01-20".into()),
                    genre,
                    tmdb_rating: Some(8.9),
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        // Missing genre queues a TMDB lookup on its own, like a missing date.
        let mut reasons = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, true, true, &make_item(None), &mut reasons);
        assert!(reasons.contains(ResolveReason::Genre));
        assert!(reasons.has_tmdb_reason());
        assert!(!reasons.contains(ResolveReason::Tmdb));
        assert!(!reasons.contains(ResolveReason::Date));
        assert!(!reasons.contains(ResolveReason::TmdbRating));
        assert!(!reasons.contains(ResolveReason::Info));

        // Blank genre counts as missing.
        let mut blank_reasons = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, true, true, &make_item(Some("".into())), &mut blank_reasons);
        assert!(blank_reasons.contains(ResolveReason::Genre));

        // Present genre queues nothing, so no second lookup happens.
        let mut present_reasons = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, true, true, &make_item(Some("Drama".into())), &mut present_reasons);
        assert!(present_reasons.is_empty());

        // Without resolve_tmdb nothing is queued.
        let mut disabled_reasons = ResolveReasonSet::new();
        check_resolve_tmdb(&opts, false, true, &make_item(None), &mut disabled_reasons);
        assert!(disabled_reasons.is_empty());
    }

    #[test]
    fn merge_existing_series_facts_preserves_genre_when_fetched_blank() {
        let prev =
            SeriesStreamProperties { tmdb: Some(1396), genre: Some("Drama, Crime".into()), ..Default::default() };
        let mut fetched = SeriesStreamProperties {
            name: "Breaking Bad".into(),
            series_id: 77,
            genre: Some("".into()),
            ..Default::default()
        };

        merge_existing_series_facts(&mut fetched, &prev);

        assert_eq!(fetched.genre.as_deref(), Some("Drama, Crime"));
        assert_eq!(fetched.tmdb, Some(1396));

        // A genre the provider sends later wins over the filled one.
        let mut fetched_with_genre = SeriesStreamProperties {
            name: "Breaking Bad".into(),
            series_id: 77,
            tmdb: Some(1396),
            genre: Some("Comedy".into()),
            ..Default::default()
        };
        merge_existing_series_facts(&mut fetched_with_genre, &prev);
        assert_eq!(fetched_with_genre.genre.as_deref(), Some("Comedy"));
    }
}

#[cfg(test)]
mod update_series_metadata_tests {
    use super::*;
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::model::{
        ConfigInputOptionsDto, ConfigPaths, HookCtx, InputFetchMethod, InputType, NoPlugins, PlaylistItemHeader,
        PluginHook,
    };
    use std::sync::atomic::AtomicUsize;
    use tempfile::tempdir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tuliprox_core::{
        model::{Config, ConfigInputOptions, MediaToolCapabilities, SourcesConfig},
        utils::FileLockManager,
    };
    use tuliprox_repository::persist_input_xtream_playlist;
    use tuliprox_session::{ConnectionKind, EventManager};

    fn test_app_config(storage_dir: &std::path::Path, input: Arc<ConfigInput>) -> Arc<AppConfig> {
        let mut metadata_update = MetadataUpdateConfig::default();
        metadata_update.ffprobe.enabled = true;
        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            metadata_update: Some(metadata_update),
            ..Config::default()
        };
        let sources = SourcesConfig { inputs: vec![input], ..SourcesConfig::default() };
        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(config)),
            sources: Arc::new(ArcSwap::from_pointee(sources)),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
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
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        })
    }

    fn test_input(url: &str, flags: &[ConfigInputFlags]) -> ConfigInput {
        let mut options = ConfigInputOptions::from(&ConfigInputOptionsDto::default());
        for flag in flags {
            options.flags.set(*flag);
        }
        ConfigInput {
            id: 1,
            name: "series_input".into(),
            input_type: InputType::Xtream,
            url: url.to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            enabled: true,
            max_connections: 1,
            method: InputFetchMethod::default(),
            options: Some(options),
            ..ConfigInput::default()
        }
    }

    async fn spawn_single_response_server(body: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut chunk).await.expect("read request");
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(resp.as_bytes()).await.expect("write response");
        });
        (format!("http://{addr}"), task)
    }

    #[derive(Clone)]
    struct SeriesEnrichSpy {
        calls: Arc<AtomicUsize>,
    }

    #[allow(clippy::unused_async_trait_impl)]
    impl PluginHost for SeriesEnrichSpy {
        fn wants(&self, hook: PluginHook, _target: &str) -> bool { hook == PluginHook::EnrichMetadata }

        async fn enrich_metadata(
            &self,
            _ctx: &HookCtx<'_>,
            _item: &PlaylistItem,
            metadata_json: &str,
            _report: &mut PluginRunReport,
        ) -> Option<String> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut props: SeriesStreamProperties = serde_json::from_str(metadata_json).ok()?;
            props.plot = Some("Plugin plot".into());
            serde_json::to_string(&props).ok()
        }
    }

    #[tokio::test]
    async fn update_series_metadata_skip_series_flag_returns_none() {
        let dir = tempdir().expect("tempdir");
        let input = Arc::new(test_input("http://127.0.0.1:1", &[ConfigInputFlags::SkipSeries]));
        let app_config = test_app_config(dir.path(), Arc::clone(&input));
        let active_provider = Arc::new(ActiveProviderManager::new(&app_config, &Arc::new(EventManager::new())));
        let client = reqwest::Client::new();

        let result = update_series_metadata(
            &NoPlugins,
            &app_config,
            &client,
            None,
            &client,
            &input,
            ProviderIdType::Id(77),
            &active_provider,
            None,
            Some("Show"),
            false,
            true,
            true,
            false,
            false,
            SeriesProbeSettings::from_metadata_update(None),
            None,
            None,
            None,
        )
        .await
        .expect("skip flag should succeed");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn update_series_metadata_errors_when_no_props_and_no_title() {
        let dir = tempdir().expect("tempdir");
        let input = Arc::new(test_input("http://127.0.0.1:1", &[]));
        let app_config = test_app_config(dir.path(), Arc::clone(&input));
        let active_provider = Arc::new(ActiveProviderManager::new(&app_config, &Arc::new(EventManager::new())));
        let client = reqwest::Client::new();

        let err = update_series_metadata(
            &NoPlugins,
            &app_config,
            &client,
            None,
            &client,
            &input,
            ProviderIdType::Id(77),
            &active_provider,
            None,
            None,
            false,
            false,
            false,
            false,
            false,
            SeriesProbeSettings::from_metadata_update(None),
            None,
            None,
            None,
        )
        .await
        .expect_err("missing props and title should error");
        assert!(err.to_string().contains("No Series properties available and no title found for 77"));
    }

    async fn seed_series_item(
        app_config: &Arc<AppConfig>,
        input: &ConfigInput,
        series_id: u32,
        title: &str,
        props: SeriesStreamProperties,
    ) {
        let storage_path =
            get_input_storage_path(&input.name, &app_config.config.load().storage_dir).await.expect("storage path");
        let id_str: Arc<str> = series_id.to_string().into();
        let seeded_group = PlaylistGroup {
            id: 1,
            title: "Series".into(),
            xtream_cluster: XtreamCluster::Series,
            channels: vec![PlaylistItem {
                header: PlaylistItemHeader {
                    id: Arc::clone(&id_str),
                    input_stream_id: id_str,
                    name: "The Show".into(),
                    title: title.into(),
                    group: "Series".into(),
                    input_name: Arc::clone(&input.name),
                    xtream_cluster: XtreamCluster::Series,
                    item_type: PlaylistItemType::SeriesInfo,
                    additional_properties: Some(StreamProperties::Series(Box::new(props))),
                    ..Default::default()
                },
            }],
        };
        let (_pl, persist_err) = persist_input_xtream_playlist(app_config, &storage_path, vec![seeded_group]).await;
        assert!(persist_err.is_none(), "seed persist failed: {persist_err:?}");
    }

    #[tokio::test]
    async fn update_series_metadata_fetches_info_merges_existing_resolves_local_year_and_persists() {
        let dir = tempdir().expect("tempdir");
        let body = serde_json::json!({
            "seasons": [],
            "info": { "name": "The Show", "genre": "", "release_date": "2021-01-01" },
            "episodes": {
                "1": [{
                    "id": 1001,
                    "episode_num": 1,
                    "season": 1,
                    "title": "Pilot",
                    "container_extension": "mkv",
                    "info": { "video": { "codec_name": "h264" }, "audio": { "codec_name": "aac" } }
                }]
            }
        })
        .to_string();
        let (base_url, server) = spawn_single_response_server(body).await;
        let input = Arc::new(test_input(&base_url, &[ConfigInputFlags::ResolveTmdb]));
        let app_config = test_app_config(dir.path(), Arc::clone(&input));

        // Seed existing series row with IMDb + genre facts that provider response lacks.
        let seeded_props = SeriesStreamProperties {
            name: "The Show".into(),
            series_id: 77,
            imdb: Some(555_111),
            genre: Some("Drama".into()),
            ..Default::default()
        };
        seed_series_item(&app_config, &input, 77, "The Show (2021)", seeded_props).await;

        let active_provider = Arc::new(ActiveProviderManager::new(&app_config, &Arc::new(EventManager::new())));
        let client = reqwest::Client::new();
        let spy = SeriesEnrichSpy { calls: Arc::new(AtomicUsize::new(0)) };
        let tmdb_and_date_present = AtomicBool::new(false);

        let updated = update_series_metadata(
            &spy,
            &app_config,
            &client,
            None,
            &client,
            &input,
            ProviderIdType::Id(77),
            &active_provider,
            None,
            Some("The Show (2021)"),
            true,
            true,
            true,
            false,
            false,
            SeriesProbeSettings::from_metadata_update(None),
            None,
            Some(&tmdb_and_date_present),
            None,
        )
        .await
        .expect("series update succeeds")
        .expect("properties updated");

        server.await.expect("server completes");
        assert_eq!(updated.imdb, Some(555_111));
        assert_eq!(updated.genre.as_deref(), Some("Drama"));
        assert_eq!(updated.release_date.as_deref(), Some("2021-01-01"));
        assert_eq!(updated.plot.as_deref(), Some("Plugin plot"));
        assert_eq!(spy.calls.load(Ordering::Relaxed), 1);
        assert!(!tmdb_and_date_present.load(Ordering::Relaxed), "tmdb id is still missing");

        // Probe-only pass reloads persisted details from disk, skips plugin, and returns Ok(None).
        let probe_pending = AtomicBool::new(true);
        let probe_only = update_series_metadata(
            &spy,
            &app_config,
            &client,
            None,
            &client,
            &input,
            ProviderIdType::Id(77),
            &active_provider,
            None,
            Some("The Show (2021)"),
            false,
            false,
            false,
            false,
            true,
            SeriesProbeSettings::from_metadata_update(None),
            None,
            None,
            Some(&probe_pending),
        )
        .await
        .expect("probe-only pass succeeds");

        assert!(probe_only.is_none());
        assert_eq!(spy.calls.load(Ordering::Relaxed), 1, "probe-only pass must skip enrich-metadata");
        assert!(!probe_pending.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn update_series_metadata_probe_only_sets_pending_when_connection_limit_reached() {
        let dir = tempdir().expect("tempdir");
        let input = Arc::new(test_input("http://127.0.0.1:1", &[]));
        let mut app_config = test_app_config(dir.path(), Arc::clone(&input));
        // The probe path runs only when ffprobe is available; pin it so the test does not depend on the host.
        Arc::get_mut(&mut app_config).expect("unique app config").media_tools =
            Arc::new(MediaToolCapabilities::with_available(false, true));
        let seeded_props = SeriesStreamProperties {
            name: "The Show".into(),
            series_id: 88,
            details: Some(shared::model::SeriesStreamDetailProperties {
                year: None,
                seasons: None,
                episodes: Some(vec![shared::model::SeriesStreamDetailEpisodeProperties {
                    id: 1002,
                    episode_num: 1,
                    season: 1,
                    title: "Pilot".into(),
                    container_extension: "mkv".into(),
                    ..Default::default()
                }]),
            }),
            ..Default::default()
        };
        seed_series_item(&app_config, &input, 88, "The Show", seeded_props).await;

        let active_provider = Arc::new(ActiveProviderManager::new(&app_config, &Arc::new(EventManager::new())));
        // Exhaust max_connections=1 so probe cannot acquire a connection.
        let addr: std::net::SocketAddr = "127.0.0.1:50001".parse().expect("socket addr");
        let held = active_provider
            .acquire_connection(&input.name, &addr, 0, ConnectionKind::Normal)
            .expect("acquire connection");

        let client = reqwest::Client::new();
        let probe_pending = AtomicBool::new(false);
        let result = update_series_metadata(
            &NoPlugins,
            &app_config,
            &client,
            None,
            &client,
            &input,
            ProviderIdType::Id(88),
            &active_provider,
            None,
            Some("The Show"),
            false,
            false,
            false,
            false,
            true,
            SeriesProbeSettings::from_metadata_update(None),
            None,
            None,
            Some(&probe_pending),
        )
        .await
        .expect("connection-limited probe skips without error");

        assert!(result.is_none());
        assert!(probe_pending.load(Ordering::Relaxed));
        active_provider.release_handle(&held);

        // Local year extraction fills release_date when dummy props lack a date.
        let local_input = Arc::new(test_input("http://127.0.0.1:1", &[ConfigInputFlags::ResolveTmdb]));
        let local_cfg = test_app_config(dir.path(), Arc::clone(&local_input));
        let local_provider = Arc::new(ActiveProviderManager::new(&local_cfg, &Arc::new(EventManager::new())));
        let local_updated = update_series_metadata(
            &NoPlugins,
            &local_cfg,
            &client,
            None,
            &client,
            &local_input,
            ProviderIdType::Id(999),
            &local_provider,
            None,
            Some("Local Show (2022)"),
            false,
            false,
            true,
            false,
            false,
            SeriesProbeSettings::from_metadata_update(None),
            None,
            None,
            None,
        )
        .await
        .expect("local year update succeeds")
        .expect("local year updated dummy props");
        assert_eq!(local_updated.release_date.as_deref(), Some("2022-01-01"));
    }
}
