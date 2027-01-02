use crate::{
    fetched_playlist::FetchedPlaylist,
    processor::{stream_probe::emit_probe_failure, ProbeHandleGuard},
};
use log::{debug, error, warn};
use parking_lot::Mutex;
use shared::{
    error::TuliproxError,
    model::{
        EventSink, LiveStreamProperties, PlaylistEntry, PlaylistItemType, StreamProbeFailureReason, StreamProperties,
        XtreamCluster, XtreamPlaylistItem,
    },
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use tuliprox_core::{
    model::{AppConfig, Config, ConfigInput, ConfigInputFlags, ProviderHandle, ProviderIdType, ProxyRoute},
    utils::{
        debug_if_enabled,
        ffmpeg::{
            is_supported_probe_url, FfmpegExecutor, ProbeFailureKind, ProbeParams, ProbeStreamStats, ProbeUrlOutcome,
        },
    },
};
use tuliprox_library::library::{MetadataResolver, MetadataStorage};
use tuliprox_parser::xtream::create_xtream_url;
use tuliprox_repository::{get_input_storage_path, persist_input_live_info, xtream_get_file_path, BPlusTreeQuery};
use tuliprox_session::ActiveProviderManager;

/// Updates metadata for a single Live stream (primarily probing)
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn update_live_stream_metadata<E: EventSink>(
    events: &E,
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    id: ProviderIdType,
    save: bool,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
    _active_handle: Option<&ProviderHandle>,
    _active_provider: &Arc<ActiveProviderManager>,
) -> Result<Option<LiveStreamProperties>, TuliproxError> {
    let storage_dir = &app_config.config.load().storage_dir;
    let storage_path = get_input_storage_path(&input.name, storage_dir)
        .await
        .map_err(|e| TuliproxError::Io(format!("Storage path error: {e}")))?;

    // Try to load existing info first to preserve data
    let mut props: Option<LiveStreamProperties> = None;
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
                    warn!("Failed to query Live metadata from disk for {stream_id}: {err}");
                    None
                }
            };

            if let Some(item) = item {
                existing_item = Some(item.clone());
                if let Some(StreamProperties::Live(p)) = item.additional_properties.as_ref() {
                    props = Some(*p.clone());
                }
            }
        } else {
            let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Live);
            if xtream_path.exists() {
                let file_lock = app_config.file_locks.read_lock(&xtream_path).await;
                let xtream_path = xtream_path.clone();
                let item = match tokio::task::spawn_blocking(move || {
                    let _guard = file_lock;
                    let mut query = BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&xtream_path)?;
                    query.query_zero_copy(&stream_id)
                })
                .await
                {
                    Ok(Ok(item)) => item,
                    Ok(Err(err)) => {
                        warn!("Failed to query Live metadata from disk for {stream_id}: {err}");
                        None
                    }
                    Err(err) => {
                        warn!("Failed to query Live metadata from disk for {stream_id}: {err}");
                        None
                    }
                };

                if let Some(item) = item {
                    existing_item = Some(item.clone());
                    if let Some(StreamProperties::Live(p)) = item.additional_properties.as_ref() {
                        props = Some(*p.clone());
                    }
                }
            }
        }
    }

    // Initialize props if missing
    let mut properties = if let Some(p) = props {
        p
    } else {
        LiveStreamProperties {
            stream_id: stream_id_opt.unwrap_or(0),
            // If item exists but no props, try to recover name
            name: existing_item.as_ref().map_or_else(|| "".into(), |i| i.name.clone()),
            ..LiveStreamProperties::default()
        }
    };

    // 1. Create dummy properties to generate URL for probing
    // We construct a temporary property object just for URL generation to ensure we match the stream config
    // (prefix/extension) correctly, even if we modify `properties` later.
    let temp_stream_prop = StreamProperties::Live(Box::new(properties.clone()));

    let input_url = input.url.as_str();
    let username = input.username.as_deref().unwrap_or("");
    let password = input.password.as_deref().unwrap_or("");
    let use_prefix = input.has_flag(ConfigInputFlags::XtreamLiveStreamUsePrefix);
    let no_ext = input.has_flag(ConfigInputFlags::XtreamLiveStreamWithoutExtension);

    // We generate the URL to probe directly on the provider
    let stream_url =
        create_xtream_url(XtreamCluster::Live, input_url, username, password, &temp_stream_prop, use_prefix, no_ext);
    let probe_url_cow = input.resolve_url(&stream_url)?;
    if !is_supported_probe_url(probe_url_cow.as_ref()) {
        debug!("Skipping unsupported live probe for input {}: {}", input.name, probe_url_cow.as_ref());
        return Ok(None);
    }
    let config = app_config.config.load();
    let metadata_update = config.metadata_update.clone().unwrap_or_default();
    let ffprobe_timeout = metadata_update.ffprobe.timeout.unwrap_or(60);
    let user_agent = config.default_user_agent.clone();
    let analyze_duration = metadata_update.ffprobe.live_analyze_duration_micros;
    let probe_size = metadata_update.ffprobe.live_probe_size_bytes.get();

    let display_id = stream_id_opt.map_or_else(|| "StringID".to_string(), |v| v.to_string());
    debug!("Probing Live Stream ID {} for input {}", display_id, input.name);

    // Update last_probed_timestamp BEFORE probing to ensure we record the attempt even if it crashes/panics (unlikely but safe)
    // Actually, update it before persisting.
    let now = chrono::Utc::now().timestamp();
    properties.last_probed_timestamp = Some(now);

    let mut success = false;
    let mut not_found = false;
    let is_remote_probe =
        reqwest::Url::parse(probe_url_cow.as_ref()).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    let probe_params = tuliprox_core::utils::ffmpeg::ProbeParams {
        url: probe_url_cow.as_ref(),
        user_agent: user_agent.as_deref(),
        analyze_duration,
        probe_size,
        timeout_secs: ffprobe_timeout,
    };
    let probe_result = if is_remote_probe {
        FfmpegExecutor::new().probe_remote_url(client, &probe_params).await
    } else {
        let proxy = config.resolve_proxy(tuliprox_core::model::selection_of(route))?;
        FfmpegExecutor::new().probe_url(&probe_params, proxy).await
    };
    match probe_result {
        ProbeUrlOutcome::Success(_quality, raw_video, raw_audio, stats) => {
            apply_live_probe_success(&mut properties, raw_video, raw_audio, stats, now);
            success = true;

            debug_if_enabled!("Successfully probed Live Stream ID {}", display_id);
        }
        ProbeUrlOutcome::Failed(ProbeFailureKind::NotFound) => {
            warn!("Live stream probe target returned 404 for ID {} (Input: {})", display_id, input.name);
            emit_probe_failure(events, input, &display_id, probe_url_cow.as_ref(), StreamProbeFailureReason::NotFound);
            not_found = true;
        }
        ProbeUrlOutcome::Failed(ProbeFailureKind::Other) => {
            warn!("Probe failed for Live Stream ID {} (Input: {})", display_id, input.name);
            emit_probe_failure(
                events,
                input,
                &display_id,
                probe_url_cow.as_ref(),
                StreamProbeFailureReason::Unreachable,
            );
            // We still persist the updated last_probed_timestamp so we don't retry immediately
        }
        ProbeUrlOutcome::Failed(ProbeFailureKind::Cancelled) => {
            warn!("Probe cancelled for Live Stream ID {} (Input: {})", display_id, input.name);
            // We still persist the updated last_probed_timestamp so we don't retry immediately
        }
    }

    // 4. Persist
    if save {
        if let Some(stream_id) = stream_id_opt {
            persist_input_live_info(
                app_config,
                &storage_path,
                XtreamCluster::Live,
                &input.name,
                stream_id,
                &properties,
            )
            .await
            .map_err(|e| shared::error::TuliproxError::Io(format!("Persist error: {e}")))?;
        }
    }

    if !success {
        if not_found {
            return Err(shared::error::TuliproxError::Probe(format!(
                "Probe failed with 404 Not Found for stream {display_id}"
            )));
        }
        // Return error to propagate failure up to task manager/logs
        return Err(shared::error::TuliproxError::Probe(format!("Probe failed for stream {display_id}")));
    }

    Ok(Some(properties))
}

pub(crate) fn sync_resolved_xtream_properties<T: Clone>(
    provider_fpl: &mut FetchedPlaylist<'_>,
    processed_fpl: &mut FetchedPlaylist<'_>,
    cluster: XtreamCluster,
    item_type: PlaylistItemType,
    extract: impl Fn(&StreamProperties) -> Option<&T>,
    wrap: impl Fn(Box<T>) -> StreamProperties,
) {
    let mut resolved_by_provider_id: HashMap<u32, T> = HashMap::new();

    for pli in processed_fpl.items() {
        if pli.header.xtream_cluster != cluster || pli.header.item_type != item_type {
            continue;
        }

        let Some(provider_id) = pli.get_provider_id() else {
            continue;
        };
        if provider_id == 0 {
            continue;
        }

        if let Some(props) = pli.header.additional_properties.as_ref().and_then(&extract) {
            resolved_by_provider_id.entry(provider_id).or_insert_with(|| props.clone());
        }
    }

    if resolved_by_provider_id.is_empty() {
        return;
    }

    for source_pli in provider_fpl.items_mut() {
        if source_pli.header.xtream_cluster != cluster || source_pli.header.item_type != item_type {
            continue;
        }

        let Some(provider_id) = source_pli.get_provider_id() else {
            continue;
        };
        if provider_id == 0 {
            continue;
        }

        if let Some(resolved) = resolved_by_provider_id.get(&provider_id) {
            source_pli.header.additional_properties = Some(wrap(Box::new(resolved.clone())));
        }
    }
}

fn apply_live_probe_success(
    properties: &mut LiveStreamProperties,
    raw_video: Option<serde_json::Value>,
    raw_audio: Option<serde_json::Value>,
    stats: ProbeStreamStats,
    now: i64,
) {
    if let Some(video) = raw_video {
        properties.video = Some(video.to_string().into());
    }
    if let Some(audio) = raw_audio {
        properties.audio = Some(audio.to_string().into());
    }
    if let Some(bitrate) = stats.bitrate.filter(|bitrate| *bitrate > 0) {
        properties.bitrate = properties.bitrate.max(bitrate);
    }
    properties.last_success_timestamp = Some(now);
}

pub(super) async fn load_existing_xtream_item(
    app_config: &AppConfig,
    storage_path: &Path,
    cluster: XtreamCluster,
    item_id: u32,
    db_query: Option<Arc<Mutex<BPlusTreeQuery<u32, XtreamPlaylistItem>>>>,
    label: &str,
    log_db_query_err: bool,
) -> Option<XtreamPlaylistItem> {
    if let Some(query) = db_query {
        let query = Arc::clone(&query);
        return match tokio::task::spawn_blocking(move || {
            let mut guard = query.lock();
            guard.query_zero_copy(&item_id)
        })
        .await
        {
            Ok(Ok(item)) => item,
            Ok(Err(err)) => {
                if log_db_query_err {
                    error!("Failed to query {label} metadata from disk for {item_id}: {err}");
                }
                None
            }
            Err(err) => {
                error!("Failed to query {label} metadata from disk for {item_id}: {err}");
                None
            }
        };
    }

    let xtream_path = xtream_get_file_path(storage_path, cluster);
    if !xtream_path.exists() {
        return None;
    }
    let _file_lock = app_config.file_locks.read_lock(&xtream_path).await;
    let xtream_path = xtream_path.clone();
    match tokio::task::spawn_blocking(move || {
        let mut query = BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&xtream_path)?;
        query.query_zero_copy(&item_id)
    })
    .await
    {
        Ok(Ok(item)) => item,
        Ok(Err(err)) => {
            error!("Failed to query {label} metadata from disk for {item_id}: {err}");
            None
        }
        Err(err) => {
            error!("Failed to query {label} metadata from disk for {item_id}: {err}");
            None
        }
    }
}

pub(super) fn build_metadata_resolver(config: &Config, tmdb_client: &reqwest::Client) -> MetadataResolver {
    let library_config = config.library.as_ref();
    let metadata_update_config = config.metadata_update.as_ref();
    let tmdb_storage = metadata_update_config
        .filter(|cfg| cfg.tmdb.enabled)
        .map(|cfg| MetadataStorage::new(PathBuf::from(&cfg.cache_path)));
    MetadataResolver::from_config(library_config, metadata_update_config, tmdb_client.clone(), tmdb_storage)
}

pub(super) fn acquire_probe_handle(
    active_handle: Option<&ProviderHandle>,
    active_provider: &Arc<ActiveProviderManager>,
    input_name: &Arc<str>,
    probe_priority: i8,
) -> Option<ProbeHandleGuard> {
    if active_handle.is_some() {
        None
    } else {
        active_provider
            .acquire_connection_for_probe(input_name, probe_priority)
            .map(|handle| ProbeHandleGuard::new(active_provider, handle))
    }
}

pub(super) async fn execute_xtream_probe(
    client: &reqwest::Client,
    config: &Config,
    route: Option<&ProxyRoute>,
    probe_params: &ProbeParams<'_>,
    cancel_token: Option<&CancellationToken>,
) -> Result<ProbeUrlOutcome, TuliproxError> {
    let is_remote_probe = reqwest::Url::parse(probe_params.url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
    if is_remote_probe {
        Ok(FfmpegExecutor::new().probe_remote_seekable_url_with_cancel(client, probe_params, cancel_token).await)
    } else {
        let proxy = config.resolve_proxy(tuliprox_core::model::selection_of(route))?;
        Ok(FfmpegExecutor::new().probe_url_with_cancel(probe_params, proxy, cancel_token).await)
    }
}

pub(super) fn record_probe_failure(
    kind: ProbeFailureKind,
    probe_failure: &mut Option<ProbeFailureKind>,
    probe_pending: &mut bool,
) {
    match kind {
        ProbeFailureKind::NotFound => {
            *probe_failure = Some(ProbeFailureKind::NotFound);
        }
        ProbeFailureKind::Other | ProbeFailureKind::Cancelled => {
            *probe_pending = true;
            if probe_failure.is_none() {
                *probe_failure = Some(kind);
            }
        }
    }
}

pub(super) fn probe_only_unresolved_error(
    probe_only_unresolved: bool,
    probe_failure: Option<ProbeFailureKind>,
    label: &str,
    display_id: &str,
) -> Result<(), TuliproxError> {
    if probe_only_unresolved {
        if let Some(kind) = probe_failure {
            let err = match kind {
                ProbeFailureKind::NotFound => {
                    TuliproxError::Config(format!("Probe failed with 404 Not Found for {label} {display_id}"))
                }
                ProbeFailureKind::Other => TuliproxError::Config(format!("Probe failed for {label} {display_id}")),
                ProbeFailureKind::Cancelled => {
                    TuliproxError::Config(format!("Probe cancelled for {label} {display_id}"))
                }
            };
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::apply_live_probe_success;
    use serde_json::json;
    use shared::model::LiveStreamProperties;
    use tuliprox_core::utils::ffmpeg::ProbeStreamStats;

    #[test]
    fn apply_live_probe_success_persists_positive_bitrate() {
        let mut properties = LiveStreamProperties { bitrate: 1_500_000, ..LiveStreamProperties::default() };

        apply_live_probe_success(
            &mut properties,
            Some(json!({ "codec_name": "h264" })),
            Some(json!({ "codec_name": "aac" })),
            ProbeStreamStats { duration_secs: None, bitrate: Some(2_500_000) },
            123,
        );

        assert_eq!(properties.bitrate, 2_500_000);
        assert_eq!(properties.last_success_timestamp, Some(123));
        assert!(properties.video.is_some());
        assert!(properties.audio.is_some());

        apply_live_probe_success(
            &mut properties,
            None,
            None,
            ProbeStreamStats { duration_secs: None, bitrate: Some(2_000_000) },
            124,
        );
        assert_eq!(properties.bitrate, 2_500_000);
        assert_eq!(properties.last_success_timestamp, Some(124));
    }
}
