use crate::processor::{select_cancel_token, ProbeHandleGuard};
use log::{debug, info, warn};
use shared::{
    error::TuliproxError,
    model::{
        EpisodeStreamProperties, EventMessage, EventSink, InputType, LiveStreamProperties, M3uPlaylistItem,
        PlaylistItemType, StreamProbeFailure, StreamProbeFailureReason, StreamProperties, UUIDType,
        VideoStreamDetailProperties, VideoStreamProperties, XtreamCluster, XtreamPlaylistItem,
    },
    utils::sanitize_sensitive_info,
};
use std::{path::PathBuf, sync::Arc};
use tuliprox_core::{
    model::{AppConfig, ConfigInput},
    utils::{
        debug_if_enabled,
        ffmpeg::{is_supported_probe_url, FfmpegExecutor, ProbeFailureKind, ProbeStreamStats, ProbeUrlOutcome},
    },
};
use tuliprox_repository::{
    get_input_local_library_playlist_file_path, get_input_m3u_playlist_file_path, get_input_storage_path,
    xtream_get_file_path, BPlusTreeUpdate,
};
use tuliprox_session::ActiveProviderManager;

enum ProbeStorageKind {
    M3u,
    Library,
    Xtream,
}

struct PreparedGenericProbe {
    db_path: PathBuf,
    storage_kind: ProbeStorageKind,
    raw_video: Option<Arc<str>>,
    raw_audio: Option<Arc<str>>,
    stats: ProbeStreamStats,
}

enum PreparedGenericProbeOutcome {
    Prepared(PreparedGenericProbe),
    Noop,
    ProbeFailed,
}

pub struct GenericProbeMetadata {
    pub raw_video: Option<Arc<str>>,
    pub raw_audio: Option<Arc<str>>,
    pub stats: ProbeStreamStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenericProbeOutcome {
    Updated,
    Noop,
    ProbeFailed,
}

pub enum GenericProbeMetadataOutcome {
    Metadata(GenericProbeMetadata),
    Noop,
    ProbeFailed,
}

fn requires_provider_connection_for_generic_probe(input_type: InputType) -> bool {
    input_type.capabilities().requires_provider_connection_for_probe
}

fn uses_seekable_remote_probe(item_type: PlaylistItemType, is_remote_probe: bool) -> bool {
    is_remote_probe && !item_type.is_live()
}

/// Updates metadata (Probing) for a stream URL (M3U, Xtream, Library) and persists it.
/// - `unique_id`: For M3U this is the `provider_id` (String). For Library this is the `UUID` string.
///   For Xtream this is the numeric provider id as string.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn update_generic_stream_metadata<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    unique_id: &str,
    stream_url: &str,
    item_type: PlaylistItemType,
    active_provider: &Arc<ActiveProviderManager>,
    active_handle: Option<&tuliprox_core::model::ProviderHandle>,
    probe_priority: i8,
    events: &E,
) -> Result<GenericProbeOutcome, TuliproxError> {
    let prepared = match prepare_generic_stream_metadata(
        app_config,
        client,
        route,
        input,
        unique_id,
        stream_url,
        item_type,
        active_provider,
        active_handle,
        probe_priority,
        events,
    )
    .await?
    {
        PreparedGenericProbeOutcome::Prepared(prepared) => prepared,
        PreparedGenericProbeOutcome::Noop => return Ok(GenericProbeOutcome::Noop),
        PreparedGenericProbeOutcome::ProbeFailed => return Ok(GenericProbeOutcome::ProbeFailed),
    };

    persist_prepared_generic_stream_metadata(app_config, unique_id, item_type, prepared).await
}

/// Probes a generic stream and returns metadata without writing to storage.
///
/// This is used by metadata workers that can batch the eventual B+Tree writes.
#[allow(clippy::too_many_arguments)]
pub async fn probe_generic_stream_metadata<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    unique_id: &str,
    stream_url: &str,
    item_type: PlaylistItemType,
    active_provider: &Arc<ActiveProviderManager>,
    active_handle: Option<&tuliprox_core::model::ProviderHandle>,
    probe_priority: i8,
    events: &E,
) -> Result<GenericProbeMetadataOutcome, TuliproxError> {
    let prepared = match prepare_generic_stream_metadata(
        app_config,
        client,
        route,
        input,
        unique_id,
        stream_url,
        item_type,
        active_provider,
        active_handle,
        probe_priority,
        events,
    )
    .await?
    {
        PreparedGenericProbeOutcome::Prepared(prepared) => prepared,
        PreparedGenericProbeOutcome::Noop => return Ok(GenericProbeMetadataOutcome::Noop),
        PreparedGenericProbeOutcome::ProbeFailed => return Ok(GenericProbeMetadataOutcome::ProbeFailed),
    };

    Ok(GenericProbeMetadataOutcome::Metadata(GenericProbeMetadata {
        raw_video: prepared.raw_video,
        raw_audio: prepared.raw_audio,
        stats: prepared.stats,
    }))
}

/// Publish "this stream did not probe".
///
/// The URL is sanitized here rather than by the caller: it is a resolved
/// provider URL carrying account credentials, and this record is rendered
/// into notification channels.
pub(crate) fn emit_probe_failure<E: EventSink>(
    events: &E,
    input: &ConfigInput,
    unique_id: &str,
    probe_url: &str,
    reason: StreamProbeFailureReason,
) {
    events.emit(EventMessage::StreamProbeFailed(StreamProbeFailure::new(
        Arc::clone(&input.name),
        unique_id.into(),
        sanitize_sensitive_info(probe_url).as_ref().into(),
        reason,
    )));
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn prepare_generic_stream_metadata<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    route: Option<&tuliprox_core::model::ProxyRoute>,
    input: &ConfigInput,
    unique_id: &str,
    stream_url: &str,
    item_type: PlaylistItemType,
    active_provider: &Arc<ActiveProviderManager>,
    active_handle: Option<&tuliprox_core::model::ProviderHandle>,
    probe_priority: i8,
    events: &E,
) -> Result<PreparedGenericProbeOutcome, TuliproxError> {
    let storage_dir = &app_config.config.load().storage_dir;

    // Check if probing is enabled globally
    let ffprobe_enabled = app_config.is_ffprobe_enabled().await;
    if !ffprobe_enabled {
        return Ok(PreparedGenericProbeOutcome::Noop);
    }

    // Determine storage file path based on input type
    let storage_path = get_input_storage_path(&input.name, storage_dir)
        .await
        .map_err(|e| TuliproxError::Io(format!("Storage path error: {e}")))?;

    let (db_path, storage_kind) = match input.input_type {
        InputType::M3u | InputType::M3uBatch => {
            (get_input_m3u_playlist_file_path(&storage_path, &input.name), ProbeStorageKind::M3u)
        }
        InputType::Library | InputType::MusicLibrary => {
            (get_input_local_library_playlist_file_path(&storage_path, &input.name), ProbeStorageKind::Library)
        }
        InputType::Xtream | InputType::XtreamBatch => {
            let cluster = if item_type.is_live() {
                XtreamCluster::Live
            } else if item_type.is_video() {
                XtreamCluster::Video
            } else if item_type.is_series() {
                XtreamCluster::Series
            } else {
                // Generic probing currently supports live/video/series payload shapes.
                return Ok(PreparedGenericProbeOutcome::Noop);
            };
            (xtream_get_file_path(&storage_path, cluster), ProbeStorageKind::Xtream)
        }
        InputType::Emby
        | InputType::Jellyfin
        | InputType::Silo
        | InputType::Plex
        | InputType::Stalker
        | InputType::StalkerBatch
        // A plugin input has no provider connection to probe through, same as capabilities() says.
        | InputType::MusicRadio
        | InputType::TvChannel
        | InputType::Staged
        | InputType::Plugin => return Ok(PreparedGenericProbeOutcome::Noop),
    };

    if !db_path.exists() {
        return Err(shared::error::TuliproxError::Config(format!(
            "Playlist DB file not found for input {input_name}: {db_path_display}",
            input_name = input.name,
            db_path_display = db_path.display()
        )));
    }

    let needs_provider_connection = requires_provider_connection_for_generic_probe(input.input_type);

    let acquired_handle = if !needs_provider_connection || active_handle.is_some() {
        None
    } else {
        active_provider
            .acquire_connection_for_probe(&input.name, probe_priority)
            .map(|handle| ProbeHandleGuard::new(active_provider, handle))
    };

    if needs_provider_connection && active_handle.is_none() && acquired_handle.is_none() {
        warn!("Skipping probe for generic stream {unique_id} due to connection limits");
        return Err(TuliproxError::Probe(format!(
            "Skipping probe for generic stream {unique_id} due to connection limits"
        )));
    }

    let probe_url = input.resolve_url(stream_url)?.into_owned();
    if !is_supported_probe_url(&probe_url) {
        let safe_probe_url = sanitize_sensitive_info(&probe_url).into_owned();
        debug!("Skipping unsupported generic stream probe for {unique_id}: {safe_probe_url}");
        return Ok(PreparedGenericProbeOutcome::Noop);
    }
    let is_remote_probe = reqwest::Url::parse(&probe_url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
    let config = app_config.config.load();
    let metadata_update = config.metadata_update.clone().unwrap_or_default();
    let ffprobe_timeout = metadata_update.ffprobe.timeout.unwrap_or(60);
    let user_agent = config.default_user_agent.clone();
    let (analyze_duration, probe_size) = if item_type.is_live() {
        (metadata_update.ffprobe.live_analyze_duration_micros, metadata_update.ffprobe.live_probe_size_bytes.get())
    } else {
        (metadata_update.ffprobe.analyze_duration_micros, metadata_update.ffprobe.probe_size_bytes.get())
    };

    debug_if_enabled!("Probing Generic Stream '{unique_id}'");

    let cancel_token = select_cancel_token(acquired_handle.as_ref().and_then(ProbeHandleGuard::handle), active_handle);
    let params = tuliprox_core::utils::ffmpeg::ProbeParams {
        url: &probe_url,
        user_agent: user_agent.as_deref(),
        analyze_duration,
        probe_size,
        timeout_secs: ffprobe_timeout,
    };
    let probe_data = if uses_seekable_remote_probe(item_type, is_remote_probe) {
        FfmpegExecutor::new().probe_remote_seekable_url_with_cancel(client, &params, cancel_token).await
    } else if is_remote_probe {
        FfmpegExecutor::new().probe_remote_url_with_cancel(client, &params, cancel_token).await
    } else {
        let proxy = config.resolve_proxy(tuliprox_core::model::selection_of(route))?;
        FfmpegExecutor::new().probe_url_with_cancel(&params, proxy, cancel_token).await
    };

    if let Some(handle) = acquired_handle {
        handle.release();
    }

    let (raw_video, raw_audio, stats) = match probe_data {
        ProbeUrlOutcome::Success(_quality, raw_video, raw_audio, stats) => {
            let rv = raw_video.map(|value| Arc::<str>::from(value.to_string()));
            let ra = raw_audio.map(|value| Arc::<str>::from(value.to_string()));
            if item_type.is_live() {
                let bitrate_kbps = stats.bitrate.map_or(0, |b| b / 1000);
                events.observe_stream_probe(
                    Arc::clone(&input.name),
                    Arc::from(unique_id),
                    rv.as_deref(),
                    ra.as_deref(),
                    bitrate_kbps,
                );
            }
            (rv, ra, stats)
        }
        // The three failure arms are the only place the *reason* survives:
        // both outcome enums above collapse to a single `ProbeFailed`, so a
        // caller cannot tell a dead provider from a cancelled shutdown. The
        // event is published here rather than plumbed out for that reason.
        ProbeUrlOutcome::Failed(ProbeFailureKind::NotFound) => {
            warn!("Probe target not found (404) for generic stream: {unique_id}");
            emit_probe_failure(events, input, unique_id, &probe_url, StreamProbeFailureReason::NotFound);
            return Err(shared::error::TuliproxError::Probe(format!(
                "Probe target returned 404 Not Found for stream {unique_id}"
            )));
        }
        ProbeUrlOutcome::Failed(ProbeFailureKind::Other) => {
            warn!("Probe failed or timed out for generic stream: {unique_id}");
            emit_probe_failure(events, input, unique_id, &probe_url, StreamProbeFailureReason::Unreachable);
            return Ok(PreparedGenericProbeOutcome::ProbeFailed);
        }
        // Deliberately silent. A cancelled probe is this server shutting
        // down or preempting the task, not a statement about the stream,
        // and an operator alerted on it would be alerted on our own
        // lifecycle.
        ProbeUrlOutcome::Failed(ProbeFailureKind::Cancelled) => {
            warn!("Probe cancelled for generic stream: {unique_id}");
            return Ok(PreparedGenericProbeOutcome::ProbeFailed);
        }
    };

    Ok(PreparedGenericProbeOutcome::Prepared(PreparedGenericProbe {
        db_path,
        storage_kind,
        raw_video,
        raw_audio,
        stats,
    }))
}

async fn persist_prepared_generic_stream_metadata(
    app_config: &Arc<AppConfig>,
    unique_id: &str,
    item_type: PlaylistItemType,
    prepared: PreparedGenericProbe,
) -> Result<GenericProbeOutcome, TuliproxError> {
    // Hold the async file lock while the blocking DB update runs in a blocking thread.
    let file_lock = app_config.file_locks.write_lock(&prepared.db_path).await;
    let db_path_for_update = prepared.db_path;
    let unique_id_for_update = unique_id.to_string();
    let raw_video = prepared.raw_video;
    let raw_audio = prepared.raw_audio;
    let stats = prepared.stats;
    let updated = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let mut updated = false;
        match prepared.storage_kind {
            ProbeStorageKind::M3u => {
                let key: Arc<str> = Arc::from(unique_id_for_update.as_str());
                let mut tree_update = BPlusTreeUpdate::<Arc<str>, M3uPlaylistItem>::try_new(&db_path_for_update)
                    .map_err(|e| format!("Failed to open M3U tree update: {e}"))?;

                if let Some(mut item) = tree_update.query(&key).map_err(|e| format!("Tree query error: {e}"))? {
                    update_properties(
                        &mut item.additional_properties,
                        item_type,
                        &item.name,
                        item.virtual_id.get(),
                        raw_video,
                        raw_audio,
                        stats,
                    );
                    tree_update.update(&key, item).map_err(|e| format!("Tree update error: {e}"))?;
                    info!("Successfully updated M3U metadata for: {unique_id_for_update}");
                    updated = true;
                } else {
                    warn!("Item not found in M3U DB: {unique_id_for_update}");
                }
            }
            ProbeStorageKind::Library => {
                let mut tree_update = BPlusTreeUpdate::<UUIDType, XtreamPlaylistItem>::try_new(&db_path_for_update)
                    .map_err(|e| format!("Failed to open Library tree update: {e}"))?;
                let uuid = UUIDType::from_valid_uuid(&unique_id_for_update);

                if let Some(mut item) = tree_update.query(&uuid).map_err(|e| format!("Tree query error: {e}"))? {
                    update_properties(
                        &mut item.additional_properties,
                        item_type,
                        &item.name,
                        item.virtual_id.get(),
                        raw_video,
                        raw_audio,
                        stats,
                    );
                    tree_update.update(&uuid, item).map_err(|e| format!("Tree update error: {e}"))?;
                    info!("Successfully updated Library metadata for: {unique_id_for_update}");
                    updated = true;
                } else {
                    warn!("Item not found in Library DB: {unique_id_for_update}");
                }
            }
            ProbeStorageKind::Xtream => {
                let Ok(provider_id) = unique_id_for_update.parse::<u32>() else {
                    warn!("Skipping xtream generic probe update with non-numeric id: {unique_id_for_update}");
                    return Ok(false);
                };

                let mut tree_update = BPlusTreeUpdate::<u32, XtreamPlaylistItem>::try_new(&db_path_for_update)
                    .map_err(|e| format!("Failed to open Xtream tree update: {e}"))?;

                if let Some(mut item) = tree_update.query(&provider_id).map_err(|e| format!("Tree query error: {e}"))? {
                    update_properties(
                        &mut item.additional_properties,
                        item_type,
                        &item.name,
                        item.virtual_id.get(),
                        raw_video,
                        raw_audio,
                        stats,
                    );
                    tree_update.update(&provider_id, item).map_err(|e| format!("Tree update error: {e}"))?;
                    info!("Successfully updated Xtream metadata for: {unique_id_for_update}");
                    updated = true;
                } else {
                    warn!("Item not found in Xtream DB: {unique_id_for_update}");
                }
            }
        }

        Ok(updated)
    })
    .await
    .map_err(|e| shared::error::TuliproxError::Config(format!("Failed to join generic probe DB update task: {e}")))?
    .map_err(shared::error::TuliproxError::Config)?;

    drop(file_lock);
    if updated {
        Ok(GenericProbeOutcome::Updated)
    } else {
        Ok(GenericProbeOutcome::Noop)
    }
}

pub fn update_properties(
    props_opt: &mut Option<StreamProperties>,
    item_type: PlaylistItemType,
    name: &str,
    virtual_id: u32,
    raw_video: Option<Arc<str>>,
    raw_audio: Option<Arc<str>>,
    stats: ProbeStreamStats,
) {
    if item_type.is_video() {
        let mut props = if let Some(StreamProperties::Video(p)) = props_opt {
            *p.clone()
        } else {
            VideoStreamProperties {
                name: name.into(),
                stream_id: virtual_id,
                container_extension: "".into(),
                ..Default::default()
            }
        };

        if props.details.is_none() {
            props.details = Some(VideoStreamDetailProperties::default());
        }
        if let Some(details) = props.details.as_mut() {
            if let Some(v) = raw_video {
                details.video = Some(v);
            }
            if let Some(a) = raw_audio {
                details.audio = Some(a);
            }
            if let Some(duration_secs) = stats.duration_secs {
                details.duration_secs = Some(duration_secs.to_string().into());
            }
            if let Some(bitrate) = stats.bitrate {
                details.bitrate = bitrate;
            }
        }
        *props_opt = Some(StreamProperties::Video(Box::new(props)));
    } else if item_type.is_series() {
        let mut props = if let Some(StreamProperties::Episode(p)) = props_opt {
            *p.clone()
        } else {
            EpisodeStreamProperties {
                episode_id: virtual_id,
                episode: 0,
                season: 0,
                added: None,
                release_date: None,
                series_release_date: None,
                plot: None,
                tmdb: None,
                movie_image: "".into(),
                container_extension: "".into(),
                video: None,
                audio: None,
            }
        };

        if let Some(v) = raw_video {
            props.video = Some(v);
        }
        if let Some(a) = raw_audio {
            props.audio = Some(a);
        }
        *props_opt = Some(StreamProperties::Episode(Box::new(props)));
    } else if matches!(item_type, PlaylistItemType::Live | PlaylistItemType::LiveHls | PlaylistItemType::LiveDash) {
        let mut props = if let Some(StreamProperties::Live(p)) = props_opt {
            *p.clone()
        } else {
            LiveStreamProperties { name: name.into(), stream_id: virtual_id, ..LiveStreamProperties::default() }
        };

        if let Some(v) = raw_video {
            props.video = Some(v);
        }
        if let Some(a) = raw_audio {
            props.audio = Some(a);
        }
        if let Some(bitrate) = stats.bitrate.filter(|bitrate| *bitrate > 0) {
            props.bitrate = props.bitrate.max(bitrate);
        }

        let now = chrono::Utc::now().timestamp();
        props.last_probed_timestamp = Some(now);
        props.last_success_timestamp = Some(now);

        *props_opt = Some(StreamProperties::Live(Box::new(props)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_core::utils::ffmpeg::ProbeStreamStats;

    #[test]
    fn library_probe_does_not_require_provider_connection() {
        assert!(!requires_provider_connection_for_generic_probe(InputType::Library));
        assert!(!requires_provider_connection_for_generic_probe(InputType::MusicLibrary));
    }

    #[test]
    fn media_server_probe_does_not_require_provider_connection() {
        assert!(!requires_provider_connection_for_generic_probe(InputType::Emby));
        assert!(!requires_provider_connection_for_generic_probe(InputType::Jellyfin));
        assert!(!requires_provider_connection_for_generic_probe(InputType::Silo));
        assert!(!requires_provider_connection_for_generic_probe(InputType::Plex));
    }

    #[test]
    fn m3u_probe_requires_provider_connection() {
        assert!(requires_provider_connection_for_generic_probe(InputType::M3u));
        assert!(requires_provider_connection_for_generic_probe(InputType::M3uBatch));
    }

    #[test]
    fn xtream_probe_requires_provider_connection() {
        assert!(requires_provider_connection_for_generic_probe(InputType::Xtream));
        assert!(requires_provider_connection_for_generic_probe(InputType::XtreamBatch));
    }

    #[test]
    fn seekable_remote_probe_is_used_only_for_remote_non_live_items() {
        assert!(!uses_seekable_remote_probe(PlaylistItemType::Live, true));
        assert!(!uses_seekable_remote_probe(PlaylistItemType::LiveUnknown, true));
        assert!(uses_seekable_remote_probe(PlaylistItemType::Video, true));
        assert!(uses_seekable_remote_probe(PlaylistItemType::Series, true));
        assert!(!uses_seekable_remote_probe(PlaylistItemType::Video, false));
    }

    #[test]
    fn update_properties_applies_probe_stats_to_video_details() {
        let mut props_opt = None;

        update_properties(
            &mut props_opt,
            PlaylistItemType::Video,
            "Example",
            77,
            None,
            None,
            ProbeStreamStats { duration_secs: Some(1_541), bitrate: Some(3_100_000) },
        );

        let Some(StreamProperties::Video(video)) = props_opt else {
            panic!("expected video properties");
        };
        let details = video.details.as_ref().unwrap_or_else(|| unreachable!());
        assert_eq!(details.duration_secs.as_deref().map(std::convert::AsRef::as_ref), Some("1541"));
        assert_eq!(details.bitrate, 3_100_000);
    }

    #[test]
    fn update_properties_applies_positive_probe_bitrate_to_live_stream() {
        let mut props_opt = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            bitrate: 1_500_000,
            ..LiveStreamProperties::default()
        })));

        update_properties(
            &mut props_opt,
            PlaylistItemType::Live,
            "Example",
            77,
            None,
            None,
            ProbeStreamStats { duration_secs: None, bitrate: Some(3_100_000) },
        );

        let Some(StreamProperties::Live(live)) = props_opt else {
            panic!("expected live properties");
        };
        assert_eq!(live.bitrate, 3_100_000);

        let mut props_opt = Some(StreamProperties::Live(live));
        update_properties(
            &mut props_opt,
            PlaylistItemType::Live,
            "Example",
            77,
            None,
            None,
            ProbeStreamStats { duration_secs: None, bitrate: Some(2_000_000) },
        );
        let Some(StreamProperties::Live(live)) = props_opt else {
            panic!("expected live properties");
        };
        assert_eq!(live.bitrate, 3_100_000);
    }
}
