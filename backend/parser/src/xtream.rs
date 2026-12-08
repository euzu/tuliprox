use indexmap::IndexMap;
use serde::Deserializer;
use shared::{
    error::TuliproxError,
    model::{
        EpisodeStreamProperties, LiveStreamProperties, PlaylistGroup, PlaylistItem, PlaylistItemHeader,
        PlaylistItemType, SeriesStreamDetailEpisodeProperties, SeriesStreamProperties, StreamProperties, UUIDType,
        VideoStreamProperties, XtreamCluster, XtreamPlaylistItem,
    },
    utils::{generate_provider_playlist_uuid, trim_last_slash, Internable},
};
use std::{collections::HashMap, sync::Arc};
use tokio::task::spawn_blocking;
use tuliprox_core::{
    model::{get_xtream_stream_url_base, ConfigInput, ConfigInputFlags, XtreamCategory},
    utils::request::DynReader,
};

/// Bucket size for composite ordinal encoding in the streaming parser.
/// Layout: `cat_position * CAT_BUCKET + within_cat_counter`.
/// Supports up to ~42 900 categories with up to 100 000 streams each.
const CAT_BUCKET: u32 = 100_000;

fn next_group_map_key<T>(group_map: &IndexMap<u32, T>) -> u32 {
    if let Some(max_key) = group_map.keys().copied().max() {
        if let Some(next_key) = max_key.checked_add(1) {
            return next_key;
        }
    }

    let mut candidate = 0u32;
    while group_map.contains_key(&candidate) {
        candidate = candidate.saturating_add(1);
    }
    candidate
}

/// A blocking reader over `reader` for the JSON parser. `serde_json` reads one
/// byte at a time; without the buffer every byte would be its own `block_on`
/// round trip through the runtime.
fn sync_reader(reader: DynReader) -> std::io::BufReader<tokio_util::io::SyncIoBridge<DynReader>> {
    std::io::BufReader::with_capacity(64 * 1024, tokio_util::io::SyncIoBridge::new(reader))
}

async fn map_to_xtream_category(
    categories: DynReader,
    input_name: &Arc<str>,
) -> Result<Vec<XtreamCategory>, TuliproxError> {
    let input_name_clone = Arc::clone(input_name);
    spawn_blocking(move || {
        let reader = sync_reader(categories);
        match serde_json::from_reader::<_, Vec<XtreamCategory>>(reader) {
            Ok(xtream_categories) => Ok(xtream_categories),
            Err(err) => Err(TuliproxError::RepositoryXtream(format!(
                "Failed to process categories input {input_name_clone}: {err}"
            ))),
        }
    })
    .await
    .map_err(|err| {
        TuliproxError::RepositoryXtream(format!("Mapping xtream categories failed for input {input_name}: {err}"))
    })?
}

async fn map_to_xtream_streams(
    xtream_cluster: XtreamCluster,
    streams: DynReader,
    input_name: &Arc<str>,
) -> Result<Vec<StreamProperties>, TuliproxError> {
    let input_name_clone = Arc::clone(input_name);
    spawn_blocking(move || {
        let reader = sync_reader(streams);

        let parsed: Result<Vec<StreamProperties>, serde_json::Error> = match xtream_cluster {
            XtreamCluster::Live => serde_json::from_reader::<_, Vec<LiveStreamProperties>>(reader)
                .map(|list| list.into_iter().map(Box::new).map(StreamProperties::Live).collect()),
            XtreamCluster::Video => serde_json::from_reader::<_, Vec<VideoStreamProperties>>(reader)
                .map(|list| list.into_iter().map(Box::new).map(StreamProperties::Video).collect()),
            XtreamCluster::Series => serde_json::from_reader::<_, Vec<SeriesStreamProperties>>(reader)
                .map(|list| list.into_iter().map(Box::new).map(StreamProperties::Series).collect()),
        };

        match parsed {
            Ok(mut stream_list) => {
                for stream in &mut stream_list {
                    stream.prepare();
                }
                Ok(stream_list)
            }
            Err(err) => Err(TuliproxError::RepositoryXtream(format!(
                "Failed to map to xtream streams {xtream_cluster} for input {input_name_clone}: {err}"
            ))),
        }
    })
    .await
    .map_err(|e| {
        TuliproxError::RepositoryXtream(format!("Mapping xtream streams failed for input {input_name}: {e}"))
    })?
}

pub fn create_xtream_series_episode_url(
    url: &str,
    username: &str,
    password: &str,
    episode: &SeriesStreamDetailEpisodeProperties,
) -> Arc<str> {
    if episode.direct_source.is_empty() {
        let ext = episode.container_extension.clone();
        let stream_base_url = format!("{url}/series/{username}/{password}/{}.{ext}", episode.id);
        stream_base_url.into()
    } else {
        Arc::clone(&episode.direct_source)
    }
}

pub fn parse_xtream_series_info(
    parent_uuid: &UUIDType,
    series_info: &SeriesStreamProperties,
    group_title: &str,
    series_name: &Arc<str>,
    input: &ConfigInput,
    // Add series_release_date parameter
    series_release_date: Option<&Arc<str>>,
    parent_source_ordinal: u32,
) -> Option<Vec<PlaylistItem>> {
    let url = input.url.as_str();
    let (username, password) = (input.username.as_deref().unwrap_or(""), input.password.as_deref().unwrap_or(""));

    if let Some(episodes) = series_info.details.as_ref().and_then(|d| d.episodes.as_ref()) {
        let result: Vec<PlaylistItem> = episodes
            .iter()
            .map(|episode| {
                let episode_id = episode.id.to_string();
                let episode_url = create_xtream_series_episode_url(url, username, password, episode);

                // Create properties and inject global release date if available
                let mut episode_info = EpisodeStreamProperties::from_series(series_info, episode);
                if let Some(date) = series_release_date {
                    episode_info.series_release_date = Some(Arc::clone(date));
                }

                let mut item = PlaylistItem {
                    header: PlaylistItemHeader {
                        uuid: generate_provider_playlist_uuid(&input.name, &episode_id, PlaylistItemType::Series),
                        id: episode_id.into(),
                        // we use parent_code to track the parent series
                        parent_code: parent_uuid.intern(),
                        name: Arc::clone(series_name),
                        logo: Arc::clone(&episode.movie_image),
                        group: group_title.intern(),
                        title: Arc::clone(&episode.title),
                        url: episode_url,
                        item_type: PlaylistItemType::Series,
                        xtream_cluster: XtreamCluster::Series,
                        additional_properties: Some(StreamProperties::Episode(Box::new(episode_info))),
                        category_id: 0,
                        input_name: input.name.intern(),
                        // Keep episode ordering tied to its parent SeriesInfo to avoid cross-series ordinal overlap.
                        source_ordinal: parent_source_ordinal,
                        ..Default::default()
                    },
                };
                item.header.freeze_input_stream_id();
                item
            })
            .collect();
        return if result.is_empty() { None } else { Some(result) };
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn get_xtream_url(
    xtream_cluster: XtreamCluster,
    url: &str,
    username: &str,
    password: &str,
    stream_id: u32,
    container_extension: Option<&str>,
    live_stream_use_prefix: bool,
    live_stream_without_extension: bool,
) -> String {
    let url = trim_last_slash(url);
    let stream_base_url = match xtream_cluster {
        XtreamCluster::Live => {
            let ctx_path = if live_stream_use_prefix { "live/" } else { "" };
            let suffix = if live_stream_without_extension { "" } else { ".ts" };
            format!("{url}/{ctx_path}{username}/{password}/{stream_id}{suffix}")
        }
        XtreamCluster::Video => {
            if let Some(extension) = container_extension {
                format!("{url}/movie/{username}/{password}/{stream_id}.{extension}")
            } else {
                format!("{url}/movie/{username}/{password}/{stream_id}")
            }
        }
        XtreamCluster::Series => format!(
            "{}&action={}&series_id={stream_id}",
            get_xtream_stream_url_base(url.as_ref(), username, password),
            tuliprox_core::model::XC_ACTION_GET_SERIES_INFO
        ),
    };
    stream_base_url
}

pub fn create_xtream_url(
    xtream_cluster: XtreamCluster,
    url: &str,
    username: &str,
    password: &str,
    stream: &StreamProperties,
    live_stream_use_prefix: bool,
    live_stream_without_extension: bool,
) -> Arc<str> {
    stream.get_direct_source().unwrap_or_else(|| {
        get_xtream_url(
            xtream_cluster,
            url,
            username,
            password,
            stream.get_stream_id(),
            stream.get_container_extension().as_deref(),
            live_stream_use_prefix,
            live_stream_without_extension,
        )
        .into()
    })
}

pub async fn parse_xtream(
    input: &ConfigInput,
    xtream_cluster: XtreamCluster,
    categories: DynReader,
    streams: DynReader,
) -> Result<Option<Vec<PlaylistGroup>>, TuliproxError> {
    match map_to_xtream_category(categories, &input.name).await {
        Ok(xtream_categories) => {
            let input_name = input.name.clone();
            let url = input.url.as_str();
            let (username, password) =
                (input.username.as_deref().unwrap_or(""), input.password.as_deref().unwrap_or(""));

            match map_to_xtream_streams(xtream_cluster, streams, &input.name).await {
                Ok(xtream_streams) => {
                    let mut group_map: IndexMap<u32, XtreamCategory> =
                        xtream_categories.into_iter().map(|category| (category.category_id, category)).collect();
                    let mut unknown_grp =
                        XtreamCategory { category_id: 0u32, category_name: "Unknown".intern(), channels: vec![] };

                    let (live_stream_use_prefix, live_stream_without_extension) = (
                        input.has_flag(ConfigInputFlags::XtreamLiveStreamUsePrefix),
                        input.has_flag(ConfigInputFlags::XtreamLiveStreamWithoutExtension),
                    );

                    for stream in xtream_streams {
                        let group = group_map.get_mut(&stream.get_category_id()).unwrap_or(&mut unknown_grp);
                        let category_name = &group.category_name;
                        let stream_url = create_xtream_url(
                            xtream_cluster,
                            url,
                            username,
                            password,
                            &stream,
                            live_stream_use_prefix,
                            live_stream_without_extension,
                        );
                        let item_type = PlaylistItemType::from(xtream_cluster);
                        let mut item = PlaylistItem {
                            header: PlaylistItemHeader {
                                id: shared::utils::unique_arc_str(stream.get_stream_id().to_string()),
                                uuid: generate_provider_playlist_uuid(
                                    &input_name,
                                    &stream.get_stream_id().to_string(),
                                    item_type,
                                ),
                                name: stream.get_name(),
                                logo: stream.get_stream_icon(),
                                group: Arc::clone(category_name),
                                title: stream.get_name(),
                                url: stream_url.clone(),
                                epg_channel_id: stream.get_epg_channel_id(),
                                item_type,
                                xtream_cluster,
                                category_id: stream.get_category_id(),
                                additional_properties: Some(stream),
                                input_name: input_name.clone(),
                                ..Default::default()
                            },
                        };
                        item.header.freeze_input_stream_id();
                        group.add(item);
                    }

                    if !unknown_grp.channels.is_empty() {
                        let unknown_key = next_group_map_key(&group_map);
                        unknown_grp.category_id = unknown_key;
                        group_map.insert(unknown_key, unknown_grp);
                    }

                    // Assign source_ordinal in category-list order (primary)
                    // with stream-list position within each category (secondary).
                    // The IndexMap preserves the provider's category ordering,
                    // so a single sequential pass produces the correct ordinals.
                    let mut ordinal: u32 = 0;
                    for category in group_map.values_mut() {
                        for channel in &mut category.channels {
                            ordinal += 1;
                            channel.header.source_ordinal = ordinal;
                        }
                    }

                    Ok(Some(
                        group_map
                            .into_values()
                            .filter(|category| !category.channels.is_empty())
                            .map(|category| PlaylistGroup {
                                id: category.category_id,
                                xtream_cluster,
                                title: category.category_name,
                                channels: category.channels,
                            })
                            .collect(),
                    ))
                }
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

// Unchanged by the move to this crate; it crossed the 100-line threshold
// only because rustfmt reflowed one call across several lines here.
// Shortening it is a real refactor and does not belong in an extraction.
#[allow(clippy::too_many_lines)]
pub async fn parse_xtream_streaming<F>(
    input: &ConfigInput,
    xtream_cluster: XtreamCluster,
    categories: DynReader,
    streams: DynReader,
    mut on_item: F,
) -> Result<Vec<XtreamCategory>, TuliproxError>
where
    F: FnMut(XtreamPlaylistItem) -> Result<(), TuliproxError> + Send + 'static,
{
    // 1. Parse Categories
    let xtream_categories = map_to_xtream_category(categories, &input.name).await?;

    // 2. Prepare for Stream Parsing
    let input_name = input.name.clone();
    let url = input.url.as_str().to_string();
    let (username, password) =
        (input.username.as_deref().unwrap_or("").to_string(), input.password.as_deref().unwrap_or("").to_string());
    let live_stream_use_prefix = input.has_flag(ConfigInputFlags::XtreamLiveStreamUsePrefix);
    let live_stream_without_extension = input.has_flag(ConfigInputFlags::XtreamLiveStreamWithoutExtension);

    // Map categories for lookup
    let group_map: IndexMap<u32, Arc<str>> =
        xtream_categories.iter().map(|c| (c.category_id, c.category_name.clone())).collect();
    let unknown_group_name = "Unknown".intern();

    // Category position lookup for source_ordinal: streams are ordered by
    // category-list position (primary) then arrival order within that
    // category (secondary). We encode both into a single u32 so the
    // downstream sort-by-source_ordinal reproduces the provider's category
    // ordering without any extra fields or a second sort pass.
    //
    // Layout:  cat_position * CAT_BUCKET + within_cat_counter
    // With CAT_BUCKET = 100_000 this supports up to ~42_900 categories
    // with up to 100 000 streams each — well beyond real-world sizes.
    let cat_order: HashMap<u32, u32> =
        group_map.keys().enumerate().map(|(idx, &cat_id)| (cat_id, u32::try_from(idx).unwrap_or(u32::MAX))).collect();
    let unknown_cat_pos = u32::try_from(cat_order.len()).unwrap_or(u32::MAX);

    spawn_blocking(move || {
        let reader = sync_reader(streams);
        let mut deserializer = serde_json::Deserializer::from_reader(reader);

        let mut cat_counters: HashMap<u32, u32> = HashMap::new();
        let mut cat_source_ordinal = |cat_id: u32| -> u32 {
            let cat_pos = cat_order.get(&cat_id).copied().unwrap_or(unknown_cat_pos);
            let counter = cat_counters.entry(cat_pos).or_insert(0);
            *counter += 1;
            cat_pos.saturating_mul(CAT_BUCKET).saturating_add(*counter)
        };

        match xtream_cluster {
            XtreamCluster::Live => {
                let mut on_stream = |stream: LiveStreamProperties| {
                    let ordinal = cat_source_ordinal(stream.category_id);
                    let stream_prop = StreamProperties::Live(Box::new(stream));
                    process_stream_item(
                        &input_name,
                        &url,
                        &username,
                        &password,
                        xtream_cluster,
                        &group_map,
                        &unknown_group_name,
                        stream_prop,
                        &mut on_item,
                        live_stream_use_prefix,
                        live_stream_without_extension,
                        ordinal,
                    )
                };
                let visitor = XtreamItemVisitor { on_item: &mut on_stream, _marker: std::marker::PhantomData };
                deserializer
                    .deserialize_any(visitor)
                    .map_err(|e| TuliproxError::RepositoryXtream(format!("JSON parse error: {e}")))?;
            }
            XtreamCluster::Video => {
                let mut on_stream = |stream: VideoStreamProperties| {
                    let ordinal = cat_source_ordinal(stream.category_id);
                    let stream_prop = StreamProperties::Video(Box::new(stream));
                    process_stream_item(
                        &input_name,
                        &url,
                        &username,
                        &password,
                        xtream_cluster,
                        &group_map,
                        &unknown_group_name,
                        stream_prop,
                        &mut on_item,
                        live_stream_use_prefix,
                        live_stream_without_extension,
                        ordinal,
                    )
                };
                let visitor = XtreamItemVisitor { on_item: &mut on_stream, _marker: std::marker::PhantomData };
                deserializer
                    .deserialize_any(visitor)
                    .map_err(|e| TuliproxError::RepositoryXtream(format!("JSON parse error: {e}")))?;
            }
            XtreamCluster::Series => {
                let mut on_stream = |stream: SeriesStreamProperties| {
                    let ordinal = cat_source_ordinal(stream.category_id);
                    let stream_prop = StreamProperties::Series(Box::new(stream));
                    process_stream_item(
                        &input_name,
                        &url,
                        &username,
                        &password,
                        xtream_cluster,
                        &group_map,
                        &unknown_group_name,
                        stream_prop,
                        &mut on_item,
                        live_stream_use_prefix,
                        live_stream_without_extension,
                        ordinal,
                    )
                };
                let visitor = XtreamItemVisitor { on_item: &mut on_stream, _marker: std::marker::PhantomData };
                deserializer
                    .deserialize_any(visitor)
                    .map_err(|e| TuliproxError::RepositoryXtream(format!("JSON parse error: {e}")))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| TuliproxError::RepositoryXtream(format!("Streaming parse failed: {e}")))??;

    Ok(xtream_categories)
}

#[allow(clippy::too_many_arguments)]
fn process_stream_item<F>(
    input_name: &Arc<str>,
    url: &str,
    username: &str,
    password: &str,
    cluster: XtreamCluster,
    group_map: &IndexMap<u32, Arc<str>>,
    unknown_group_name: &Arc<str>,
    mut stream: StreamProperties,
    callback: &mut F,
    live_stream_use_prefix: bool,
    live_stream_without_extension: bool,
    source_ordinal: u32,
) -> Result<(), TuliproxError>
where
    F: FnMut(XtreamPlaylistItem) -> Result<(), TuliproxError>,
{
    stream.prepare();
    let category_id = stream.get_category_id();
    let category_name = group_map.get(&category_id).unwrap_or(unknown_group_name);
    let stream_url = create_xtream_url(
        cluster,
        url,
        username,
        password,
        &stream,
        live_stream_use_prefix,
        live_stream_without_extension,
    );

    let item_type = PlaylistItemType::from(cluster);
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            id: shared::utils::unique_arc_str(stream.get_stream_id().to_string()),
            uuid: generate_provider_playlist_uuid(input_name, &stream.get_stream_id().to_string(), item_type),
            name: stream.get_name(),
            logo: stream.get_stream_icon(),
            group: category_name.clone(),
            title: stream.get_name(),
            url: stream_url,
            epg_channel_id: stream.get_epg_channel_id(),
            item_type,
            xtream_cluster: cluster,
            additional_properties: Some(stream),
            category_id,
            source_ordinal,
            input_name: Arc::clone(input_name),
            ..Default::default()
        },
    };
    item.header.freeze_input_stream_id();

    // if let Some(StreamProperties::Series(props)) = item.header.additional_properties.as_mut() {
    //      // We need to set category_id for Series properties just like parse_xtream might expect or use?
    //      // Actually parse_xtream doesn't modify internal category_ids, but mapping to XtreamCategory struct relies on it.
    //      // Here we are creating PlaylistItem.
    //      let _ = props;
    // }

    callback(XtreamPlaylistItem::from(&item))
}

struct XtreamItemVisitor<'a, T, F> {
    on_item: &'a mut F,
    _marker: std::marker::PhantomData<T>,
}

impl<'de, T, F> serde::de::Visitor<'de> for XtreamItemVisitor<'_, T, F>
where
    T: serde::Deserialize<'de>,
    F: FnMut(T) -> Result<(), TuliproxError>,
{
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON array or an error object")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while let Some(item) = seq.next_element::<T>()? {
            (self.on_item)(item).map_err(serde::de::Error::custom)?;
        }
        Ok(())
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let val: serde_json::Value =
            serde::de::Deserialize::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
        if let Some(msg) = val.get("message").and_then(|m| m.as_str()) {
            return Err(serde::de::Error::custom(format!("Xtream API error: {msg}")));
        }
        Err(serde::de::Error::custom(format!("Expected array, got object: {val}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{map_to_xtream_streams, parse_xtream, parse_xtream_series_info, parse_xtream_streaming, CAT_BUCKET};
    use shared::{
        model::{
            SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, SeriesStreamProperties, UUIDType,
            XtreamCluster, XtreamPlaylistItem, XtreamSeriesInfo,
        },
        utils::Internable,
    };
    use std::{
        fs,
        sync::{Arc, Mutex},
    };
    use tokio::io::AsyncWriteExt;
    use tuliprox_core::{
        model::ConfigInput,
        utils::{async_file_reader, request::DynReader},
    };

    fn make_reader(content: &str) -> DynReader {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let bytes = content.as_bytes().to_vec();
        tokio::spawn(async move {
            writer.write_all(&bytes).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        Box::pin(reader)
    }

    fn test_input() -> ConfigInput {
        ConfigInput {
            name: "input".intern(),
            url: "http://provider.example".to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            ..ConfigInput::default()
        }
    }

    #[tokio::test]
    async fn xtream_live_stream_preserves_epg_channel_id_for_common_epg_matching() {
        let categories = make_reader(r#"[{"category_id":"1","category_name":"Sports"}]"#);
        let streams =
            make_reader(r#"[{"name":"Formula 1","stream_id":"100","category_id":"1","epg_channel_id":"f1.calendar"}]"#);

        let groups = parse_xtream(&test_input(), XtreamCluster::Live, categories, streams)
            .await
            .expect("parse xtream")
            .expect("groups");

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].channels[0].header.epg_channel_id.as_deref(), Some("f1.calendar"));
    }

    #[test]
    fn test_read_json_file_into_struct() {
        if fs::exists("/tmp/series-info.json").unwrap_or(false) {
            let file_content = fs::read_to_string("/tmp/series-info.json").expect("Unable to read file");
            match serde_json::from_str::<XtreamSeriesInfo>(&file_content) {
                Ok(series_info) => {
                    println!("{series_info:#?}");
                }
                Err(err) => {
                    panic!("Failed to parse json file: {err}");
                }
            }
        }
    }

    #[tokio::test]
    async fn test_read_json_stream_into_struct() -> std::io::Result<()> {
        if fs::exists("/tmp/vod_streams.json").unwrap_or(false) {
            let reader = Box::pin(async_file_reader(tokio::fs::File::open("/tmp/vod_streams.json").await?));
            match map_to_xtream_streams(XtreamCluster::Video, reader, &"test".intern()).await {
                Ok(streams) => {
                    println!("{:?}", streams.get(1));
                    println!("{:?}", streams.get(100));
                    println!("{:?}", streams.get(200));
                }
                Err(err) => {
                    panic!("Failed to parse json file: {err}");
                }
            };
        }
        Ok(())
    }

    #[test]
    fn test_xtream_item_visitor_array() {
        use serde_json::Deserializer;
        use shared::model::LiveStreamProperties;
        let data = r#"[{"name":"stream1", "stream_id": 1, "category_id": 1, "added": "0"}]"#;
        let mut deserializer = Deserializer::from_str(data);
        let mut count = 0;
        let mut on_item = |_: LiveStreamProperties| {
            count += 1;
            Ok(())
        };
        let visitor = super::XtreamItemVisitor { on_item: &mut on_item, _marker: std::marker::PhantomData };
        serde::Deserializer::deserialize_any(&mut deserializer, visitor).unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_parse_xtream_series_info_episodes_inherit_parent_source_ordinal() {
        let input = ConfigInput {
            name: "input".intern(),
            url: "http://provider.example".to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            ..ConfigInput::default()
        };

        let episode_1: SeriesStreamDetailEpisodeProperties = serde_json::from_str(
            r#"{"id":101,"episode_num":1,"season":1,"title":"S01E01","container_extension":"mp4"}"#,
        )
        .unwrap();
        let episode_2: SeriesStreamDetailEpisodeProperties = serde_json::from_str(
            r#"{"id":102,"episode_num":2,"season":1,"title":"S01E02","container_extension":"mp4"}"#,
        )
        .unwrap();

        let series_props = SeriesStreamProperties {
            details: Some(SeriesStreamDetailProperties {
                year: None,
                seasons: None,
                episodes: Some(vec![episode_1, episode_2]),
            }),
            ..SeriesStreamProperties::default()
        };
        let parent_uuid = UUIDType::from_valid_uuid("parent_uuid");

        let episodes = parse_xtream_series_info(
            &parent_uuid,
            &series_props,
            "Series Group",
            &"Series Name".intern(),
            &input,
            None,
            42,
        )
        .expect("episodes should be parsed");

        assert_eq!(episodes[0].header.source_ordinal, 42);
        assert_eq!(episodes[1].header.source_ordinal, 42);
    }

    #[test]
    fn test_parse_xtream_series_info_keeps_zero_parent_source_ordinal() {
        let input = test_input();

        let episode: SeriesStreamDetailEpisodeProperties = serde_json::from_str(
            r#"{"id":101,"episode_num":1,"season":1,"title":"S01E01","container_extension":"mp4"}"#,
        )
        .unwrap();

        let series_props = SeriesStreamProperties {
            details: Some(SeriesStreamDetailProperties { year: None, seasons: None, episodes: Some(vec![episode]) }),
            ..SeriesStreamProperties::default()
        };
        let parent_uuid = UUIDType::from_valid_uuid("parent_uuid");

        let episodes = parse_xtream_series_info(
            &parent_uuid,
            &series_props,
            "Series Group",
            &"Series Name".intern(),
            &input,
            None,
            0,
        )
        .expect("episodes should be parsed");

        assert_eq!(episodes[0].header.source_ordinal, 0);
    }

    #[tokio::test]
    async fn test_parse_xtream_streaming_source_ordinal_uses_category_then_channel_position() {
        let categories = r#"
            [
                {"category_id":"20","category_name":"News"},
                {"category_id":"10","category_name":"Sports"}
            ]
        "#;
        let streams = r#"
            [
                {"name":"sports-1","stream_id":101,"category_id":"10","added":"0"},
                {"name":"news-1","stream_id":201,"category_id":"20","added":"0"},
                {"name":"sports-2","stream_id":102,"category_id":"10","added":"0"},
                {"name":"news-2","stream_id":202,"category_id":"20","added":"0"}
            ]
        "#;

        let items: Arc<Mutex<Vec<XtreamPlaylistItem>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&items);

        parse_xtream_streaming(
            &test_input(),
            XtreamCluster::Live,
            make_reader(categories),
            make_reader(streams),
            move |item| {
                sink.lock().unwrap().push(item);
                Ok(())
            },
        )
        .await
        .unwrap();

        let mut items = items.lock().unwrap().clone();
        items.sort_by_key(|item| item.source_ordinal);

        let names: Vec<&str> = items.iter().map(|item| item.name.as_ref()).collect();
        assert_eq!(names, vec!["news-1", "news-2", "sports-1", "sports-2"]);
        assert_eq!(items[0].source_ordinal, 1);
        assert_eq!(items[1].source_ordinal, 2);
        assert_eq!(items[2].source_ordinal, CAT_BUCKET + 1);
        assert_eq!(items[3].source_ordinal, CAT_BUCKET + 2);
    }

    #[tokio::test]
    async fn test_parse_xtream_groups_multiple_unknown_categories_into_unknown_group() {
        let categories = r#"
            [
                {"category_id":"20","category_name":"Known"}
            ]
        "#;
        let streams = r#"
            [
                {"name":"unknown-999","stream_id":301,"category_id":"999","added":"0"},
                {"name":"known-1","stream_id":201,"category_id":"20","added":"0"},
                {"name":"unknown-888","stream_id":302,"category_id":"888","added":"0"}
            ]
        "#;

        let groups = parse_xtream(&test_input(), XtreamCluster::Live, make_reader(categories), make_reader(streams))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].title.as_ref(), "Known");
        assert_eq!(groups[0].channels.len(), 1);
        assert_eq!(groups[0].channels[0].header.name.as_ref(), "known-1");
        assert_eq!(groups[0].channels[0].header.source_ordinal, 1);

        assert_eq!(groups[1].title.as_ref(), "Unknown");
        let unknown_names: Vec<&str> = groups[1].channels.iter().map(|item| item.header.name.as_ref()).collect();
        assert_eq!(unknown_names, vec!["unknown-999", "unknown-888"]);
        assert_eq!(groups[1].channels[0].header.source_ordinal, 2);
        assert_eq!(groups[1].channels[1].header.source_ordinal, 3);
    }

    #[tokio::test]
    async fn test_parse_xtream_keeps_real_category_zero_and_appends_unknown_group() {
        let categories = r#"
            [
                {"category_id":"0","category_name":"Provider Zero"}
            ]
        "#;
        let streams = r#"
            [
                {"name":"zero-1","stream_id":201,"category_id":"0","added":"0"},
                {"name":"unknown-1","stream_id":301,"category_id":"999","added":"0"}
            ]
        "#;

        let groups = parse_xtream(&test_input(), XtreamCluster::Live, make_reader(categories), make_reader(streams))
            .await
            .unwrap()
            .unwrap();

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].id, 0);
        assert_eq!(groups[0].title.as_ref(), "Provider Zero");
        assert_eq!(groups[0].channels[0].header.name.as_ref(), "zero-1");
        assert_eq!(groups[0].channels[0].header.source_ordinal, 1);

        assert_eq!(groups[1].title.as_ref(), "Unknown");
        assert_ne!(groups[1].id, 0);
        assert_eq!(groups[1].channels[0].header.name.as_ref(), "unknown-1");
        assert_eq!(groups[1].channels[0].header.source_ordinal, 2);
    }

    #[test]
    fn xtream_episode_collapses_literal_null_container_extension_to_empty() {
        let parsed: SeriesStreamDetailEpisodeProperties = serde_json::from_str(
            r#"{"id":101,"episode_num":1,"season":1,"title":"S01E01","container_extension":"null"}"#,
        )
        .unwrap();
        assert!(
            parsed.container_extension.is_empty(),
            "literal \"null\" must not survive as an extension, got {:?}",
            parsed.container_extension
        );
    }

    #[tokio::test]
    async fn parse_xtream_bulk_accepts_tmdb_id_and_release_date_variants() {
        use shared::model::StreamProperties;

        let categories = r#"[{"category_id":"1","category_name":"General"}]"#;
        let vod_streams = r#"[
            {"name":"VOD Alias","stream_id":10,"category_id":"1","tmdb_id":"229594","container_extension":"mp4"},
            {"name":"VOD Canonical Wins","stream_id":11,"category_id":"1","tmdb_id":"999","tmdb":"603","container_extension":"mkv"}
        ]"#;
        let series_streams = r#"[
            {"name":"Series Alias","series_id":20,"category_id":"1","tmdb_id":"291","releaseDate":"1960-12-09"},
            {"name":"Series Lowercase Fallback","series_id":21,"category_id":"1","tmdb":null,"tmdb_id":1399,"release_date":"","releasedate":"2011-04-17"}
        ]"#;

        let vod_items: Arc<Mutex<Vec<XtreamPlaylistItem>>> = Arc::new(Mutex::new(Vec::new()));
        let vod_sink = Arc::clone(&vod_items);
        parse_xtream_streaming(
            &test_input(),
            XtreamCluster::Video,
            make_reader(categories),
            make_reader(vod_streams),
            move |item| {
                vod_sink.lock().unwrap().push(item);
                Ok(())
            },
        )
        .await
        .unwrap();

        {
            let vod_items = vod_items.lock().unwrap();
            assert_eq!(vod_items.len(), 2);
            match vod_items[0].additional_properties.as_ref() {
                Some(StreamProperties::Video(video)) => assert_eq!(video.tmdb, Some(229_594)),
                other => panic!("expected video properties, got {other:?}"),
            }
            match vod_items[1].additional_properties.as_ref() {
                Some(StreamProperties::Video(video)) => assert_eq!(video.tmdb, Some(603)),
                other => panic!("expected video properties, got {other:?}"),
            }
        }

        let series_groups =
            parse_xtream(&test_input(), XtreamCluster::Series, make_reader(categories), make_reader(series_streams))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(series_groups.len(), 1);
        assert_eq!(series_groups[0].channels.len(), 2);

        match series_groups[0].channels[0].header.additional_properties.as_ref() {
            Some(StreamProperties::Series(series)) => {
                assert_eq!(series.tmdb, Some(291));
                assert_eq!(series.release_date.as_deref(), Some("1960-12-09"));
            }
            other => panic!("expected series properties, got {other:?}"),
        }
        match series_groups[0].channels[1].header.additional_properties.as_ref() {
            Some(StreamProperties::Series(series)) => {
                assert_eq!(series.tmdb, Some(1399));
                assert_eq!(series.release_date.as_deref(), Some("2011-04-17"));
            }
            other => panic!("expected series properties, got {other:?}"),
        }
    }
}
