use crate::{
    fetched_playlist::FetchedPlaylist,
    input_cache::resolve_input_storage_path,
    metadata_sink::MetadataUpdateSink,
    processor::{
        create_resolve_options_function_for_xtream_target, playlist::PlaylistProcessingContext,
        process_foreground_retry_once, select_cancel_token, ProbeHandleGuard, ResolveOptions, ResolveOptionsFlags,
        FOREGROUND_BATCH_SIZE as BATCH_SIZE, FOREGROUND_MIN_RETRY_DELAY_SECS,
        FOREGROUND_RETRY_BATCH_MAX_SIZE as RETRY_BATCH_MAX_SIZE,
    },
};
use log::{debug, error, info, log_enabled, trace, warn, Level};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Serialize};
use shared::{
    defaults::default_probe_user_priority,
    error::TuliproxError,
    foundation::ValueProvider,
    model::{
        EventSink, HookCtx, MediaQuality, PlaylistItem, PlaylistItemHeader, PlaylistItemType, PluginHook, PluginHost,
        PluginRunReport, StreamProperties, VideoStreamDetailProperties, VideoStreamProperties, XtreamCluster,
        XtreamPlaylistItem, XtreamVideoInfo,
    },
};
use std::{
    collections::HashSet,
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
        ffmpeg::{is_supported_probe_url, FfmpegExecutor, ProbeFailureKind, ProbeUrlOutcome},
        trace_if_enabled,
    },
};
use tuliprox_iptv::xtream;
use tuliprox_library::{
    library::{MediaMetadata, MetadataResolver, MetadataStorage},
    media_enrichment::{
        policy::MissingFactEnrichmentPolicy,
        xtream::{
            apply_fact_patch_to_video, distinct_non_empty_title_candidates, video_fact_patch_from_metadata,
            video_fact_patch_from_title_candidates,
        },
    },
};
use tuliprox_repository::{persist_input_vod_info, persist_input_vod_info_batch, xtream_get_file_path, BPlusTreeQuery};
use tuliprox_session::ActiveProviderManager;

create_resolve_options_function_for_xtream_target!(vod);

#[allow(clippy::too_many_lines)]
pub async fn playlist_resolve_vod<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    target: &ConfigTarget,
    errors: &mut Vec<TuliproxError>,
    provider_fpl: &mut FetchedPlaylist<'_>,
    fpl: &mut FetchedPlaylist<'_>,
) {
    // Skip-flag is the kill-switch: no resolve, no probe, no iteration.
    if fpl.input.has_flag(ConfigInputFlags::SkipVod) {
        return;
    }

    let resolve_options = get_resolve_vod_options(target, fpl);

    let app_config: &Arc<AppConfig> = &ctx.config;
    let do_probe = resolve_options.has_flag(ResolveOptionsFlags::Probe) && app_config.is_ffprobe_enabled().await;

    // Determine if we need to do anything
    if !resolve_options.has_flag(ResolveOptionsFlags::Resolve)
        && !do_probe
        && !resolve_options.has_flag(ResolveOptionsFlags::TmdbMissing)
    {
        return;
    }

    provider_fpl.source.release_resources(XtreamCluster::Video);

    playlist_resolve_vod_info(ctx, errors, fpl, resolve_options, do_probe).await;

    if provider_fpl.is_memory() {
        sync_resolved_vod_properties(provider_fpl, fpl);
    }

    if let Err(err) = provider_fpl.source.obtain_resources().await {
        errors.push(err);
    }
}

fn sync_resolved_vod_properties(provider_fpl: &mut FetchedPlaylist<'_>, processed_fpl: &mut FetchedPlaylist<'_>) {
    crate::processor::xtream::sync_resolved_xtream_properties(
        provider_fpl,
        processed_fpl,
        XtreamCluster::Video,
        PlaylistItemType::Video,
        |props| match props {
            StreamProperties::Video(v) => Some(v.as_ref()),
            _ => None,
        },
        StreamProperties::Video,
    );
}

pub(crate) fn apply_resolved_vod_properties(pli: &mut PlaylistItem, updated_props: &VideoStreamProperties) {
    let mut in_memory_props = updated_props.clone();
    if let Some(StreamProperties::Video(current)) = pli.header.additional_properties.as_ref() {
        in_memory_props.copy_imdb_fields_from(current);
        in_memory_props.fill_genre_from(current);
        if in_memory_props.year.is_none() {
            in_memory_props.year = current.year;
        }
    }
    pli.header.additional_properties = Some(StreamProperties::Video(Box::new(in_memory_props)));
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn playlist_resolve_vod_info<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    _errors: &mut Vec<TuliproxError>,
    fpl: &mut FetchedPlaylist<'_>,
    resolve_options: ResolveOptions,
    do_probe: bool,
) {
    let filter = vod_resolve_candidate;

    let resolve_tmdb_enabled = fpl.input.has_flag(ConfigInputFlags::ResolveTmdb);
    let resolve_tmdb_rating = resolve_tmdb_enabled
        && ctx.config.config.load().metadata_update.as_ref().is_some_and(MetadataUpdateConfig::resolves_tmdb_rating);

    if resolve_options.has_flag(ResolveOptionsFlags::Background) && ctx.metadata_manager.is_some() {
        queue_background_vod_info(
            ctx,
            fpl,
            filter,
            &resolve_options,
            do_probe,
            resolve_tmdb_enabled,
            resolve_tmdb_rating,
        );
    } else {
        process_immediate_vod_info(
            ctx,
            fpl,
            filter,
            resolve_options,
            do_probe,
            resolve_tmdb_enabled,
            resolve_tmdb_rating,
        )
        .await;
    }
}

/// Items the VOD resolve pipeline may enrich (provider info, TMDB,
/// probe). Music tracks share the video cluster for output, but they
/// never trigger movie metadata resolution: only plain `Video`
/// items qualify, exactly as before `LocalAudio` existed.
fn vod_resolve_candidate(pli: &PlaylistItem) -> bool {
    pli.header.xtream_cluster == XtreamCluster::Video && pli.header.item_type == PlaylistItemType::Video
}

fn video_properties_from_provider_info(
    content: &str,
    existing_item: Option<&XtreamPlaylistItem>,
) -> Result<VideoStreamProperties, serde_json::Error> {
    let info = serde_json::from_str::<XtreamVideoInfo>(content)?;
    Ok(if let Some(existing) = existing_item {
        let mut props = VideoStreamProperties::from_info(&info, existing);
        if let Some(StreamProperties::Video(stored)) = existing.additional_properties.as_ref() {
            props.fill_genre_from(stored);
        }
        props
    } else {
        VideoStreamProperties::from_info_without_existing(&info)
    })
}

#[allow(clippy::too_many_lines)]
async fn process_immediate_vod_info<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    fpl: &mut FetchedPlaylist<'_>,
    filter: impl Fn(&PlaylistItem) -> bool,
    resolve_options: ResolveOptions,
    do_probe: bool,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
) {
    let input = fpl.input;
    let storage_dir = &ctx.config.config.load().storage_dir;

    let storage_path = resolve_input_storage_path(storage_dir, &input.name).await;

    // Keep an optional read query open and reopen lazily only when needed.
    let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Video);
    let mut db_query_holder: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>> = None;
    let mut _db_lock_holder = None;

    let mut batch: Vec<(ProviderIdType, VideoStreamProperties)> = Vec::with_capacity(BATCH_SIZE);
    let mut retry_once_ids: HashSet<ProviderIdType> = HashSet::new();
    let mut processed_count = 0;
    let mut last_log_time = Instant::now();

    // Extract filter before iterating to avoid borrow conflict
    let resolve_filter = fpl.input.options.as_ref().and_then(|o| o.resolve_filter.as_ref());

    for pli in fpl.items_mut() {
        if !filter(pli) {
            continue;
        }

        // If input has a filter and this item doesn't match, skip processing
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

        let reasons = check_resolve_reasons(&resolve_options, do_probe, resolve_tmdb_enabled, resolve_tmdb_rating, pli);

        if !reasons.is_empty() {
            // Path 2: Internal Update (Inline)
            if let Some(prov_mgr) = ctx.provider_manager.as_ref() {
                if db_query_holder.is_none() && xtream_path.exists() {
                    let lock = ctx.config.file_locks.read_lock(&xtream_path).await;
                    let xtream_path = xtream_path.clone();
                    let query = match tokio::task::spawn_blocking(move || {
                        BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&xtream_path)
                    })
                    .await
                    {
                        Ok(Ok(query)) => Some(query),
                        Ok(Err(err)) => {
                            error!("Failed to open BPlusTreeQuery for VOD: {err}");
                            None
                        }
                        Err(err) => {
                            error!("Failed to open BPlusTreeQuery for VOD: {err}");
                            None
                        }
                    };

                    if let Some(query) = query {
                        db_query_holder = Some(Arc::new(Mutex::new(query)));
                        _db_lock_holder = Some(lock);
                    }
                }
                // Pass the optional reference to the query
                let db_query_ref = db_query_holder.as_ref().map(Arc::clone);

                match update_vod_info_immediate(ctx, prov_mgr, input, pli, provider_id.clone(), &reasons, db_query_ref)
                    .await
                {
                    Ok(Some(updated_props)) => {
                        // Update the current item in fpl
                        apply_resolved_vod_properties(pli, &updated_props);
                        batch.push((provider_id.clone(), updated_props));
                        if batch.len() >= BATCH_SIZE {
                            // Release lock before persisting to avoid deadlock (persist needs write lock)
                            db_query_holder = None;
                            _db_lock_holder = None;

                            // Filter for u32 IDs for persistence
                            let updates: Vec<(u32, VideoStreamProperties)> = batch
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
                                match persist_input_vod_info_batch(
                                    &ctx.config,
                                    &storage_path,
                                    XtreamCluster::Video,
                                    &input.name,
                                    updates,
                                )
                                .await
                                {
                                    Ok(()) => batch.clear(),
                                    Err(err) => {
                                        error!(
                                            "persist_input_vod_info_batch failed for XtreamCluster::Video on input '{}'. batch.clear() skipped. Error: {err}",
                                            input.name
                                        );
                                    }
                                }
                            }
                        }

                        processed_count += 1;

                        // Resolve delay for inline execution to prevent flooding provider
                        // Only delay if we actually did something (reason is not empty) - logic implies we did
                        if resolve_options.resolve_delay > 0 {
                            // Others may write the file during the pause.
                            db_query_holder = None;
                            _db_lock_holder = None;
                            tokio::time::sleep(Duration::from_secs(u64::from(resolve_options.resolve_delay))).await;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        error!("Failed to update VOD metadata for {}: {e}", pli.header.title);
                        retry_once_ids.insert(provider_id.clone());
                    }
                }
            }
        }

        if log_enabled!(Level::Info) && last_log_time.elapsed().as_secs() >= 30 {
            info!("resolved {processed_count} vod info");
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
            query_error_context: "VOD retry",
            reasons: |retry_pli| {
                check_resolve_reasons(&resolve_options, do_probe, resolve_tmdb_enabled, resolve_tmdb_rating, retry_pli)
            },
            update: |active_provider, retry_pli, provider_id, reasons, db_query_ref| update_vod_info_immediate(
                ctx,
                active_provider,
                input,
                retry_pli,
                provider_id,
                reasons,
                db_query_ref,
            ),
            apply_properties: |retry_pli, updated_props| {
                apply_resolved_vod_properties(retry_pli, updated_props);
            },
            persist: |updates| persist_input_vod_info_batch(
                &ctx.config,
                &storage_path,
                XtreamCluster::Video,
                &input.name,
                updates,
            ),
            on_persist_error: |err| {
                error!("persist_input_vod_info_batch failed for VOD retry on input '{}'. Error: {err}", input.name);
            },
            on_retry_error: |retry_pli, err| {
                error!("Foreground retry failed for VOD {}: {err}", retry_pli.header.title);
            },
            on_after_attempt: |_retry_pli, _retry_succeeded| {},
        );
    }

    // Flush the remaining batch if bundled strategy
    if !batch.is_empty() {
        // Release the open query (its shared sidecar lock) and the file lock before the
        // final persist: the writer's exclusive sidecar lock would otherwise wait forever.
        drop(db_query_holder.take());
        _db_lock_holder = None;

        let updates: Vec<(u32, VideoStreamProperties)> = batch
            .into_iter()
            .filter_map(|(id, props)| if let ProviderIdType::Id(vid) = id { Some((vid, props)) } else { None })
            .collect();

        if !updates.is_empty() {
            if let Err(err) =
                persist_input_vod_info_batch(&ctx.config, &storage_path, XtreamCluster::Video, &input.name, updates)
                    .await
            {
                error!("Failed to persist final batch VOD info: {err}");
            }
        }
    }

    if processed_count > 0 {
        info!("Processed {processed_count} vod info");
    }
}

fn check_resolve_reasons(
    resolve_options: &ResolveOptions,
    do_probe: bool,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
    pli: &PlaylistItem,
) -> ResolveReasonSet {
    // Check if we need to do anything for this item
    let mut reasons = ResolveReasonSet::default();

    check_needs_info(resolve_options, pli, &mut reasons);
    // TMDB check
    check_resolve_tmdb(resolve_options, resolve_tmdb_enabled, resolve_tmdb_rating, pli, &mut reasons);

    // Probe check (independent of resolve info fetch; we still probe when A/V details are missing)
    if do_probe {
        check_needs_probe(pli, &mut reasons);
    }
    reasons
}

fn check_needs_probe(pli: &PlaylistItem, reasons: &mut ResolveReasonSet) {
    let needs_probe = match pli.header.additional_properties.as_ref() {
        Some(StreamProperties::Video(props)) => {
            let details = props.details.as_ref();
            let missing_video = !MediaQuality::is_valid_media_info(details.and_then(|d| d.video.as_deref()));
            let missing_audio = !MediaQuality::is_valid_media_info(details.and_then(|d| d.audio.as_deref()));
            missing_video || missing_audio
        }
        None => true,
        _ => false,
    };
    if needs_probe {
        reasons.set(ResolveReason::Probe);
    }
}

fn check_needs_info(resolve_options: &ResolveOptions, pli: &PlaylistItem, reasons: &mut ResolveReasonSet) -> bool {
    let needs_info = !pli.has_details() && resolve_options.has_flag(ResolveOptionsFlags::Resolve);

    if needs_info {
        reasons.set(ResolveReason::Info);
    }
    needs_info
}

fn check_resolve_tmdb(
    resolve_options: &ResolveOptions,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
    pli: &PlaylistItem,
    reasons: &mut ResolveReasonSet,
) {
    if resolve_tmdb_enabled && resolve_options.has_flag(ResolveOptionsFlags::TmdbMissing) {
        if let Some(StreamProperties::Video(video_stream_props)) = pli.header.additional_properties.as_ref() {
            let has_tmdb = video_stream_props.tmdb.is_some();
            let has_date = video_stream_props.details.as_ref().and_then(|d| d.release_date.as_ref()).is_some();
            let has_genre = video_stream_props.filled_genre().is_some();
            if !has_tmdb {
                reasons.set(ResolveReason::Tmdb);
            }
            if !has_date {
                reasons.set(ResolveReason::Date);
            }
            if !has_genre {
                reasons.set(ResolveReason::Genre);
            }
            if resolve_tmdb_rating && video_stream_props.tmdb_rating.is_none() {
                reasons.set(ResolveReason::TmdbRating);
            }
        }
    }
}

fn queue_background_vod_info<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    fpl: &mut FetchedPlaylist<'_>,
    filter: impl Fn(&PlaylistItem) -> bool,
    resolve_options: &ResolveOptions,
    do_probe: bool,
    resolve_tmdb_enabled: bool,
    resolve_tmdb_rating: bool,
) {
    let Some(mgr) = ctx.metadata_manager.as_ref() else {
        return;
    };

    let input = fpl.input;
    // Extract filter before iterating to avoid borrow conflict
    let resolve_filter = fpl.input.options.as_ref().and_then(|o| o.resolve_filter.as_ref());
    let stage_started = std::time::Instant::now();
    let mut total = 0usize;
    let mut skipped_filter = 0usize;
    let mut skipped_resolve_filter = 0usize;
    let mut queued = 0usize;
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
            ProviderIdType::from(&*pli.header.id)
        };

        let reasons = check_resolve_reasons(resolve_options, do_probe, resolve_tmdb_enabled, resolve_tmdb_rating, pli);

        if !reasons.is_empty() {
            let task = UpdateTask::ResolveVod {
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
                let (has_tmdb, has_date, has_video, has_audio) = match pli.header.additional_properties.as_ref() {
                    Some(StreamProperties::Video(props)) => {
                        let details = props.details.as_ref();
                        (
                            props.tmdb.is_some(),
                            details.and_then(|d| d.release_date.as_ref()).is_some(),
                            MediaQuality::is_valid_media_info(details.and_then(|d| d.video.as_deref())),
                            MediaQuality::is_valid_media_info(details.and_then(|d| d.audio.as_deref())),
                        )
                    }
                    _ => (false, false, false, false),
                };
                debug!(
                    "[Task] Creating ResolveVod task for input {}: id={}, reasons={}, has_details={}, has_tmdb={}, has_date={}, has_video_info={}, has_audio_info={}, title=\"{}\"",
                    input.name, provider_id, reasons, has_details, has_tmdb, has_date, has_video, has_audio, pli.header.title
                );
            }
            Arc::clone(mgr).queue_task_background(input.name.clone(), task);
            queued += 1;
        }
    }

    if log_enabled!(Level::Debug) {
        debug!(
            "[Task] VOD resolve queueing summary for input {}: total={total}, queued={queued}, skipped_filter={skipped_filter}, skipped_resolve_filter={skipped_resolve_filter}, elapsed_ms={}",
            input.name,
            stage_started.elapsed().as_millis()
        );
    }
}

async fn update_vod_info_immediate<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    active_provider: &Arc<ActiveProviderManager>,
    input: &ConfigInput,
    pli: &PlaylistItem,
    id: ProviderIdType,
    reasons: &ResolveReasonSet,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
) -> Result<Option<VideoStreamProperties>, TuliproxError> {
    let fetch_info = reasons.contains(ResolveReason::Info);
    let resolve_missing_facts = fetch_info
        || reasons.contains(ResolveReason::Tmdb)
        || reasons.contains(ResolveReason::Date)
        || reasons.contains(ResolveReason::Genre);
    let resolve_tmdb_rating = reasons.contains(ResolveReason::TmdbRating);

    let route = ctx.route_for(input)?;
    let provider_client = tuliprox_core::model::client_for_route(route.as_deref(), &ctx.client);
    update_vod_metadata(
        &ctx.plugins,
        &ctx.config,
        &provider_client,
        route.as_deref(),
        &ctx.client,
        input,
        id,
        None, // No active handle, function will acquire one if needed
        active_provider,
        Some(&pli.header.title),
        false,
        fetch_info,
        resolve_missing_facts,
        resolve_tmdb_rating,
        reasons.contains(ResolveReason::Probe),
        db_query,
        None,
        None,
    )
    .await
}

/// Updates metadata for a single VOD item (Info + Probe).
///
/// # Arguments
/// * `save` - If true, persists changes to the input database immediately (Instant strategy).
///   If false, returns the properties so the caller can batch persist them (Bundled strategy).
/// * `fetch_info` - If true, fetches details from Provider API. If false, uses existing/dummy data.
/// * `resolve_missing_facts` - If true, resolves missing TMDB/date/genre facts from available titles.
/// * `db_query` - Optional pre-opened DB handle to avoid re-opening file.
/// * `plugins` - runs `enrich-metadata` after the provider fetch and the TMDB fact patch and before
///   persistence, non-fatally (see [`enrich_resolved_metadata`]). Both callers reach it through the
///   `MaintenanceGate`: `playlist_resolve` skips inputs in maintenance (`target.rs`) and the background
///   worker requeues them (`task_processing.rs`).
#[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::fn_params_excessive_bools)]
pub async fn update_vod_metadata<P: PluginHost>(
    plugins: &P,
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    tmdb_client: &reqwest::Client,
    input: &ConfigInput,
    id: ProviderIdType,
    active_handle: Option<&ProviderHandle>,
    active_provider: &Arc<ActiveProviderManager>,
    playlist_title: Option<&str>,
    save: bool,
    fetch_info: bool,
    resolve_missing_facts: bool,
    resolve_tmdb_rating: bool,
    do_probe: bool,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
    tmdb_resolved_out: Option<&AtomicBool>,
    probe_pending_out: Option<&AtomicBool>,
) -> Result<Option<VideoStreamProperties>, TuliproxError> {
    let storage_dir = &app_config.config.load().storage_dir;
    let storage_path = resolve_input_storage_path(storage_dir, &input.name).await;

    // Check if we should skip based on input options
    if input.has_flag(ConfigInputFlags::SkipVod) {
        return Ok(None);
    }

    // Try to load existing info first to check if we have title/o_name
    let mut props: Option<VideoStreamProperties> = None;
    let mut existing_item: Option<XtreamPlaylistItem> = None;

    let stream_id_opt = if let ProviderIdType::Id(vid) = id { Some(vid) } else { None };

    if let Some(stream_id) = stream_id_opt {
        if let Some(query) = db_query {
            let query = Arc::clone(&query);
            let item = match tokio::task::spawn_blocking(move || {
                let mut guard = query.lock();
                guard.query_zero_copy(&stream_id).ok().flatten()
            })
            .await
            {
                Ok(item) => item,
                Err(err) => {
                    error!("Failed to query VOD metadata from disk for {stream_id}: {err}");
                    None
                }
            };

            if let Some(item) = item {
                existing_item = Some(item.clone());
                if let Some(StreamProperties::Video(p)) = item.additional_properties.as_ref() {
                    props = Some(*p.clone());
                }
            }
        } else {
            let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Video);
            if xtream_path.exists() {
                let _file_lock = app_config.file_locks.read_lock(&xtream_path).await;
                let xtream_path = xtream_path.clone();
                let item = match tokio::task::spawn_blocking(move || {
                    let mut query = BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&xtream_path)?;
                    query.query_zero_copy(&stream_id)
                })
                .await
                {
                    Ok(Ok(item)) => item,
                    Ok(Err(err)) => {
                        error!("Failed to query VOD metadata from disk for {stream_id}: {err}");
                        None
                    }
                    Err(err) => {
                        error!("Failed to query VOD metadata from disk for {stream_id}: {err}");
                        None
                    }
                };

                if let Some(item) = item {
                    existing_item = Some(item.clone());
                    if let Some(StreamProperties::Video(p)) = item.additional_properties.as_ref() {
                        props = Some(*p.clone());
                    }
                }
            }
        }
    }

    let mut fetched_new = false;
    let mut properties_updated = false;
    let mut probe_failure: Option<ProbeFailureKind> = None;
    let mut probe_pending = false;

    // Determine the title to use for logging and fallback.
    // Cloning here to satisfy borrow checker when 'props' is mutated later.
    let display_title = playlist_title
        .or_else(|| existing_item.as_ref().map(|i| i.title.as_ref()))
        .or_else(|| props.as_ref().map(|p| p.name.as_ref()))
        .unwrap_or("Unknown")
        .to_string();

    let display_id = stream_id_opt.map_or_else(|| "StringID".to_string(), |v: u32| v.to_string());

    // Input DB is canonical, but if details are missing we still need one info fetch to complete the record.
    let should_fetch_info = fetch_info && props.as_ref().is_none_or(|p| p.details.is_none());

    // 1. Fetch Info from Provider (only when missing in input DB)
    if should_fetch_info {
        if let Some(stream_id) = stream_id_opt {
            let info_url = xtream::get_xtream_player_api_info_url(input, XtreamCluster::Video, stream_id)
                .ok_or_else(|| shared::error::TuliproxError::Config("Failed to build info URL".to_string()))?;

            let input_source = InputSource::for_request_url(input, info_url, None)?.with_route(route);

            match xtream::get_xtream_stream_info_content(app_config, client, &input_source, true).await {
                Ok(content) => {
                    if !content.is_empty() {
                        if let Ok(video_props) = video_properties_from_provider_info(&content, existing_item.as_ref()) {
                            props = Some(video_props);
                            fetched_new = true;
                            properties_updated = true;
                        }
                    }
                }
                Err(e) => {
                    debug!("Failed to fetch VOD info for {display_title} ({display_id}): {e}");
                }
            }
        }
    }

    // If no props yet, create dummy ones if we have enough info (at least a name/title)
    if props.is_none() {
        if let Some(title) = playlist_title.or_else(|| existing_item.as_ref().map(|i| i.title.as_ref())) {
            let mut new_props = VideoStreamProperties {
                name: title.into(),
                stream_id: stream_id_opt.unwrap_or(0),
                container_extension: "".into(), // Will be filled later or by probe
                ..Default::default()
            };
            // Ensure details struct exists
            new_props.details = Some(VideoStreamDetailProperties::default());
            props = Some(new_props);
        } else {
            // We can't proceed without at least a name
            return Err(shared::error::TuliproxError::Config(format!(
                "No VOD properties available and no title found for {display_id}"
            )));
        }
    }

    let Some(mut properties) = props else {
        return Err(shared::error::TuliproxError::Config(format!(
            "No VOD properties available after fallback creation for {display_id}"
        )));
    };

    // Xtream's legacy ResolveTmdb input flag currently gates missing identity/temporal fact enrichment.
    let has_resolve_tmdb = input.has_flag(ConfigInputFlags::ResolveTmdb);
    let missing_fact_policy = MissingFactEnrichmentPolicy::fill_missing(resolve_missing_facts && has_resolve_tmdb)
        .with_tmdb_rating(resolve_tmdb_rating && has_resolve_tmdb);

    // 2. Resolve missing TMDB/date/rating/genre facts if allowed for this input
    let missing_tmdb = properties.tmdb.is_none();
    let missing_date = properties.details.as_ref().and_then(|d| d.release_date.as_ref()).is_none();
    let missing_tmdb_rating = properties.tmdb_rating.is_none();
    let missing_genre = properties.filled_genre().is_none();

    if missing_fact_policy
        .should_resolve_missing_facts(missing_tmdb || missing_date || missing_genre, missing_tmdb_rating)
    {
        // Try local parsing first
        if missing_fact_policy.should_try_parsed_title_supplier(missing_date) {
            let local_patch = {
                let original_name_candidate = properties.details.as_ref().and_then(|d| d.o_name.as_deref());
                let candidates = distinct_non_empty_title_candidates([
                    playlist_title,
                    existing_item.as_ref().map(|i| i.title.as_ref()),
                    (!properties.name.is_empty()).then_some(properties.name.as_ref()),
                    original_name_candidate,
                ]);
                video_fact_patch_from_title_candidates(&properties, candidates)
            };
            if let Some((title, year, patch)) = local_patch {
                debug_if_enabled!("Parsed local year for '{}': {}", title, year);
                if apply_fact_patch_to_video(&mut properties, &patch) {
                    properties_updated = true;
                }
            }
        }

        // Re-check missing date after local parse
        let still_missing_date = properties.details.as_ref().and_then(|d| d.release_date.as_ref()).is_none();

        if missing_fact_policy
            .should_try_tmdb_supplier(missing_tmdb || still_missing_date || missing_genre, missing_tmdb_rating)
        {
            let config = app_config.config.load();
            let library_config = config.library.as_ref();
            let metadata_update_config = config.metadata_update.as_ref();
            let tmdb_storage = metadata_update_config
                .filter(|cfg| cfg.tmdb.enabled)
                .map(|cfg| MetadataStorage::new(std::path::PathBuf::from(&cfg.cache_path)));
            let meta_resolver = MetadataResolver::from_config(
                library_config,
                metadata_update_config,
                tmdb_client.clone(),
                tmdb_storage,
            );

            let mut meta: Option<MediaMetadata> = None;
            let original_name_candidate = properties.details.as_ref().and_then(|d| d.o_name.as_deref());
            let candidates = distinct_non_empty_title_candidates([
                playlist_title,
                existing_item.as_ref().map(|i| i.title.as_ref()),
                (!properties.name.is_empty()).then_some(properties.name.as_ref()),
                original_name_candidate,
            ]);

            for title in candidates {
                if meta.as_ref().is_some_and(|m| m.tmdb_id().is_some()) {
                    break;
                }
                if Some(title) == playlist_title
                    || existing_item.as_ref().is_some_and(|item| item.title.as_ref() == title)
                {
                    debug!("Resolving TMDB for VOD using Playlist Title '{title}' (ID: {display_id})...");
                } else if title == properties.name.as_ref() {
                    trace!("Fallback to API Name '{}'...", properties.name);
                } else {
                    trace!("Fallback to API Original Name '{title}'...");
                }
                meta = meta_resolver.resolve_from_title(title, properties.tmdb, true, true).await;
            }

            if let Some(m) = meta {
                let patch = video_fact_patch_from_metadata(&properties, &m);
                if apply_fact_patch_to_video(&mut properties, &patch) {
                    properties_updated = true;
                    let id_display = properties.tmdb.map_or("None".to_string(), |id| id.to_string());
                    trace_if_enabled!("Resolved TMDB for '{}' (ID: {}): {}", display_title, display_id, id_display);
                }
            }
        }
    }

    // 3. `enrich-metadata` plugins, over the resolved info. A probe-only pass keeps what an earlier pass settled.
    if fetch_info || resolve_missing_facts || resolve_tmdb_rating {
        let item = metadata_hook_item(input, XtreamCluster::Video, &id, &display_title, existing_item.as_ref());
        if enrich_resolved_metadata(plugins, &input.name, &item, &mut properties).await {
            properties_updated = true;
        }
    }

    // Report whether TMDB data is present (regardless of whether we updated it this call).
    if let Some(out) = tmdb_resolved_out {
        let has_tmdb = properties.tmdb.is_some();
        let has_date = properties.details.as_ref().and_then(|d| d.release_date.as_ref()).is_some();
        let has_rating = !resolve_tmdb_rating || properties.tmdb_rating.is_some();
        let has_genre = !(resolve_missing_facts && has_resolve_tmdb) || properties.filled_genre().is_some();
        out.store(has_tmdb && has_date && has_rating && has_genre, Ordering::Relaxed);
    }

    // 4. Probe (if enabled globally in config)
    let ffprobe_enabled = app_config.is_ffprobe_enabled().await;
    if do_probe && ffprobe_enabled {
        // Ensure details struct exists before probing
        if properties.details.is_none() {
            properties.details = Some(VideoStreamDetailProperties::default());
        }

        let (missing_video, missing_audio) = match properties.details.as_ref() {
            Some(details) => (
                !MediaQuality::is_valid_media_info(details.video.as_deref()),
                !MediaQuality::is_valid_media_info(details.audio.as_deref()),
            ),
            None => (true, true),
        };

        if missing_video || missing_audio {
            let input_url = input.url.as_str();
            let username = input.username.as_deref().unwrap_or("");
            let password = input.password.as_deref().unwrap_or("");
            let stream_url = tuliprox_parser::xtream::create_xtream_url(
                XtreamCluster::Video,
                input_url,
                username,
                password,
                &StreamProperties::Video(Box::new(properties.clone())),
                true,
                true,
            );
            let probe_url = input.resolve_url(&stream_url).map_err(|err| {
                if err.kind() == shared::error::ErrorKind::ConfigInput {
                    shared::error::TuliproxError::ConfigInput(format!(
                        "Provider config resolution failed for VOD probe URL '{stream_url}': {err}"
                    ))
                } else {
                    shared::error::TuliproxError::Config(format!(
                        "Failed to resolve probe URL for VOD {display_id}: {err}"
                    ))
                }
            })?;

            if is_supported_probe_url(probe_url.as_ref()) {
                let config = app_config.config.load();
                let metadata_update = config.metadata_update.clone().unwrap_or_default();
                let ffprobe_timeout = metadata_update.ffprobe.timeout.unwrap_or(60);
                let user_agent = config.default_user_agent.clone();
                let analyze_duration = metadata_update.ffprobe.analyze_duration_micros;
                let probe_size = metadata_update.ffprobe.probe_size_bytes.get();

                let probe_priority = config
                    .metadata_update
                    .as_ref()
                    .map_or(default_probe_user_priority(), |cfg| cfg.probe.user_priority);

                // Acquire Connection logic
                let temp_handle = if active_handle.is_some() {
                    None
                } else {
                    active_provider
                        .acquire_connection_for_probe(&input.name, probe_priority)
                        .map(|handle| ProbeHandleGuard::new(active_provider, handle))
                };

                if active_handle.is_some() || temp_handle.is_some() {
                    debug_if_enabled!("Probing VOD '{}' (ID: {})", display_title, display_id);
                    let cancel_token =
                        select_cancel_token(temp_handle.as_ref().and_then(ProbeHandleGuard::handle), active_handle);
                    let is_remote_probe =
                        reqwest::Url::parse(probe_url.as_ref()).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
                    let probe_params = tuliprox_core::utils::ffmpeg::ProbeParams {
                        url: probe_url.as_ref(),
                        user_agent: user_agent.as_deref(),
                        analyze_duration,
                        probe_size,
                        timeout_secs: ffprobe_timeout,
                    };
                    let probe_result = if is_remote_probe {
                        FfmpegExecutor::new()
                            .probe_remote_seekable_url_with_cancel(client, &probe_params, cancel_token)
                            .await
                    } else {
                        let proxy = config.resolve_proxy(tuliprox_core::model::selection_of(route))?;
                        FfmpegExecutor::new().probe_url_with_cancel(&probe_params, proxy, cancel_token).await
                    };
                    match probe_result {
                        ProbeUrlOutcome::Success(_quality, raw_video, raw_audio, stats) => {
                            if let Some(details) = properties.details.as_mut() {
                                if let Some(v) = raw_video {
                                    details.video = Some(v.to_string().into());
                                    properties_updated = true;
                                }
                                if let Some(a) = raw_audio {
                                    details.audio = Some(a.to_string().into());
                                    properties_updated = true;
                                }
                                if let Some(duration_secs) = stats.duration_secs {
                                    details.duration_secs = Some(duration_secs.to_string().into());
                                    properties_updated = true;
                                }
                                if let Some(bitrate) = stats.bitrate {
                                    details.bitrate = bitrate;
                                    properties_updated = true;
                                }
                            }
                        }
                        ProbeUrlOutcome::Failed(ProbeFailureKind::NotFound) => {
                            probe_failure = Some(ProbeFailureKind::NotFound);
                        }
                        ProbeUrlOutcome::Failed(ProbeFailureKind::Other) => {
                            probe_pending = true;
                            if probe_failure.is_none() {
                                probe_failure = Some(ProbeFailureKind::Other);
                            }
                        }
                        ProbeUrlOutcome::Failed(ProbeFailureKind::Cancelled) => {
                            probe_pending = true;
                            if probe_failure.is_none() {
                                probe_failure = Some(ProbeFailureKind::Cancelled);
                            }
                        }
                    }
                } else {
                    probe_pending = true;
                    warn!("Skipping probe for VOD {display_id} due to connection limits");
                }

                if let Some(guard) = temp_handle {
                    guard.release();
                }
            } else {
                debug_if_enabled!(
                    "Skipping unsupported VOD probe for '{}' (ID: {}): {}",
                    display_title,
                    display_id,
                    probe_url.as_ref()
                );
            }
        }
    }

    if let Some(out) = probe_pending_out {
        out.store(probe_pending, Ordering::Relaxed);
    }

    let probe_only_unresolved =
        do_probe && !fetch_info && !resolve_missing_facts && !properties_updated && !fetched_new;
    if probe_only_unresolved {
        if let Some(kind) = probe_failure {
            let err = match kind {
                ProbeFailureKind::NotFound => shared::error::TuliproxError::Config(format!(
                    "Probe failed with 404 Not Found for VOD {display_id}"
                )),
                ProbeFailureKind::Other => {
                    shared::error::TuliproxError::Config(format!("Probe failed for VOD {display_id}"))
                }
                ProbeFailureKind::Cancelled => {
                    shared::error::TuliproxError::Config(format!("Probe cancelled for VOD {display_id}"))
                }
            };
            return Err(err);
        }
    }

    // 5. Persist if updated
    if properties_updated || fetched_new {
        if save {
            if let Some(stream_id) = stream_id_opt {
                persist_input_vod_info(
                    app_config,
                    &storage_path,
                    XtreamCluster::Video,
                    &input.name,
                    stream_id,
                    &properties,
                )
                .await
                .map_err(|e| shared::error::TuliproxError::Config(format!("Persist error: {e}")))?;
            }

            debug_if_enabled!("Successfully updated VOD metadata for '{}' (ID: {})", display_title, display_id);
        }
        return Ok(Some(properties));
    }

    Ok(None)
}

/// Resolved metadata a plugin may amend through `enrich-metadata`.
///
/// The record travels to the guest as its own JSON. What comes back is parsed
/// into a fresh record and [`restore_identity`](Self::restore_identity) puts the
/// host-owned identity back, so a plugin changes the descriptive fields and never
/// the key the record is stored under.
pub(crate) trait EnrichableMetadata: Serialize + DeserializeOwned + PartialEq + Clone {
    /// Copy the fields a plugin must not change from `original`.
    fn restore_identity(&mut self, original: &Self);

    /// The plugin fingerprint stored with the persisted record, if any.
    ///
    /// `VideoStreamProperties` and `SeriesStreamProperties` store it in
    /// `plugin_fingerprint`; the defaults store nothing.
    fn plugin_fingerprint(&self) -> Option<&str> { None }

    /// Record the fingerprint of the plugins that enriched this record. `true`
    /// when the record changed because of it (and so needs persisting).
    fn set_plugin_fingerprint(&mut self, _fingerprint: Option<String>) -> bool { false }
}

impl EnrichableMetadata for VideoStreamProperties {
    fn restore_identity(&mut self, original: &Self) {
        self.stream_id = original.stream_id;
        self.category_id = original.category_id;
    }

    fn plugin_fingerprint(&self) -> Option<&str> { self.plugin_fingerprint.as_deref() }

    fn set_plugin_fingerprint(&mut self, fingerprint: Option<String>) -> bool {
        let fingerprint: Option<Arc<str>> = fingerprint.map(Arc::from);
        std::mem::replace(&mut self.plugin_fingerprint, fingerprint.clone()) != fingerprint
    }
}

/// The channel an `enrich-metadata` plugin sees for the item being resolved: its
/// name and title, the cluster, and the input it belongs to. The stored playlist
/// row is used for what it knows (group, logo, url); the persisted properties are
/// NOT copied into it, because the metadata JSON is the hook's payload.
pub(crate) fn metadata_hook_item(
    input: &ConfigInput,
    cluster: XtreamCluster,
    id: &ProviderIdType,
    title: &str,
    existing: Option<&XtreamPlaylistItem>,
) -> PlaylistItem {
    let title = shared::utils::unique_arc_str(title);
    let mut header = PlaylistItemHeader {
        input_name: Arc::clone(&input.name),
        xtream_cluster: cluster,
        item_type: PlaylistItemType::from(cluster),
        title: Arc::clone(&title),
        name: title,
        ..PlaylistItemHeader::default()
    };
    if let ProviderIdType::Id(provider_id) = id {
        header.input_stream_id = shared::utils::unique_arc_str(provider_id.to_string());
    }
    if let Some(existing) = existing {
        header.name = Arc::clone(&existing.name);
        header.title = Arc::clone(&existing.title);
        header.group = Arc::clone(&existing.group);
        header.logo = Arc::clone(&existing.logo);
        header.url = Arc::clone(&existing.url);
        header.virtual_id = existing.virtual_id;
        header.category_id = existing.category_id;
    }
    PlaylistItem { header }
}

/// Run the `enrich-metadata` plugins over a resolved VOD / series record.
///
/// Non-fatal, like TMDB: a plugin failure is handled (logged, counted, breaker)
/// inside the host, and JSON that does not parse back into the record is
/// ignored with a warning. Skipped when no plugin runs the hook, or when the
/// record already carries the fingerprint of the plugins that would run now.
/// Returns whether the record changed and needs persisting. The hook has no
/// target (`ctx.target` is empty), only the input.
pub(crate) async fn enrich_resolved_metadata<P: PluginHost, T: EnrichableMetadata>(
    plugins: &P,
    input: &str,
    item: &PlaylistItem,
    properties: &mut T,
) -> bool {
    if !plugins.wants(PluginHook::EnrichMetadata, "") {
        return false;
    }
    let fingerprint = plugins.fingerprint(PluginHook::EnrichMetadata);
    if fingerprint.is_some() && properties.plugin_fingerprint() == fingerprint.as_deref() {
        return false;
    }
    let json = match serde_json::to_string(properties) {
        Ok(json) => json,
        Err(err) => {
            warn!("enrich-metadata skipped for '{}' of input '{input}': {err}", item.header.title);
            return false;
        }
    };
    let ctx = HookCtx::new("").with_input(input);
    let mut report = PluginRunReport::default();
    let amended = plugins.enrich_metadata(&ctx, item, &json, &mut report).await;
    // Not merged into a target report: this also runs in the background metadata
    // worker, after the target run. Each plugin's own stats (`GET …/{id}/stats`)
    // count the call either way.
    debug!("enrich-metadata for '{}' of input '{input}': {report:?}", item.header.title);
    let mut changed = apply_amended_metadata(properties, amended.as_deref(), &item.header.title);
    changed |= properties.set_plugin_fingerprint(fingerprint);
    changed
}

/// Put the plugins' amended JSON into `properties`. `None` (no plugin changed
/// it) and JSON that is not a valid record leave `properties` as they were; the
/// latter is warned about. Returns whether `properties` changed.
fn apply_amended_metadata<T: EnrichableMetadata>(properties: &mut T, amended: Option<&str>, title: &str) -> bool {
    let Some(amended) = amended else {
        return false;
    };
    let value: serde_json::Value = match serde_json::from_str(amended) {
        Ok(value) => value,
        Err(err) => {
            warn!("Ignoring the metadata an enrich-metadata plugin returned for '{title}': {err}");
            return false;
        }
    };
    if !value.is_object() {
        warn!("Ignoring the metadata an enrich-metadata plugin returned for '{title}': expected a JSON object");
        return false;
    }
    match serde_json::from_value::<T>(value) {
        Ok(mut parsed) => {
            parsed.restore_identity(properties);
            if parsed == *properties {
                return false;
            }
            *properties = parsed;
            true
        }
        Err(err) => {
            warn!("Ignoring the metadata an enrich-metadata plugin returned for '{title}': {err}");
            false
        }
    }
}

#[cfg(test)]
mod enrich_metadata_tests {
    use super::*;
    use serde::Deserialize;
    use shared::utils::Internable;

    /// A host whose `enrich-metadata` answers `reply` and counts its calls.
    #[derive(Clone)]
    struct Probe {
        reply: Option<String>,
        fingerprint: Option<String>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Probe {
        fn new(reply: Option<&str>) -> Self {
            Self {
                reply: reply.map(ToString::to_string),
                fingerprint: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        fn with_fingerprint(reply: Option<&str>, fingerprint: Option<&str>) -> Self {
            Self {
                reply: reply.map(ToString::to_string),
                fingerprint: fingerprint.map(ToString::to_string),
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        fn calls(&self) -> usize { self.calls.load(Ordering::Relaxed) }
    }

    #[allow(clippy::unused_async_trait_impl, reason = "a scripted host answers without awaiting")]
    impl PluginHost for Probe {
        fn wants(&self, hook: PluginHook, _target: &str) -> bool { hook == PluginHook::EnrichMetadata }

        fn fingerprint(&self, _hook: PluginHook) -> Option<String> { self.fingerprint.clone() }

        async fn enrich_metadata(
            &self,
            ctx: &HookCtx<'_>,
            _item: &PlaylistItem,
            _metadata_json: &str,
            _report: &mut PluginRunReport,
        ) -> Option<String> {
            assert_eq!(ctx.target, "");
            assert_eq!(ctx.input, Some("provider"));
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.reply.clone()
        }
    }

    fn video() -> VideoStreamProperties {
        VideoStreamProperties {
            name: "Heat".into(),
            stream_id: 7,
            category_id: 3,
            details: Some(VideoStreamDetailProperties { plot: Some("A heist.".into()), ..Default::default() }),
            ..Default::default()
        }
    }

    fn item() -> PlaylistItem {
        PlaylistItem {
            header: PlaylistItemHeader {
                title: "Heat".into(),
                xtream_cluster: XtreamCluster::Video,
                ..Default::default()
            },
        }
    }

    #[test]
    fn the_record_round_trips_through_json() {
        let original = video();
        let json = serde_json::to_string(&original).expect("serialize");
        assert_eq!(serde_json::from_str::<VideoStreamProperties>(&json).expect("deserialize"), original);
    }

    #[tokio::test]
    async fn an_amended_field_is_applied_and_the_identity_is_kept() {
        let mut amended = video();
        amended.details.as_mut().expect("details").plot = Some("A heist, amended.".into());
        amended.stream_id = 999; // a plugin must not re-key the record
        amended.category_id = 998;
        let reply = serde_json::to_string(&amended).expect("serialize");
        let probe = Probe::new(Some(&reply));

        let mut properties = video();
        assert!(enrich_resolved_metadata(&probe, "provider", &item(), &mut properties).await);
        assert_eq!(properties.details.as_ref().and_then(|d| d.plot.as_deref()), Some("A heist, amended."));
        assert_eq!((properties.stream_id, properties.category_id), (7, 3));
    }

    #[tokio::test]
    async fn invalid_json_a_failed_call_and_an_unchanged_answer_leave_the_record_alone() {
        let cases = [
            ("not json", Some("{ nope".to_string())),
            ("plugin failed or changed nothing", None),
            ("identical", Some(serde_json::to_string(&video()).expect("serialize"))),
        ];
        for (name, reply) in cases {
            let probe = Probe::new(reply.as_deref());
            let mut properties = video();
            let changed = enrich_resolved_metadata(&probe, "provider", &item(), &mut properties).await;
            assert!(!changed, "{name}: reported a change");
            assert_eq!(properties, video(), "{name}: record modified");
            assert_eq!(probe.calls(), 1, "{name}");
        }
    }

    #[tokio::test]
    async fn a_json_array_answer_leaves_the_record_alone() {
        let probe = Probe::new(Some("[1, 2, 3]"));
        let mut properties = video();
        let changed = enrich_resolved_metadata(&probe, "provider", &item(), &mut properties).await;
        assert!(!changed, "reported a change");
        assert_eq!(properties, video(), "record modified");
        assert_eq!(probe.calls(), 1);
    }

    #[tokio::test]
    async fn no_plugin_means_no_call() {
        let mut properties = video();
        assert!(!enrich_resolved_metadata(&shared::model::NoPlugins, "provider", &item(), &mut properties).await);
        assert_eq!(properties, video());
    }

    /// A record that carries the current fingerprint is not sent again.
    #[tokio::test]
    async fn a_matching_stored_fingerprint_skips_the_call() {
        #[derive(Clone, PartialEq, Serialize, Deserialize)]
        struct Stamped {
            fingerprint: Option<String>,
        }
        impl EnrichableMetadata for Stamped {
            fn restore_identity(&mut self, _original: &Self) {}
            fn plugin_fingerprint(&self) -> Option<&str> { self.fingerprint.as_deref() }
            fn set_plugin_fingerprint(&mut self, fingerprint: Option<String>) -> bool {
                std::mem::replace(&mut self.fingerprint, fingerprint.clone()) != fingerprint
            }
        }

        let probe = Probe::with_fingerprint(None, Some("fp-1"));
        let mut record = Stamped { fingerprint: None };
        assert!(enrich_resolved_metadata(&probe, "provider", &item(), &mut record).await, "stamping persists");
        assert_eq!(record.fingerprint.as_deref(), Some("fp-1"));
        assert_eq!(probe.calls(), 1);

        assert!(!enrich_resolved_metadata(&probe, "provider", &item(), &mut record).await);
        assert_eq!(probe.calls(), 1, "same fingerprint: skipped");

        let newer = Probe { fingerprint: Some("fp-2".to_string()), ..probe.clone() };
        assert!(enrich_resolved_metadata(&newer, "provider", &item(), &mut record).await);
        assert_eq!(probe.calls(), 2, "a new fingerprint runs again");
        assert_eq!(record.fingerprint.as_deref(), Some("fp-2"));
    }

    #[test]
    fn apply_resolved_vod_properties_preserves_in_memory_imdb_fields() {
        let mut pli = PlaylistItem {
            header: PlaylistItemHeader {
                title: "Movie".intern(),
                xtream_cluster: XtreamCluster::Video,
                additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                    imdb: Some(1_234_567),
                    imdb_rating: Some(8.5),
                    imdb_votes: Some(10_000),
                    effective_rating: Some(8.5),
                    rating: Some(7.0),
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        let updated_props = VideoStreamProperties {
            imdb: None,
            imdb_rating: None,
            imdb_votes: None,
            effective_rating: None,
            rating: Some(7.2),
            stream_id: 42,
            ..Default::default()
        };

        apply_resolved_vod_properties(&mut pli, &updated_props);

        // updated_props itself is not modified
        assert_eq!(updated_props.imdb, None);
        assert_eq!(updated_props.effective_rating, None);

        // pli has updated fields, but keeps IMDb fields from current in-memory properties
        let StreamProperties::Video(saved) = pli.header.additional_properties.as_ref().unwrap() else {
            panic!("expected video properties");
        };
        assert_eq!(saved.stream_id, 42);
        assert_eq!(saved.imdb, Some(1_234_567));
        assert_eq!(saved.imdb_rating, Some(8.5));
        assert_eq!(saved.imdb_votes, Some(10_000));
        assert_eq!(saved.effective_rating, Some(8.5));
        assert_eq!(saved.rating, Some(7.2));
    }

    #[test]
    fn apply_resolved_vod_properties_preserves_year_when_resolved_lacks_it() {
        let mut pli = PlaylistItem {
            header: PlaylistItemHeader {
                title: "Movie".intern(),
                xtream_cluster: XtreamCluster::Video,
                additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                    year: Some(2019),
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        let resolved_without_year = VideoStreamProperties { stream_id: 42, year: None, ..Default::default() };
        apply_resolved_vod_properties(&mut pli, &resolved_without_year);
        let StreamProperties::Video(saved) = pli.header.additional_properties.as_ref().unwrap() else {
            panic!("expected video properties");
        };
        assert_eq!(saved.year, Some(2019));

        let resolved_with_year = VideoStreamProperties { stream_id: 42, year: Some(2020), ..Default::default() };
        apply_resolved_vod_properties(&mut pli, &resolved_with_year);
        let StreamProperties::Video(saved) = pli.header.additional_properties.as_ref().unwrap() else {
            panic!("expected video properties");
        };
        assert_eq!(saved.year, Some(2020));
    }

    #[test]
    fn video_properties_from_provider_info_respects_variants_precedence_and_numeric_dates() {
        let canonical_wins = r#"{
            "info": {"name": "Revolutions", "release_date": "2000-01-01", "releasedate": "2003-11-05"},
            "movie_data": {"stream_id": 3}
        }"#;
        let props = video_properties_from_provider_info(canonical_wins, None).expect("canonical wins parses");
        assert_eq!(props.details.as_ref().and_then(|d| d.release_date.as_deref()), Some("2003-11-05"));
        assert_eq!(props.effective_year(), Some(2003));

        for payload in [
            r#"{"info": {"name": "Movie", "release_date": "", "releaseDate": "2020-01-10"}, "movie_data": {"stream_id": 4}}"#,
            r#"{"info": {"name": "Movie", "releasedate": "   ", "release_date": "2020-01-10"}, "movie_data": {"stream_id": 4}}"#,
        ] {
            let props = video_properties_from_provider_info(payload, None).expect("fallback payload parses");
            assert_eq!(props.details.as_ref().and_then(|d| d.release_date.as_deref()), Some("2020-01-10"));
            assert_eq!(props.effective_year(), Some(2020));
        }

        let numeric_and_tmdb = r#"{
            "info": {"name": "The Matrix", "tmdb": 603, "releasedate": 1999},
            "movie_data": {"stream_id": 5}
        }"#;
        let props = video_properties_from_provider_info(numeric_and_tmdb, None).expect("numeric payload parses");
        assert_eq!(props.tmdb, Some(603));
        assert_eq!(props.details.as_ref().and_then(|d| d.release_date.as_deref()), Some("1999"));
        assert_eq!(props.effective_year(), Some(1999));
    }

    #[test]
    fn check_resolve_tmdb_queues_tmdb_rating_only_when_enabled_and_missing() {
        let mut opts = ResolveOptions::default();
        opts.flags.set(ResolveOptionsFlags::TmdbMissing);

        let item_missing_rating = PlaylistItem {
            header: PlaylistItemHeader {
                title: "The Matrix".intern(),
                xtream_cluster: XtreamCluster::Video,
                item_type: PlaylistItemType::Video,
                additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                    tmdb: Some(603),
                    details: Some(VideoStreamDetailProperties {
                        release_date: Some("1999-03-31".into()),
                        genre: Some("Action".into()),
                        ..Default::default()
                    }),
                    tmdb_rating: None,
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        // When resolve_tmdb_rating is true and tmdb+date exist, TmdbRating is queued alone.
        let mut reasons = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, true, true, &item_missing_rating, &mut reasons);
        assert!(!reasons.contains(ResolveReason::Tmdb));
        assert!(!reasons.contains(ResolveReason::Date));
        assert!(reasons.contains(ResolveReason::TmdbRating));

        // When resolve_tmdb_rating is false (e.g. rating source does not use TMDB), TmdbRating is not queued.
        let mut reasons_disabled = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, true, false, &item_missing_rating, &mut reasons_disabled);
        assert!(reasons_disabled.is_empty());

        // When tmdb_rating is already stored, TmdbRating is not queued.
        let item_with_rating = PlaylistItem {
            header: PlaylistItemHeader {
                title: "The Matrix".intern(),
                xtream_cluster: XtreamCluster::Video,
                item_type: PlaylistItemType::Video,
                additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                    tmdb: Some(603),
                    details: Some(VideoStreamDetailProperties {
                        release_date: Some("1999-03-31".into()),
                        genre: Some("Action".into()),
                        ..Default::default()
                    }),
                    tmdb_rating: Some(8.2),
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };
        let mut reasons_present = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, true, true, &item_with_rating, &mut reasons_present);
        assert!(reasons_present.is_empty());
    }

    #[test]
    fn check_resolve_tmdb_queues_genre_only_when_enabled_and_missing() {
        let mut opts = ResolveOptions::default();
        opts.flags.set(ResolveOptionsFlags::TmdbMissing);

        let make_item = |genre: Option<Arc<str>>| PlaylistItem {
            header: PlaylistItemHeader {
                title: "The Matrix".intern(),
                xtream_cluster: XtreamCluster::Video,
                item_type: PlaylistItemType::Video,
                additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                    tmdb: Some(603),
                    details: Some(VideoStreamDetailProperties {
                        release_date: Some("1999-03-31".into()),
                        genre,
                        ..Default::default()
                    }),
                    tmdb_rating: Some(8.2),
                    ..Default::default()
                }))),
                ..Default::default()
            },
        };

        // Missing genre queues a TMDB lookup on its own, like a missing date.
        let mut reasons = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, true, true, &make_item(None), &mut reasons);
        assert!(reasons.contains(ResolveReason::Genre));
        assert!(reasons.has_tmdb_reason());
        assert!(!reasons.contains(ResolveReason::Tmdb));
        assert!(!reasons.contains(ResolveReason::Date));
        assert!(!reasons.contains(ResolveReason::TmdbRating));
        assert!(!reasons.contains(ResolveReason::Info));

        // Blank genre counts as missing.
        let mut blank_reasons = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, true, true, &make_item(Some("  ".into())), &mut blank_reasons);
        assert!(blank_reasons.contains(ResolveReason::Genre));

        // Present genre queues nothing, so no second lookup happens.
        let mut present_reasons = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, true, true, &make_item(Some("Action".into())), &mut present_reasons);
        assert!(present_reasons.is_empty());

        // Without resolve_tmdb nothing is queued.
        let mut disabled_reasons = ResolveReasonSet::default();
        check_resolve_tmdb(&opts, false, true, &make_item(None), &mut disabled_reasons);
        assert!(disabled_reasons.is_empty());
    }
}

#[cfg(test)]
mod provider_info_tests {
    use super::video_properties_from_provider_info;
    use serde_json::{json, Value};
    use shared::{
        model::{
            PlaylistItemType, PlaylistItemTypeSet, StreamProperties, VirtualId, XtreamCluster, XtreamMappingFlagsSet,
            XtreamMappingOptions, XtreamPlaylistItem,
        },
        utils::Internable,
    };
    use std::sync::Arc;

    fn mapping_options() -> XtreamMappingOptions {
        XtreamMappingOptions {
            flags: XtreamMappingFlagsSet::new(),
            force_redirect: None,
            reverse_item_types: PlaylistItemTypeSet::empty(),
            resource_proxy_item_types: PlaylistItemTypeSet::empty(),
            username: "user".to_string(),
            password: "pass".to_string(),
            base_url: "http://proxy.example".to_string(),
            web_ui_request: false,
            encrypt_secret: [0u8; 16],
            resource_host_policies: Arc::default(),
            sampled_container_extensions: Arc::default(),
            default_container_extensions: Arc::default(),
            replace_rating: false,
            signed_inputs: Arc::default(),
        }
    }

    fn video_item(properties: StreamProperties) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(4711),
            provider_id: 813_563,
            name: "The Movie".intern(),
            logo: "".intern(),
            logo_small: "".intern(),
            group: "".intern(),
            title: "The Movie".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: Arc::from("http://provider.example/movie/u/p/813563.mp4"),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Video,
            additional_properties: Some(properties),
            item_type: PlaylistItemType::Video,
            category_id: 3,
            input_name: "provider".intern(),
            channel_no: 1,
            source_ordinal: 0,
            input_stream_id: "813563".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    /// A provider `get_vod_info` answer. `date_key` names the key the provider uses for the
    /// release date; the answer always carries an empty `releasedate`, as some providers do.
    fn provider_vod_info(year: Option<&str>, date_key: Option<&str>) -> String {
        let mut info = json!({
            "name": "The Movie",
            "description": "A movie",
            "releasedate": "",
        });
        if let Some(year) = year {
            info["year"] = json!(year);
        }
        if let Some(key) = date_key {
            info[key] = json!("2020-01-10");
        }
        json!({
            "info": info,
            "movie_data": {
                "stream_id": "813563",
                "name": "The Movie",
                "added": "1700000000",
                "category_id": "3",
                "container_extension": "mp4",
            },
        })
        .to_string()
    }

    /// `get_vod_streams` (list) and `get_vod_info` (detail) answers built from a provider answer.
    fn vod_answers(year: Option<&str>, date_key: Option<&str>) -> (Value, Value) {
        let properties = video_properties_from_provider_info(&provider_vod_info(year, date_key), None)
            .expect("provider answer parses into VOD properties");
        let item = video_item(StreamProperties::Video(Box::new(properties)));
        let options = mapping_options();
        let list = serde_json::to_value(item.to_document(&options)).expect("list answer");
        let detail = serde_json::to_value(item.to_info_document(&options)).expect("info answer");
        (list, detail)
    }

    #[test]
    fn a_provider_year_and_release_date_reach_both_vod_answers() {
        let (list, detail) = vod_answers(Some("2019"), Some("releasedate"));
        assert_eq!(list["year"], json!("2019"));
        assert_eq!(detail["info"]["releasedate"], json!("2020-01-10"));
    }

    #[test]
    fn a_provider_year_alone_reaches_the_list_and_leaves_the_detail_release_date_empty() {
        let (list, detail) = vod_answers(Some("2019"), None);
        assert_eq!(list["year"], json!("2019"));
        assert_eq!(detail["info"]["releasedate"], json!(""));
    }

    #[test]
    fn a_provider_release_date_alone_becomes_the_list_year_and_the_detail_release_date() {
        let (list, detail) = vod_answers(None, Some("releasedate"));
        assert_eq!(list["year"], json!("2020"));
        assert_eq!(detail["info"]["releasedate"], json!("2020-01-10"));
    }

    #[test]
    fn neither_a_provider_year_nor_a_release_date_leaves_the_list_year_absent() {
        let (list, detail) = vod_answers(None, None);
        assert_eq!(list.get("year"), None);
        assert_eq!(detail["info"]["releasedate"], json!(""));
    }

    #[test]
    fn the_other_provider_release_date_spellings_reach_the_detail_release_date() {
        for key in ["release_date", "releaseDate"] {
            let (list, detail) = vod_answers(None, Some(key));
            assert_eq!(list["year"], json!("2020"), "{key}");
            assert_eq!(detail["info"]["releasedate"], json!("2020-01-10"), "{key}");
        }
    }

    #[test]
    fn a_numeric_provider_releasedate_reaches_the_vod_properties() {
        let content = json!({
            "info": { "name": "The Movie", "releasedate": 2020 },
            "movie_data": { "stream_id": "813563" },
        })
        .to_string();

        let properties = video_properties_from_provider_info(&content, None).expect("provider answer parses");

        assert_eq!(properties.details.as_ref().and_then(|details| details.release_date.as_deref()), Some("2020"));
    }

    #[test]
    fn provider_info_without_genre_keeps_the_genre_filled_on_the_existing_item() {
        let existing = video_item(StreamProperties::Video(Box::new(shared::model::VideoStreamProperties {
            tmdb: Some(603),
            details: Some(shared::model::VideoStreamDetailProperties {
                genre: Some("Science Fiction, Action".into()),
                ..Default::default()
            }),
            ..Default::default()
        })));

        // The provider sends no genre: the filled genre survives the update.
        let properties =
            video_properties_from_provider_info(&provider_vod_info(None, None), Some(&existing)).expect("parses");
        assert_eq!(properties.tmdb, Some(603));
        assert_eq!(
            properties.details.as_ref().and_then(|details| details.genre.as_deref()),
            Some("Science Fiction, Action")
        );

        // A genre the provider sends later wins over the filled one.
        let mut info: Value = serde_json::from_str(&provider_vod_info(None, None)).expect("fixture parses");
        info["info"]["genre"] = json!("Drama");
        let properties = video_properties_from_provider_info(&info.to_string(), Some(&existing)).expect("parses");
        assert_eq!(properties.details.as_ref().and_then(|details| details.genre.as_deref()), Some("Drama"));
    }
}

#[cfg(test)]
mod resolve_gate_tests {
    use super::vod_resolve_candidate;
    use shared::model::{PlaylistItem, PlaylistItemHeader, PlaylistItemType, XtreamCluster};

    fn item(item_type: PlaylistItemType, cluster: XtreamCluster) -> PlaylistItem {
        PlaylistItem {
            header: PlaylistItemHeader { item_type, xtream_cluster: cluster, ..PlaylistItemHeader::default() },
        }
    }

    #[test]
    fn only_plain_video_items_enter_vod_resolution() {
        assert!(vod_resolve_candidate(&item(PlaylistItemType::Video, XtreamCluster::Video)));
        // Music tracks sit in the video cluster but must never trigger
        // provider info fetches, TMDB lookups or resolve probes.
        assert!(!vod_resolve_candidate(&item(PlaylistItemType::LocalAudio, XtreamCluster::Video)));
        assert!(!vod_resolve_candidate(&item(PlaylistItemType::LocalVideo, XtreamCluster::Video)));
        assert!(!vod_resolve_candidate(&item(PlaylistItemType::Series, XtreamCluster::Video)));
        assert!(!vod_resolve_candidate(&item(PlaylistItemType::Video, XtreamCluster::Live)));
    }
}
