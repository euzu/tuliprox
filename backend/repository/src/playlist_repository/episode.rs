use super::LocalEpisodeKey;
use crate::TargetIdMapping;
use shared::{
    model::{
        ConfigTargetOptions, PlaylistEntry, PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType,
        SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, StreamProperties, UUIDType, VirtualId,
    },
    utils::{is_dash_url, is_hls_url, Internable},
};
use std::{collections::HashMap, sync::Arc};
use tuliprox_core::{model::ConfigTarget, utils::fold_epg_id_arc};

pub struct ProviderEpisodeKey {
    pub provider_id: u32,
    pub virtual_id: u32,
}

pub(super) fn normalize_target_playlist_epg_ids(
    playlist: &mut [PlaylistGroup],
    target_options: Option<&ConfigTargetOptions>,
) {
    if !target_options.is_some_and(ConfigTargetOptions::lowercase_epg_ids) {
        return;
    }

    for group in playlist {
        for channel in &mut group.channels {
            let Some(epg_id) = channel.header.epg_channel_id.as_mut() else {
                continue;
            };
            if epg_id.is_empty() {
                continue;
            }

            *epg_id = fold_epg_id_arc(epg_id);
        }
    }
}

pub(super) fn assign_item_identity(
    header: &mut PlaylistItemHeader,
    source_ordinal: &mut u32,
    target_id_mapping: &mut TargetIdMapping,
) {
    *source_ordinal += 1;
    header.source_ordinal = *source_ordinal;
    let provider_id = header.get_provider_id().unwrap_or_default();
    if provider_id == 0 {
        header.item_type = match header.item_type {
            PlaylistItemType::Live | PlaylistItemType::LiveUnknown => {
                if is_hls_url(&header.url) {
                    PlaylistItemType::LiveHls
                } else if is_dash_url(&header.url) {
                    PlaylistItemType::LiveDash
                } else {
                    PlaylistItemType::LiveUnknown
                }
            }
            _ => header.item_type,
        };
    }

    let uuid = header.get_uuid();
    let item_type = header.item_type;
    let parent_virtual_id = if item_type.is_series() {
        target_id_mapping.get_parent_virtual_id_by_uuid(uuid).unwrap_or_default()
    } else {
        VirtualId::default()
    };
    header.virtual_id = target_id_mapping.get_and_update_virtual_id(uuid, provider_id, item_type, parent_virtual_id);
}

pub(super) fn prepare_target_playlist_for_persistence(
    playlist: &mut [PlaylistGroup],
    target: &ConfigTarget,
    target_id_mapping: &mut TargetIdMapping,
    source_ordinal: &mut u32,
) {
    for group in playlist.iter_mut() {
        for channel in &mut group.channels {
            assign_item_identity(&mut channel.header, source_ordinal, target_id_mapping);
        }
    }

    rewrite_series_episode_parent_virtual_ids(playlist, target_id_mapping);

    let mut local_library_series = HashMap::<Arc<str>, Vec<LocalEpisodeKey>>::new();
    let mut provider_series = HashMap::<Arc<str>, Vec<ProviderEpisodeKey>>::new();
    let mut media_server_series = HashMap::<Arc<str>, Vec<SeriesStreamDetailEpisodeProperties>>::new();
    for group in playlist.iter_mut() {
        for channel in &mut group.channels {
            let header = &mut channel.header;
            let item_type = header.item_type;
            if item_type == PlaylistItemType::LocalSeries {
                assign_local_series_info_episode_key(&mut local_library_series, header, item_type);
            } else if is_media_server_series_episode_header(header) {
                assign_media_server_series_info_episode(&mut media_server_series, header);
            } else if item_type == PlaylistItemType::Series {
                assign_provider_series_info_episode_key(&mut provider_series, header, item_type);
            }
        }
    }

    materialize_media_server_series_info_episodes(playlist, &media_server_series);
    rewrite_series_info_episode_virtual_id(playlist, &local_library_series, &provider_series);
    normalize_target_playlist_epg_ids(playlist, target.options.as_ref());

    // Release spare vector capacity before the writers stream the playlist.
    for group in playlist.iter_mut() {
        group.channels.shrink_to_fit();
        for channel in &mut group.channels {
            if let Some(props) = &mut channel.header.additional_properties {
                props.shrink_vecs();
            }
        }
    }
}

pub(super) fn assign_local_series_info_episode_key(
    local_library_series: &mut HashMap<Arc<str>, Vec<LocalEpisodeKey>>,
    header: &mut PlaylistItemHeader,
    item_type: PlaylistItemType,
) {
    // we need to rewrite local series info with the new virtual ids
    if item_type == PlaylistItemType::LocalSeries {
        local_library_series
            .entry(header.parent_code.clone())
            .or_default()
            .push(LocalEpisodeKey { path: header.url.clone(), virtual_id: header.virtual_id.get() });
    }
}

fn assign_provider_series_info_episode_key(
    provider_series: &mut HashMap<Arc<str>, Vec<ProviderEpisodeKey>>,
    header: &mut PlaylistItemHeader,
    item_type: PlaylistItemType,
) {
    // we need to rewrite local series info with the new virtual ids
    if item_type == PlaylistItemType::Series {
        provider_series.entry(header.parent_code.clone()).or_default().push(ProviderEpisodeKey {
            provider_id: header.get_provider_id().unwrap_or_default(),
            virtual_id: header.virtual_id.get(),
        });
    }
}

fn is_media_server_item_header(header: &PlaylistItemHeader) -> bool {
    header.id.starts_with("media-server:") || header.url.starts_with("media-server://")
}

fn is_media_server_series_info_header(header: &PlaylistItemHeader) -> bool {
    header.item_type == PlaylistItemType::SeriesInfo && is_media_server_item_header(header)
}

fn is_media_server_series_episode_header(header: &PlaylistItemHeader) -> bool {
    header.item_type == PlaylistItemType::Series
        && !header.parent_code.is_empty()
        && is_media_server_item_header(header)
}

pub(super) fn assign_media_server_series_info_episode(
    media_server_series: &mut HashMap<Arc<str>, Vec<SeriesStreamDetailEpisodeProperties>>,
    header: &PlaylistItemHeader,
) {
    if let Some(episode) = media_server_series_episode_detail(header) {
        media_server_series.entry(header.parent_code.clone()).or_default().push(episode);
    }
}

fn media_server_series_episode_detail(header: &PlaylistItemHeader) -> Option<SeriesStreamDetailEpisodeProperties> {
    if !is_media_server_series_episode_header(header) {
        return None;
    }

    let Some(StreamProperties::Episode(episode)) = header.additional_properties.as_ref() else {
        return None;
    };
    let episode = episode.as_ref();

    Some(SeriesStreamDetailEpisodeProperties {
        id: header.virtual_id.get(),
        episode_num: episode.episode,
        season: episode.season,
        title: non_blank_arc(&header.title)
            .unwrap_or_else(|| non_blank_arc(&header.name).unwrap_or_else(|| "Episode".intern())),
        container_extension: episode.container_extension.clone(),
        custom_sid: None,
        added: episode.added.clone().unwrap_or_else(|| "".intern()),
        direct_source: "".intern(),
        tmdb: episode.tmdb,
        release_date: episode.release_date.clone().unwrap_or_else(|| "".intern()),
        series_release_date: episode.series_release_date.clone(),
        plot: episode.plot.clone(),
        crew: None,
        duration_secs: 0,
        duration: "".intern(),
        movie_image: episode.movie_image.clone(),
        bitrate: 0,
        rating: None,
        video: episode.video.clone(),
        audio: episode.audio.clone(),
    })
}

fn non_blank_arc(value: &Arc<str>) -> Option<Arc<str>> { (!value.trim().is_empty()).then(|| Arc::clone(value)) }

fn source_series_info_episode_key(channel: &PlaylistItem) -> Option<Arc<str>> {
    match channel.header.item_type {
        PlaylistItemType::SeriesInfo => Some(channel.get_uuid().intern()),
        PlaylistItemType::LocalSeriesInfo => Some(channel.header.id.clone()),
        _ => None,
    }
}

fn header_uuid_episode_key(header: &PlaylistItemHeader) -> Option<Arc<str>> {
    (header.uuid != UUIDType::default()).then(|| header.uuid.intern())
}

fn push_unique_key(keys: &mut Vec<Arc<str>>, key: Arc<str>) {
    if !key.is_empty() && !keys.iter().any(|existing| existing.as_ref() == key.as_ref()) {
        keys.push(key);
    }
}

fn series_info_episode_lookup_keys(channel: &PlaylistItem) -> Vec<Arc<str>> {
    let mut keys = Vec::with_capacity(2);
    if let Some(alias_key) = header_uuid_episode_key(&channel.header) {
        push_unique_key(&mut keys, alias_key);
    }
    if let Some(source_key) = source_series_info_episode_key(channel) {
        push_unique_key(&mut keys, source_key);
    }
    keys
}

fn series_info_parent_keys(channel: &PlaylistItem) -> Vec<(Arc<str>, bool)> {
    let Some(source_key) = source_series_info_episode_key(channel) else { return Vec::new() };
    let Some(alias_key) = header_uuid_episode_key(&channel.header) else { return vec![(source_key, true)] };
    if alias_key.as_ref() == source_key.as_ref() {
        vec![(source_key, true)]
    } else {
        vec![(alias_key, true), (source_key, false)]
    }
}

#[allow(clippy::implicit_hasher)]
pub(super) fn materialize_media_server_series_info_episodes(
    playlist: &mut [PlaylistGroup],
    media_server_series: &HashMap<Arc<str>, Vec<SeriesStreamDetailEpisodeProperties>>,
) {
    if media_server_series.is_empty() {
        return;
    }

    for group in playlist.iter_mut() {
        for channel in &mut group.channels {
            if !is_media_server_series_info_header(&channel.header) {
                continue;
            }
            let lookup_keys = series_info_episode_lookup_keys(channel);
            let Some(episodes) = lookup_keys.iter().find_map(|key| media_server_series.get(key)) else { continue };
            let Some(StreamProperties::Series(series)) = channel.header.additional_properties.as_mut() else {
                continue;
            };
            let details = series.details.get_or_insert(SeriesStreamDetailProperties {
                year: None,
                seasons: None,
                episodes: None,
            });
            let mut episodes = episodes.clone();
            episodes.sort_by_key(|episode| (episode.season, episode.episode_num, episode.id));
            details.episodes = Some(episodes);
        }
    }
}

#[allow(clippy::implicit_hasher)]
pub(super) fn rewrite_local_series_info_episode_virtual_id(
    pli: &mut PlaylistItem,
    local_library_series: &HashMap<Arc<str>, Vec<LocalEpisodeKey>>,
) {
    // local_library_series keys are the Series UUID or a category alias UUID.
    // For LocalSeriesInfo items, header.id is the source Series UUID; category
    // aliases use header.uuid so cloned episode rows can point at the alias.
    let lookup_keys = if pli.header.item_type == PlaylistItemType::LocalSeries {
        vec![pli.header.parent_code.clone()]
    } else {
        series_info_episode_lookup_keys(pli)
    };

    if let Some(episode_keys) = lookup_keys.iter().find_map(|key| local_library_series.get(key)) {
        if let Some(StreamProperties::Series(series)) = pli.header.additional_properties.as_mut() {
            if let Some(episodes) = series.details.as_mut().and_then(|d| d.episodes.as_mut()) {
                for episode in episodes.iter_mut() {
                    for episode_key in episode_keys {
                        if episode.direct_source == episode_key.path {
                            episode.id = episode_key.virtual_id;
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::implicit_hasher)]
pub fn rewrite_provider_series_info_episode_virtual_id<P>(
    pli: &mut P,
    provider_series: &HashMap<Arc<str>, Vec<ProviderEpisodeKey>>,
) where
    P: PlaylistEntry,
{
    let lookup_key = pli.get_uuid().intern();
    if let Some(episode_keys) = provider_series.get(&lookup_key) {
        if let Some(properties) = pli.get_additional_properties_mut() {
            apply_provider_episode_keys(properties, episode_keys);
        }
    }
}

#[allow(clippy::implicit_hasher)]
fn rewrite_provider_playlist_item_series_info_episode_virtual_id(
    pli: &mut PlaylistItem,
    provider_series: &HashMap<Arc<str>, Vec<ProviderEpisodeKey>>,
) {
    let lookup_keys = series_info_episode_lookup_keys(pli);
    if let Some(episode_keys) = lookup_keys.iter().find_map(|key| provider_series.get(key)) {
        if let Some(properties) = pli.get_additional_properties_mut() {
            apply_provider_episode_keys(properties, episode_keys);
        }
    }
}

fn apply_provider_episode_keys(properties: &mut StreamProperties, episode_keys: &[ProviderEpisodeKey]) {
    if let StreamProperties::Series(series) = properties {
        if let Some(episodes) = series.details.as_mut().and_then(|d| d.episodes.as_mut()) {
            for episode in episodes.iter_mut() {
                for episode_key in episode_keys {
                    if episode.id == episode_key.provider_id {
                        episode.id = episode_key.virtual_id;
                        break;
                    }
                }
            }
        }
    }
}

pub(super) fn rewrite_series_info_episode_virtual_id(
    playlist: &mut [PlaylistGroup],
    local_library_series: &HashMap<Arc<str>, Vec<LocalEpisodeKey>>,
    provider_series: &HashMap<Arc<str>, Vec<ProviderEpisodeKey>>,
) {
    if local_library_series.is_empty() && provider_series.is_empty() {
        return;
    }
    for group in playlist.iter_mut() {
        for channel in &mut group.channels {
            let item_type = channel.header.item_type;
            if item_type == PlaylistItemType::SeriesInfo {
                rewrite_provider_playlist_item_series_info_episode_virtual_id(channel, provider_series);
            } else if item_type == PlaylistItemType::LocalSeriesInfo {
                rewrite_local_series_info_episode_virtual_id(channel, local_library_series);
            } else if item_type == PlaylistItemType::LocalSeries {
                channel.header.parent_code = "".intern();
            }
        }
    }
}

pub(super) fn rewrite_series_episode_parent_virtual_ids(
    playlist: &mut [PlaylistGroup],
    target_id_mapping: &mut TargetIdMapping,
) {
    let mut series_parent_virtual_ids = HashMap::<Arc<str>, u32>::new();

    for group in playlist.iter() {
        for channel in &group.channels {
            for (parent_key, overwrite) in series_info_parent_keys(channel) {
                if overwrite {
                    series_parent_virtual_ids.insert(parent_key, channel.header.virtual_id.get());
                } else {
                    series_parent_virtual_ids.entry(parent_key).or_insert(channel.header.virtual_id.get());
                }
            }
        }
    }

    if series_parent_virtual_ids.is_empty() {
        return;
    }

    for group in playlist.iter_mut() {
        for channel in &mut group.channels {
            let header = &mut channel.header;
            if header.item_type.is_series() {
                if let Some(parent_virtual_id) = series_parent_virtual_ids.get(&header.parent_code) {
                    let provider_id = header.get_provider_id().unwrap_or_default();
                    let item_type = header.item_type;
                    let uuid = header.get_uuid();
                    header.virtual_id = target_id_mapping.get_and_update_virtual_id(
                        uuid,
                        provider_id,
                        item_type,
                        VirtualId::new(*parent_virtual_id),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::utils::Internable;

    #[test]
    fn assign_item_identity_preserves_non_live_item_types_for_hls_urls() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let mapping_path = temp_dir.path().join("mapping.db");
        let mut target_id_mapping = TargetIdMapping::new(&mapping_path, false).expect("mapping");
        let mut source_ordinal = 0;

        // Video upload with non-numeric provider ID and HLS URL must remain Video
        let mut video_header = PlaylistItemHeader {
            id: "custom-video-stream".intern(),
            url: "http://example.com/vod/stream.m3u8".intern(),
            item_type: PlaylistItemType::Video,
            ..PlaylistItemHeader::default()
        };
        assign_item_identity(&mut video_header, &mut source_ordinal, &mut target_id_mapping);
        assert_eq!(video_header.item_type, PlaylistItemType::Video);

        // Series with non-numeric provider ID and HLS URL must remain Series
        let mut series_header = PlaylistItemHeader {
            id: "series-episode".intern(),
            url: "http://example.com/series/stream.m3u8".intern(),
            item_type: PlaylistItemType::Series,
            ..PlaylistItemHeader::default()
        };
        assign_item_identity(&mut series_header, &mut source_ordinal, &mut target_id_mapping);
        assert_eq!(series_header.item_type, PlaylistItemType::Series);

        // Live item with HLS URL should be refined to LiveHls
        let mut live_hls_header = PlaylistItemHeader {
            id: "live-stream-hls".intern(),
            url: "http://example.com/live/stream.m3u8".intern(),
            item_type: PlaylistItemType::Live,
            ..PlaylistItemHeader::default()
        };
        assign_item_identity(&mut live_hls_header, &mut source_ordinal, &mut target_id_mapping);
        assert_eq!(live_hls_header.item_type, PlaylistItemType::LiveHls);

        // Live item with DASH URL should be refined to LiveDash
        let mut live_dash_header = PlaylistItemHeader {
            id: "live-stream-dash".intern(),
            url: "http://example.com/live/manifest.mpd".intern(),
            item_type: PlaylistItemType::Live,
            ..PlaylistItemHeader::default()
        };
        assign_item_identity(&mut live_dash_header, &mut source_ordinal, &mut target_id_mapping);
        assert_eq!(live_dash_header.item_type, PlaylistItemType::LiveDash);

        // Live item with generic URL should be refined to LiveUnknown
        let mut live_unknown_header = PlaylistItemHeader {
            id: "live-stream-ts".intern(),
            url: "http://example.com/live/stream.ts".intern(),
            item_type: PlaylistItemType::Live,
            ..PlaylistItemHeader::default()
        };
        assign_item_identity(&mut live_unknown_header, &mut source_ordinal, &mut target_id_mapping);
        assert_eq!(live_unknown_header.item_type, PlaylistItemType::LiveUnknown);

        // LiveUnknown item with HLS URL should be refined to LiveHls
        let mut unknown_hls_header = PlaylistItemHeader {
            id: "unknown-stream-hls".intern(),
            url: "http://example.com/live/stream.m3u8".intern(),
            item_type: PlaylistItemType::LiveUnknown,
            ..PlaylistItemHeader::default()
        };
        assign_item_identity(&mut unknown_hls_header, &mut source_ordinal, &mut target_id_mapping);
        assert_eq!(unknown_hls_header.item_type, PlaylistItemType::LiveHls);
    }

    #[test]
    fn plugin_media_server_items_pass_episode_gate_and_materialize() {
        let series_uuid = "123e4567-e89b-12d3-a456-426614174999";
        let series_info = PlaylistItem {
            header: PlaylistItemHeader {
                uuid: UUIDType::from_valid_uuid(series_uuid),
                id: "media-server:my-plugin:series-123".intern(),
                name: "Test Series".intern(),
                title: "Test Series".intern(),
                url: "media-server://plugin/my-plugin/series-123".intern(),
                item_type: PlaylistItemType::SeriesInfo,
                xtream_cluster: shared::model::XtreamCluster::Series,
                additional_properties: Some(StreamProperties::Series(Box::new(
                    shared::model::SeriesStreamProperties {
                        name: "Test Series".intern(),
                        details: Some(shared::model::SeriesStreamDetailProperties {
                            year: Some(2024),
                            seasons: None,
                            episodes: None,
                        }),
                        ..shared::model::SeriesStreamProperties::default()
                    },
                ))),
                ..PlaylistItemHeader::default()
            },
        };
        let series_parent_code = series_info.header.uuid.to_string();

        let episode_item = PlaylistItem {
            header: PlaylistItemHeader {
                id: "media-server:my-plugin:ep-1".intern(),
                name: "Pilot".intern(),
                title: "Pilot".intern(),
                url: "media-server://plugin/my-plugin/ep-1?stream_key=stream1".intern(),
                item_type: PlaylistItemType::Series,
                parent_code: series_parent_code.intern(),
                virtual_id: VirtualId::new(7001),
                additional_properties: Some(StreamProperties::Episode(Box::new(
                    shared::model::EpisodeStreamProperties {
                        episode_id: 0,
                        episode: 1,
                        season: 1,
                        added: Some("1700000000".intern()),
                        release_date: Some("2024-02-03".intern()),
                        series_release_date: Some("2024-01-01".intern()),
                        plot: Some("Episode summary".intern()),
                        tmdb: Some(67890),
                        movie_image: "media-server://image/plugin/test/my-plugin/ep-1?image_key=thumb".intern(),
                        container_extension: "mkv".intern(),
                        video: Some(r#"{"codec_name":"h264"}"#.intern()),
                        audio: Some(r#"{"codec_name":"aac"}"#.intern()),
                    },
                ))),
                ..PlaylistItemHeader::default()
            },
        };

        let mut media_server_series = HashMap::<Arc<str>, Vec<SeriesStreamDetailEpisodeProperties>>::new();
        assign_media_server_series_info_episode(&mut media_server_series, &episode_item.header);
        assert_eq!(media_server_series.len(), 1, "plugin episode passed the episode gate");

        let mut playlist = vec![PlaylistGroup {
            id: 1,
            title: "TV Shows".intern(),
            xtream_cluster: shared::model::XtreamCluster::Series,
            channels: vec![series_info, episode_item],
        }];

        materialize_media_server_series_info_episodes(&mut playlist, &media_server_series);

        let series_channel = &playlist[0].channels[0];
        assert_eq!(series_channel.header.item_type, PlaylistItemType::SeriesInfo);
        let Some(StreamProperties::Series(series)) = &series_channel.header.additional_properties else {
            panic!("Expected StreamProperties::Series");
        };
        let details = series.details.as_ref().expect("details");
        let episodes = details.episodes.as_ref().expect("materialized episodes");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].title.as_ref(), "Pilot");
        assert_eq!(episodes[0].season, 1);
        assert_eq!(episodes[0].episode_num, 1);
        assert_eq!(episodes[0].id, 7001);
    }
}
