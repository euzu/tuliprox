use super::*;
use crate::model::{PlaylistItemType, VirtualId, XtreamCluster, XtreamPlaylistItem, XtreamSeriesInfo, XtreamVideoInfo};
use serde_json::json;

#[test]
fn genre_reads_from_wherever_the_variant_keeps_it() {
    let mut video = StreamProperties::Video(Box::default());
    assert_eq!(video.genre(), None, "video with no details has no genre");
    assert!(video.set_genre("Action"), "video accepts a genre");
    assert_eq!(video.genre().map(Arc::as_ref), Some("Action"), "video keeps it under details");
    // Setting again goes through the existing details rather than replacing them.
    assert!(video.set_genre("Drama"));
    assert_eq!(video.genre().map(Arc::as_ref), Some("Drama"));

    let mut series = StreamProperties::Series(Box::default());
    assert_eq!(series.genre(), None);
    assert!(series.set_genre("Comedy"), "series accepts a genre");
    assert_eq!(series.genre().map(Arc::as_ref), Some("Comedy"), "series keeps it inline");
}

#[test]
fn live_and_episode_have_no_genre_and_refuse_to_take_one() {
    // EpisodeStreamProperties has no Default impl, but every field is
    // #[serde(default)], so an empty object builds one.
    let episode: EpisodeStreamProperties =
        serde_json::from_value(json!({})).expect("episode properties default from an empty object");
    for mut props in [StreamProperties::Live(Box::default()), StreamProperties::Episode(Box::new(episode))] {
        assert_eq!(props.genre(), None);
        assert!(!props.set_genre("Action"), "this variant has no genre to set");
        assert_eq!(props.genre(), None);
    }
}

fn sample_video_info(tmdb_id: &str) -> XtreamVideoInfo {
    serde_json::from_value(json!({
        "info": {
            "name": "Fetched Movie",
            "tmdb_id": tmdb_id,
            "movie_image": "https://img.example/movie.jpg",
            "video": { "codec": "h264" },
            "audio": { "codec": "aac" }
        },
        "movie_data": {
            "name": "Fetched Movie",
            "category_id": "99",
            "stream_id": "4242",
            "direct_source": "https://cdn.example/stream.mkv",
            "added": "1700000000",
            "container_extension": "mkv"
        }
    }))
    .expect("sample XtreamVideoInfo should deserialize")
}

fn existing_video_item() -> XtreamPlaylistItem {
    XtreamPlaylistItem {
        virtual_id: VirtualId::new(1),
        provider_id: 1001,
        name: "Existing".into(),
        logo: "".into(),
        logo_small: "".into(),
        group: "".into(),
        title: "Existing title".into(),
        parent_code: "".into(),
        rec: "".into(),
        url: "https://provider.example/stream".into(),
        epg_channel_id: None,
        xtream_cluster: XtreamCluster::Video,
        additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
            rating: Some(7.5),
            rating_5based: Some(3.7),
            stream_type: Some("legacy-type".into()),
            trailer: Some("legacy-trailer".into()),
            tmdb: Some(7788),
            is_adult: 1,
            imdb: Some(133_093),
            imdb_rating: Some(8.7),
            imdb_votes: Some(2_000_000),
            effective_rating: Some(8.7),
            ..Default::default()
        }))),
        item_type: PlaylistItemType::Video,
        category_id: 99,
        input_name: "input".into(),
        channel_no: 0,
        source_ordinal: 0,
        input_stream_id: "1001".into(),
        upstream_user_agent: None,
        input_url: "".into(),
    }
}

#[test]
fn from_info_without_existing_keeps_fetched_metadata() {
    let info = sample_video_info("12345");

    let props = VideoStreamProperties::from_info_without_existing(&info);
    let details = props.details.expect("details should be present");

    assert_eq!(props.name.as_ref(), "Fetched Movie");
    assert_eq!(props.stream_id, 4242);
    assert_eq!(props.tmdb, Some(12345));
    assert_eq!(props.stream_type.as_deref(), Some("movie"));
    assert!(details.video.is_some());
    assert!(details.audio.is_some());
}

#[test]
fn from_info_with_existing_keeps_existing_overrides() {
    let info = sample_video_info("");
    let existing = existing_video_item();

    let props = VideoStreamProperties::from_info(&info, &existing);

    assert_eq!(props.rating, Some(7.5));
    assert_eq!(props.rating_5based, Some(3.7));
    assert_eq!(props.stream_type.as_deref(), Some("legacy-type"));
    assert_eq!(props.trailer.as_deref(), Some("legacy-trailer"));
    assert_eq!(props.tmdb, Some(7788));
    assert_eq!(props.is_adult, 1);
    assert_eq!(props.imdb, Some(133_093));
    assert_eq!(props.imdb_rating, Some(8.7));
    assert_eq!(props.imdb_votes, Some(2_000_000));
    assert_eq!(props.effective_rating, Some(8.7));
}

#[test]
fn from_series_info_preserves_episode_plot() {
    let info: XtreamSeriesInfo = serde_json::from_value(json!({
        "info": {
            "name": "Example Show"
        },
        "episodes": {
            "1": [{
                "id": 101,
                "episode_num": 1,
                "season": 1,
                "title": "Pilot",
                "container_extension": "mkv",
                "info": {
                    "air_date": "2024-01-01",
                    "plot": "Episode plot",
                    "movie_image": "https://img.example/still.jpg"
                }
            }]
        }
    }))
    .expect("sample XtreamSeriesInfo should deserialize");

    let props = SeriesStreamProperties::from_info_without_existing(&info, 7);
    let episode = props
        .details
        .and_then(|details| details.episodes)
        .and_then(|episodes| episodes.first().cloned())
        .expect("episode should be mapped");

    assert_eq!(episode.plot.as_deref(), Some("Episode plot"));
}

#[test]
fn normalize_episode_title_injects_missing_episode_code() {
    let normalized = normalize_episode_title(&"Pilot".into(), &"Example Show".into(), 1, 2);
    assert_eq!(normalized.as_ref(), "S01E02 - Pilot");
}

#[test]
fn normalize_episode_title_replaces_series_name_only_with_episode_code() {
    let normalized = normalize_episode_title(&"Example Show".into(), &"Example Show".into(), 1, 2);
    assert_eq!(normalized.as_ref(), "S01E02");
}

#[test]
fn normalize_episode_title_keeps_existing_episode_code() {
    let normalized = normalize_episode_title(&"S01E02".into(), &"Example Show".into(), 1, 2);
    assert_eq!(normalized.as_ref(), "S01E02");
}

#[test]
fn catchup_messagepack_round_trip_preserves_archive_window() -> Result<(), Box<dyn std::error::Error>> {
    for window in [None, Some(14400)] {
        let catchup = CatchupProperties {
            mode: Some("fs".into()),
            days: Some("10".into()),
            source: Some("https://host/channel/archive-{utc}-{duration}.m3u8?token=a%2Fb".into()),
            time: None,
            correction: Some("0".into()),
            catchup_type: Some("flussonic".into()),
            extra_attributes: vec![super::CatchupAttribute { name: "catchup-extra".into(), value: "keep".into() }],
            flussonic_archive_max_duration_secs: window,
        };
        let encoded = rmp_serde::to_vec(&catchup)?;
        let restored: CatchupProperties = rmp_serde::from_slice(&encoded)?;
        assert_eq!(restored, catchup);

        let properties = StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup: Some(catchup),
            ..LiveStreamProperties::default()
        }));
        let encoded = rmp_serde::to_vec(&properties)?;
        let restored: StreamProperties = rmp_serde::from_slice(&encoded)?;
        assert_eq!(restored, properties);
    }
    Ok(())
}

#[test]
fn catchup_messagepack_reads_legacy_records_without_changing_encoding() -> Result<(), Box<dyn std::error::Error>> {
    // The seven-field positional layout is independent of the current struct definition.
    let legacy_fields = (
        Some("fs"),
        Some("10"),
        Some("https://host/channel/archive-{utc}-{duration}.m3u8?token=a%2Fb"),
        None::<&str>,
        Some("0"),
        Some("flussonic"),
        vec![("catchup-extra", "keep")],
    );
    let encoded = rmp_serde::to_vec(&legacy_fields)?;
    let restored: CatchupProperties = rmp_serde::from_slice(&encoded)?;
    assert_eq!(restored.flussonic_archive_max_duration_secs, None);
    assert_eq!(restored.mode.as_deref(), Some("fs"));
    assert_eq!(restored.days.as_deref(), Some("10"));
    assert_eq!(restored.source.as_deref(), legacy_fields.2);
    assert_eq!(restored.time, None);
    assert_eq!(restored.correction.as_deref(), Some("0"));
    assert_eq!(restored.catchup_type.as_deref(), Some("flussonic"));
    assert_eq!(
        restored.extra_attributes,
        vec![super::CatchupAttribute { name: "catchup-extra".into(), value: "keep".into() }]
    );
    assert_eq!(rmp_serde::to_vec(&restored)?, encoded);
    Ok(())
}

#[test]
fn old_video_stream_properties_without_imdb_fields_still_decodes() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(serde::Serialize)]
    struct LegacyVideoStreamProperties {
        name: Arc<str>,
        category_id: u32,
        stream_id: u32,
        stream_icon: Arc<str>,
        direct_source: Arc<str>,
        custom_sid: Option<Arc<str>>,
        added: Arc<str>,
        container_extension: Arc<str>,
        rating: Option<f64>,
        rating_5based: Option<f64>,
        stream_type: Option<Arc<str>>,
        trailer: Option<Arc<str>>,
        tmdb: Option<u32>,
        is_adult: i32,
        details: Option<VideoStreamDetailProperties>,
        plugin_fingerprint: Option<Arc<str>>,
    }

    let legacy = LegacyVideoStreamProperties {
        name: "Movie".into(),
        category_id: 1,
        stream_id: 10,
        stream_icon: "icon".into(),
        direct_source: "src".into(),
        custom_sid: None,
        added: "2026".into(),
        container_extension: "mp4".into(),
        rating: Some(8.0),
        rating_5based: Some(4.0),
        stream_type: Some("movie".into()),
        trailer: None,
        tmdb: Some(123),
        is_adult: 0,
        details: None,
        plugin_fingerprint: Some("fp".into()),
    };
    let encoded = rmp_serde::to_vec(&legacy)?;
    let decoded: VideoStreamProperties = rmp_serde::from_slice(&encoded)?;

    assert_eq!(decoded.name.as_ref(), "Movie");
    assert_eq!(decoded.plugin_fingerprint.as_deref(), Some("fp"));
    assert_eq!(decoded.imdb, None);
    assert_eq!(decoded.imdb_rating, None);
    assert_eq!(decoded.imdb_votes, None);
    assert_eq!(decoded.effective_rating, None);
    Ok(())
}

#[test]
fn live_catchup_only_counts_as_details() {
    let props = StreamProperties::Live(Box::new(LiveStreamProperties {
        catchup: Some(CatchupProperties { mode: Some("append".into()), ..CatchupProperties::default() }),
        ..LiveStreamProperties::default()
    }));

    assert!(props.has_details());
}

#[test]
fn native_flussonic_mode_is_canonical_and_respects_mode_precedence() {
    for (value, expected) in [
        ("fs", Some("flussonic")),
        ("FLUSSONIC", Some("flussonic")),
        ("flussonic-hls", Some("flussonic")),
        ("Flussonic-TS", Some("flussonic-ts")),
        ("append", None),
    ] {
        let catchup = CatchupProperties { mode: Some(value.into()), ..CatchupProperties::default() };
        assert_eq!(catchup.native_flussonic_player_mode(), expected);
    }

    // BitTV often ships catchup="append"/"shift" with catchup-type="flussonic".
    // catchup-type must win so path-rewrite archive stays Flussonic (v3.3.81).
    let conflicting = CatchupProperties {
        mode: Some("append".into()),
        catchup_type: Some("flussonic".into()),
        ..CatchupProperties::default()
    };
    assert_eq!(conflicting.effective_mode(), Some("flussonic"));
    assert!(conflicting.is_flussonic());
    assert_eq!(conflicting.native_flussonic_player_mode(), Some("flussonic"));

    let shift_type_wins = CatchupProperties {
        mode: Some("flussonic".into()),
        catchup_type: Some("shift".into()),
        ..CatchupProperties::default()
    };
    assert_eq!(shift_type_wins.effective_mode(), Some("shift"));
    assert!(!shift_type_wins.is_flussonic());
    assert_eq!(shift_type_wins.native_flussonic_player_mode(), None);

    let whitespace_type = CatchupProperties {
        mode: Some("append".into()),
        catchup_type: Some("  ".into()),
        ..CatchupProperties::default()
    };
    assert_eq!(whitespace_type.effective_mode(), Some("append"));
    assert_eq!(whitespace_type.append_player_type(), Some("append"));
}

#[test]
fn positive_live_bitrate_counts_as_details() {
    let props = StreamProperties::Live(Box::new(LiveStreamProperties {
        bitrate: 2_500_000,
        ..LiveStreamProperties::default()
    }));

    assert!(props.has_details());
}

#[test]
fn live_bitrate_deserializes_from_string_and_defaults_when_missing() {
    let measured: LiveStreamProperties =
        serde_json::from_value(json!({ "bitrate": "2500000" })).expect("string bitrate should deserialize");
    let unknown: LiveStreamProperties = serde_json::from_value(json!({})).expect("missing bitrate should deserialize");

    assert_eq!(measured.bitrate, 2_500_000);
    assert_eq!(unknown.bitrate, 0);
}

#[test]
fn merge_learned_live_metadata_preserves_existing_values_and_higher_bitrate() {
    let mut current = LiveStreamProperties {
        video: Some("current-video".into()),
        bitrate: 1_500_000,
        last_probed_timestamp: Some(200),
        ..LiveStreamProperties::default()
    };
    let previous = LiveStreamProperties {
        video: Some("previous-video".into()),
        audio: Some("previous-audio".into()),
        bitrate: 2_500_000,
        last_probed_timestamp: Some(100),
        last_success_timestamp: Some(150),
        ..LiveStreamProperties::default()
    };

    assert!(current.merge_learned_metadata_from(&previous));
    assert_eq!(current.video.as_deref(), Some("current-video"));
    assert_eq!(current.audio.as_deref(), Some("previous-audio"));
    assert_eq!(current.bitrate, 2_500_000);
    assert_eq!(current.last_probed_timestamp, Some(200));
    assert_eq!(current.last_success_timestamp, Some(150));
}

#[test]
fn archive_info_keeps_provider_zero_archive_and_drops_switched_off_channel() {
    let provider_zero = StreamProperties::Live(Box::new(LiveStreamProperties {
        tv_archive: Some(0),
        tv_archive_duration: Some(0),
        ..LiveStreamProperties::default()
    }));
    assert_eq!(archive_info(Some(&provider_zero), "3"), (true, Some(3)));
    assert_eq!(archive_info(Some(&provider_zero), ""), (false, None));

    let switched_off = StreamProperties::Live(Box::new(LiveStreamProperties {
        tv_archive: Some(0),
        tv_archive_duration: Some(0),
        catchup_disabled: true,
        ..LiveStreamProperties::default()
    }));
    assert_eq!(archive_info(Some(&switched_off), "3"), (false, None));
    assert_eq!(archive_info(Some(&switched_off), ""), (false, None));
}

#[test]
fn catchup_switch_off_marker_is_set_only_by_zero_limit() {
    let mut provider_zero =
        LiveStreamProperties { tv_archive: Some(0), tv_archive_duration: Some(0), ..LiveStreamProperties::default() };
    assert!(!provider_zero.is_catchup_switched_off());
    assert!(!provider_zero.set_catchup_days(3));
    assert!(!provider_zero.catchup_disabled);
    assert!(provider_zero.set_catchup_days(0));
    assert!(provider_zero.catchup_disabled);
    assert_eq!(provider_zero.catchup_window(), None);
    assert!(!provider_zero.set_catchup_days(3));
    assert!(provider_zero.catchup_disabled);

    let mut enabled = LiveStreamProperties {
        tv_archive: Some(1),
        tv_archive_duration: Some(7),
        catchup: Some(CatchupProperties { days: Some("7".intern()), ..CatchupProperties::default() }),
        ..LiveStreamProperties::default()
    };
    assert!(enabled.set_catchup_days(1));
    assert_eq!(enabled.tv_archive_duration, Some(1));
    assert!(!enabled.catchup_disabled);
    assert!(enabled.set_catchup_days(0));
    assert!(enabled.catchup_disabled);
    assert_eq!(enabled.catchup, None);
}

#[test]
fn catchup_limit_caps_only_the_explicitly_limited_channel() {
    let mut limited =
        LiveStreamProperties { tv_archive: Some(1), tv_archive_duration: Some(7), ..LiveStreamProperties::default() };
    assert_eq!(limited.catchup_limit, None);
    assert_eq!(limited.effective_replay_days(7), 7);
    assert!(limited.set_catchup_days(1));
    assert_eq!(limited.catchup_limit, Some(1));
    assert_eq!(limited.effective_replay_days(7), 1);
    assert_eq!(limited.effective_replay_days(1), 1);
    assert!(limited.set_catchup_days(0));
    assert_eq!(limited.catchup_limit, None);

    // A provider window without an operator limit leaves replay unchanged.
    let provider_only =
        LiveStreamProperties { tv_archive: Some(1), tv_archive_duration: Some(3), ..LiveStreamProperties::default() };
    assert_eq!(provider_only.effective_replay_days(7), 7);
}

#[test]
fn merge_learned_live_metadata_keeps_own_catchup_switch_off_marker() {
    let mut current = LiveStreamProperties { catchup_disabled: true, ..LiveStreamProperties::default() };
    let previous = LiveStreamProperties {
        audio: Some("previous-audio".into()),
        bitrate: 2_500_000,
        ..LiveStreamProperties::default()
    };
    assert!(current.merge_learned_metadata_from(&previous));
    assert!(current.catchup_disabled);

    let mut current = LiveStreamProperties::default();
    let previous =
        LiveStreamProperties { catchup_disabled: true, bitrate: 2_500_000, ..LiveStreamProperties::default() };
    assert!(current.merge_learned_metadata_from(&previous));
    assert!(!current.catchup_disabled);
}

#[test]
fn live_properties_without_marker_field_still_decode_from_messagepack() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(serde::Serialize)]
    struct LegacyLiveStreamProperties {
        name: String,
        category_id: u32,
        stream_id: u32,
        stream_icon: String,
        direct_source: String,
        custom_sid: Option<String>,
        added: Option<String>,
        stream_type: Option<String>,
        epg_channel_id: Option<String>,
        tv_archive: Option<i32>,
        tv_archive_duration: Option<i32>,
        is_adult: i32,
        video: Option<String>,
        audio: Option<String>,
        last_probed_timestamp: Option<i64>,
        last_success_timestamp: Option<i64>,
        catchup: Option<CatchupProperties>,
        bitrate: u32,
    }

    let legacy = LegacyLiveStreamProperties {
        name: "Channel 7".to_string(),
        category_id: 0,
        stream_id: 7,
        stream_icon: String::new(),
        direct_source: String::new(),
        custom_sid: None,
        added: None,
        stream_type: None,
        epg_channel_id: Some("channel.7".to_string()),
        tv_archive: Some(0),
        tv_archive_duration: Some(0),
        is_adult: 0,
        video: None,
        audio: None,
        last_probed_timestamp: None,
        last_success_timestamp: None,
        catchup: None,
        bitrate: 0,
    };
    let decoded: LiveStreamProperties = rmp_serde::from_slice(&rmp_serde::to_vec(&legacy)?)?;
    assert_eq!(decoded.stream_id, 7);
    assert_eq!(decoded.tv_archive, Some(0));
    assert!(!decoded.catchup_disabled);
    assert!(!decoded.is_catchup_switched_off());

    let switched_off = LiveStreamProperties { catchup_disabled: true, ..LiveStreamProperties::default() };
    let restored: LiveStreamProperties = rmp_serde::from_slice(&rmp_serde::to_vec(&switched_off)?)?;
    assert!(restored.catchup_disabled);
    Ok(())
}

#[test]
fn resource_field_names_exclude_stream_urls() {
    for resource in [
        "logo",
        "logo_small",
        "cover",
        "movie_image",
        "nfo_cover_big",
        "backdrop_path",
        "backdrop_path1",
        "nfo_backdrop_path",
        "nfo_s_2_cover",
        "nfo_ep_2_5_movie_image",
    ] {
        assert!(is_resource_field_name(resource), "{resource}");
    }
    for not_a_resource in ["url", "name", "chno", "caption", "epg_channel_id", "stream_url", "nfo_s_2_title"] {
        assert!(!is_resource_field_name(not_a_resource), "{not_a_resource}");
    }
}

#[test]
fn movie_backdrop_resource_resolves_the_published_index() {
    let movie = StreamProperties::Video(Box::new(VideoStreamProperties {
        details: Some(VideoStreamDetailProperties {
            backdrop_path: Some(vec!["first".into(), "second".into()]),
            ..Default::default()
        }),
        ..Default::default()
    }));
    for (field, expected) in [
        ("nfo_backdrop_path", Some("first")),
        ("nfo_backdrop_path_0", Some("first")),
        ("nfo_backdrop_path_1", Some("second")),
        ("nfo_backdrop_path_2", None),
    ] {
        assert!(is_resource_field_name(field));
        assert_eq!(movie.resolve_resource_url(field).as_deref(), expected, "{field}");
    }
    for field in ["nfo_backdrop_path_", "nfo_backdrop_path_x", "nfo_backdrop_path_+1"] {
        assert!(!is_resource_field_name(field), "{field}");
        assert!(movie.resolve_resource_url(field).is_none());
    }
}

#[test]
fn series_backdrop_resource_resolves_the_published_index() {
    let series = StreamProperties::Series(Box::new(SeriesStreamProperties {
        backdrop_path: Some(vec!["first".into(), "second".into()]),
        ..Default::default()
    }));
    for (field, expected) in [
        ("backdrop_path", Some("first")),
        ("backdrop_path_0", Some("first")),
        ("backdrop_path_1", Some("second")),
        ("backdrop_path_2", None),
    ] {
        assert_eq!(series.resolve_resource_url(field).as_deref(), expected, "{field}");
    }
    for field in ["backdrop_path_", "backdrop_path_x", "backdrop_path_+1"] {
        assert!(series.resolve_resource_url(field).is_none(), "{field}");
    }
}

#[test]
fn archive_info_uses_one_rule_for_indicator_and_duration() {
    let live = |archive: Option<i32>, duration: Option<i32>, catchup_days: Option<&str>| {
        StreamProperties::Live(Box::new(LiveStreamProperties {
            tv_archive: archive,
            tv_archive_duration: duration,
            catchup: catchup_days
                .map(|days| CatchupProperties { days: Some(days.intern()), ..CatchupProperties::default() }),
            ..LiveStreamProperties::default()
        }))
    };

    assert_eq!(archive_info(None, ""), (false, None));
    assert_eq!(archive_info(None, "  "), (false, None));
    assert_eq!(archive_info(Some(&live(Some(0), None, None)), ""), (false, None));
    assert_eq!(archive_info(Some(&live(Some(-1), None, None)), ""), (false, None));
    assert_eq!(archive_info(Some(&live(Some(1), Some(7), None)), ""), (true, Some(7)));
    assert_eq!(archive_info(Some(&live(Some(1), Some(0), Some("5"))), ""), (true, Some(5)));
    assert_eq!(archive_info(Some(&live(Some(1), Some(-3), Some("5"))), ""), (true, Some(5)));
    assert_eq!(archive_info(Some(&live(Some(1), None, None)), ""), (true, None));
    assert_eq!(archive_info(None, "12"), (true, Some(12)));
    assert_eq!(archive_info(None, "0"), (true, None));
}

#[test]
fn test_effective_rating_tenths() {
    let make_video = |rating: Option<f32>| {
        StreamProperties::Video(Box::new(VideoStreamProperties {
            effective_rating: rating,
            ..VideoStreamProperties::default()
        }))
    };

    // None
    assert_eq!(make_video(None).effective_rating_tenths(), None);

    // NaN
    assert_eq!(make_video(Some(f32::NAN)).effective_rating_tenths(), None);

    // negative
    assert_eq!(make_video(Some(-1.0)).effective_rating_tenths(), None);
    assert_eq!(make_video(Some(-0.1)).effective_rating_tenths(), None);

    // 6.45 -> 65
    assert_eq!(make_video(Some(6.45)).effective_rating_tenths(), Some(65));

    // 10.0 -> 100
    assert_eq!(make_video(Some(10.0)).effective_rating_tenths(), Some(100));

    // Boundary and edge cases
    assert_eq!(make_video(Some(0.0)).effective_rating_tenths(), Some(0));
    assert_eq!(make_video(Some(100.0)).effective_rating_tenths(), Some(1000));
    assert_eq!(make_video(Some(150.0)).effective_rating_tenths(), Some(1000));
    assert_eq!(make_video(Some(f32::INFINITY)).effective_rating_tenths(), None);
    assert_eq!(make_video(Some(f32::NEG_INFINITY)).effective_rating_tenths(), None);

    // Series
    let series = StreamProperties::Series(Box::new(SeriesStreamProperties {
        effective_rating: Some(8.5),
        ..SeriesStreamProperties::default()
    }));
    assert_eq!(series.effective_rating_tenths(), Some(85));

    // Live has no rating
    assert_eq!(StreamProperties::Live(Box::default()).effective_rating_tenths(), None);
}

#[test]
fn provider_json_with_unexpected_imdb_values_still_decodes() {
    let json = r#"{"name":"Movie","stream_id":1,"imdb":"tt0133093","imdb_rating":"n/a","imdb_votes":{"x":1},
        "effective_rating":true}"#;
    let props: VideoStreamProperties = serde_json::from_str(json).expect("provider json decodes");
    assert_eq!(props.imdb, Some(133_093));
    assert_eq!(props.imdb_rating, None);
    assert_eq!(props.imdb_votes, None);
    assert_eq!(props.effective_rating, None);
    let series: SeriesStreamProperties =
        serde_json::from_str(r#"{"name":"Show","series_id":2,"imdb":"tt0903747","imdb_votes":"12"}"#)
            .expect("provider json decodes");
    assert_eq!(series.imdb, Some(903_747));
    assert_eq!(series.imdb_votes, Some(12));
}

#[test]
fn provider_bulk_tmdb_id_and_release_date_aliases_decode() {
    let video: VideoStreamProperties =
        serde_json::from_str(r#"{"name":"Movie","stream_id":1,"tmdb_id":"229594"}"#).expect("video decodes");
    assert_eq!(video.tmdb, Some(229_594));

    let series: SeriesStreamProperties =
        serde_json::from_str(r#"{"name":"Show","series_id":2,"tmdb_id":"291","releaseDate":"1960-12-09"}"#)
            .expect("series decodes");
    assert_eq!(series.tmdb, Some(291));
    assert_eq!(series.release_date.as_deref(), Some("1960-12-09"));

    // Lowercase `releasedate` is what the VOD/episode metadata uses.
    let lowercase: SeriesStreamProperties =
        serde_json::from_str(r#"{"name":"Show","series_id":2,"releasedate":"1961-01-01"}"#)
            .expect("series with lowercase release date decodes");
    assert_eq!(lowercase.release_date.as_deref(), Some("1961-01-01"));
}

#[test]
fn aliases_do_not_change_serialized_field_names() {
    let series = SeriesStreamProperties {
        release_date: Some("1960-12-09".into()),
        tmdb: Some(291),
        ..SeriesStreamProperties::default()
    };
    let value = serde_json::to_value(&series).expect("series serializes");
    assert_eq!(value.get("release_date").and_then(|v| v.as_str()), Some("1960-12-09"));
    assert_eq!(value.get("tmdb").and_then(serde_json::Value::as_u64), Some(291));
    assert!(value.get("releaseDate").is_none(), "alias must not become an output field");
    assert!(value.get("releasedate").is_none(), "alias must not become an output field");
    assert!(value.get("tmdb_id").is_none(), "alias must not become an output field");

    let video = VideoStreamProperties { tmdb: Some(603), ..VideoStreamProperties::default() };
    let video_value = serde_json::to_value(&video).expect("video serializes");
    assert_eq!(video_value.get("tmdb").and_then(serde_json::Value::as_u64), Some(603));
    assert!(video_value.get("tmdb_id").is_none(), "alias must not become an output field");
}

#[test]
fn tmdb_and_release_date_aliases_treat_null_and_blank_as_missing() {
    let video: VideoStreamProperties =
        serde_json::from_str(r#"{"name":"Movie","stream_id":1,"tmdb_id":null}"#).expect("video decodes");
    assert_eq!(video.tmdb, None);

    let series: SeriesStreamProperties =
        serde_json::from_str(r#"{"name":"Show","series_id":2,"tmdb_id":null,"releaseDate":"   "}"#)
            .expect("series decodes");
    assert_eq!(series.tmdb, None);
    assert_eq!(series.release_date, None);
}

#[test]
fn canonical_and_alias_keys_coexist_and_canonical_wins() {
    let series: SeriesStreamProperties = serde_json::from_str(
        r#"{"name":"Show","series_id":2,"tmdb":291,"tmdb_id":"999","release_date":"1960-12-09","releaseDate":"1999-01-01","releasedate":"2000-01-01"}"#,
    )
    .expect("series with canonical and alias keys decodes");
    assert_eq!(series.tmdb, Some(291));
    assert_eq!(series.release_date.as_deref(), Some("1960-12-09"));

    let alias_first: SeriesStreamProperties = serde_json::from_str(
        r#"{"name":"Show","series_id":2,"tmdb_id":"999","tmdb":291,"releaseDate":"1999-01-01","release_date":"1960-12-09"}"#,
    )
    .expect("series with alias-first keys decodes");
    assert_eq!(alias_first.tmdb, Some(291));
    assert_eq!(alias_first.release_date.as_deref(), Some("1960-12-09"));

    let video: VideoStreamProperties = serde_json::from_str(r#"{"name":"Movie","stream_id":1,"tmdb":7,"tmdb_id":"8"}"#)
        .expect("video with canonical and alias keys decodes");
    assert_eq!(video.tmdb, Some(7));

    let bulk: Vec<SeriesStreamProperties> = serde_json::from_str(
        r#"[{"name":"Show","series_id":2,"tmdb":291,"tmdb_id":999,"release_date":"1960-12-09","releaseDate":"1999-01-01"}]"#,
    )
    .expect("bulk series list with canonical and alias keys decodes");
    assert_eq!(bulk[0].tmdb, Some(291));
    assert_eq!(bulk[0].release_date.as_deref(), Some("1960-12-09"));
}

#[test]
fn null_and_whitespace_canonical_values_yield_to_aliases() {
    let series: SeriesStreamProperties = serde_json::from_str(
        r#"{"name":"Show","series_id":2,"tmdb":null,"tmdb_id":"12345","release_date":null,"releaseDate":"1960-12-09"}"#,
    )
    .expect("series with null canonical values decodes");
    assert_eq!(series.tmdb, Some(12_345));
    assert_eq!(series.release_date.as_deref(), Some("1960-12-09"));

    let video: VideoStreamProperties =
        serde_json::from_str(r#"{"name":"Movie","stream_id":1,"tmdb":null,"tmdb_id":"12345"}"#)
            .expect("video with null canonical value decodes");
    assert_eq!(video.tmdb, Some(12_345));

    let empty: SeriesStreamProperties =
        serde_json::from_str(r#"{"name":"Show","series_id":2,"release_date":"  ","releasedate":"1960-12-09"}"#)
            .expect("series with whitespace canonical date decodes");
    assert_eq!(empty.release_date.as_deref(), Some("1960-12-09"));
}

#[test]
fn btree_msgpack_and_ciborium_compatibility_for_alias_aware_types() {
    let series = SeriesStreamProperties {
        name: "Show".into(),
        series_id: 42,
        tmdb: Some(291),
        release_date: Some("1960-12-09".into()),
        ..SeriesStreamProperties::default()
    };
    let video = VideoStreamProperties {
        name: "Movie".into(),
        stream_id: 77,
        tmdb: Some(603),
        year: Some(1999),
        ..VideoStreamProperties::default()
    };

    let series_compact = rmp_serde::to_vec(&series).expect("series compact msgpack");
    let series_array: Vec<serde_json::Value> =
        rmp_serde::from_slice(&series_compact).expect("series compact encodes as positional array");
    assert_eq!(series_array.len(), 23, "SeriesStreamProperties positional arity must stay 23");

    for bytes in [series_compact, rmp_serde::to_vec_named(&series).expect("series named msgpack")] {
        let decoded: SeriesStreamProperties = rmp_serde::from_slice(&bytes).expect("series msgpack decode");
        assert_eq!(decoded, series);
    }

    let video_compact = rmp_serde::to_vec(&video).expect("video compact msgpack");
    let video_array: Vec<serde_json::Value> =
        rmp_serde::from_slice(&video_compact).expect("video compact encodes as positional array");
    assert_eq!(video_array.len(), 22, "VideoStreamProperties positional arity must stay 22");

    for bytes in [video_compact, rmp_serde::to_vec_named(&video).expect("video named msgpack")] {
        let decoded: VideoStreamProperties = rmp_serde::from_slice(&bytes).expect("video msgpack decode");
        assert_eq!(decoded, video);
    }

    let series_bin = crate::utils::bin_serialize(&series).expect("series ciborium encode");
    let series_bin_decoded: SeriesStreamProperties =
        crate::utils::bin_deserialize(&series_bin).expect("series ciborium decode");
    assert_eq!(series_bin_decoded, series);

    let video_bin = crate::utils::bin_serialize(&video).expect("video ciborium encode");
    let video_bin_decoded: VideoStreamProperties =
        crate::utils::bin_deserialize(&video_bin).expect("video ciborium decode");
    assert_eq!(video_bin_decoded, video);
}

#[test]
fn legacy_truncated_positional_series_record_decodes_cleanly() {
    #[derive(serde::Serialize)]
    struct LegacySeriesStreamProperties {
        name: &'static str,
        category_id: u32,
        series_id: u32,
        backdrop_path: Option<Vec<String>>,
        cast: &'static str,
        cover: &'static str,
        director: &'static str,
        episode_run_time: Option<&'static str>,
        genre: Option<&'static str>,
        last_modified: Option<&'static str>,
        plot: Option<&'static str>,
        rating: f64,
        rating_5based: f64,
        release_date: Option<&'static str>,
        youtube_trailer: &'static str,
        tmdb: Option<u32>,
        details: Option<SeriesStreamDetailProperties>,
    }

    // Simulates an older B+Tree record written before `plugin_fingerprint` and IMDb fields existed (17 fields).
    let legacy = LegacySeriesStreamProperties {
        name: "Legacy Show",
        category_id: 10,
        series_id: 55,
        backdrop_path: None,
        cast: "Cast",
        cover: "Cover",
        director: "Director",
        episode_run_time: Some("45"),
        genre: Some("Drama"),
        last_modified: Some("1700000000"),
        plot: Some("Plot"),
        rating: 8.2,
        rating_5based: 4.1,
        release_date: Some("1995-03-10"),
        youtube_trailer: "trailer",
        tmdb: Some(987),
        details: None,
    };
    let encoded = rmp_serde::to_vec(&legacy).expect("legacy struct encodes");
    let decoded: SeriesStreamProperties =
        rmp_serde::from_slice(&encoded).expect("legacy positional series record decodes");

    assert_eq!(decoded.name.as_ref(), "Legacy Show");
    assert_eq!(decoded.series_id, 55);
    assert_eq!(decoded.release_date.as_deref(), Some("1995-03-10"));
    assert_eq!(decoded.tmdb, Some(987));
    assert_eq!(decoded.plugin_fingerprint, None);
    assert_eq!(decoded.imdb, None);
    assert_eq!(decoded.effective_rating, None);
}

#[test]
fn from_series_info_keeps_imdb_fields_of_existing_item() {
    let info: XtreamSeriesInfo =
        serde_json::from_value(json!({ "info": { "name": "Example Show" }, "episodes": {} })).expect("series info");
    let mut existing = existing_video_item();
    existing.additional_properties = Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
        imdb: Some(903_747),
        imdb_rating: Some(9.5),
        imdb_votes: Some(2_300_000),
        effective_rating: Some(9.5),
        ..SeriesStreamProperties::default()
    })));

    let props = SeriesStreamProperties::from_info(&info, &existing);

    assert_eq!(props.imdb, Some(903_747));
    assert_eq!(props.imdb_rating, Some(9.5));
    assert_eq!(props.imdb_votes, Some(2_300_000));
    assert_eq!(props.effective_rating, Some(9.5));
}

#[test]
fn from_series_info_keeps_the_time_of_the_list_when_the_details_have_none() {
    let time_after = |info: serde_json::Value| {
        let info: XtreamSeriesInfo =
            serde_json::from_value(json!({ "info": info, "episodes": {} })).expect("series info");
        let mut existing = existing_video_item();
        existing.additional_properties = Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
            last_modified: Some("1700000000".into()),
            ..SeriesStreamProperties::default()
        })));
        SeriesStreamProperties::from_info(&info, &existing).last_modified
    };
    assert_eq!(time_after(json!({ "name": "Show" })).as_deref(), Some("1700000000"));
    assert_eq!(time_after(json!({ "name": "Show", "last_modified": "" })).as_deref(), Some("1700000000"));
    assert_eq!(time_after(json!({ "name": "Show", "last_modified": "1800000000" })).as_deref(), Some("1800000000"));
}

#[test]
fn video_provider_json_year_deserializes_string_number_and_ignores_invalid() {
    let from_str: VideoStreamProperties =
        serde_json::from_str(r#"{"name":"M","stream_id":1,"year":"2019"}"#).expect("string year decodes");
    assert_eq!(from_str.year, Some(2019));
    let msgpack = rmp_serde::to_vec(&from_str).expect("msgpack encode");
    let decoded: VideoStreamProperties = rmp_serde::from_slice(&msgpack).expect("msgpack decode");
    assert_eq!(decoded, from_str);

    let from_num: VideoStreamProperties =
        serde_json::from_str(r#"{"name":"M","stream_id":1,"year":2019}"#).expect("numeric year decodes");
    assert_eq!(from_num.year, Some(2019));
    let msgpack = rmp_serde::to_vec(&from_num).expect("msgpack encode");
    let decoded: VideoStreamProperties = rmp_serde::from_slice(&msgpack).expect("msgpack decode");
    assert_eq!(decoded, from_num);

    for raw_json in [
        r#"{"name":"M","stream_id":1,"year":""}"#,
        r#"{"name":"M","stream_id":1,"year":"0"}"#,
        r#"{"name":"M","stream_id":1,"year":0}"#,
        r#"{"name":"M","stream_id":1,"year":1869}"#,
        r#"{"name":"M","stream_id":1,"year":"2101"}"#,
        r#"{"name":"M","stream_id":1,"year":"garbage"}"#,
        r#"{"name":"M","stream_id":1,"year":null}"#,
    ] {
        let props: VideoStreamProperties = serde_json::from_str(raw_json).expect("invalid year decodes to None");
        assert_eq!(props.year, None, "expected None for {raw_json}");
    }
}

#[test]
fn old_video_stream_properties_without_year_decodes_to_none() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(serde::Serialize)]
    struct LegacyVideoStreamProperties {
        name: Arc<str>,
        category_id: u32,
        stream_id: u32,
        stream_icon: Arc<str>,
        direct_source: Arc<str>,
        custom_sid: Option<Arc<str>>,
        added: Arc<str>,
        container_extension: Arc<str>,
        rating: Option<f64>,
        rating_5based: Option<f64>,
        stream_type: Option<Arc<str>>,
        trailer: Option<Arc<str>>,
        tmdb: Option<u32>,
        is_adult: i32,
        details: Option<VideoStreamDetailProperties>,
        plugin_fingerprint: Option<Arc<str>>,
        imdb: Option<u32>,
        imdb_rating: Option<f32>,
        imdb_votes: Option<u32>,
        effective_rating: Option<f32>,
    }

    let legacy = LegacyVideoStreamProperties {
        name: "Movie".into(),
        category_id: 1,
        stream_id: 10,
        stream_icon: "icon".into(),
        direct_source: "src".into(),
        custom_sid: None,
        added: "2026".into(),
        container_extension: "mp4".into(),
        rating: Some(8.0),
        rating_5based: Some(4.0),
        stream_type: Some("movie".into()),
        trailer: None,
        tmdb: Some(123),
        is_adult: 0,
        details: None,
        plugin_fingerprint: Some("fp".into()),
        imdb: Some(133_093),
        imdb_rating: Some(8.7),
        imdb_votes: Some(2_000_000),
        effective_rating: Some(8.7),
    };
    let encoded = rmp_serde::to_vec(&legacy)?;
    let decoded: VideoStreamProperties = rmp_serde::from_slice(&encoded)?;

    assert_eq!(decoded.name.as_ref(), "Movie");
    assert_eq!(decoded.effective_rating, Some(8.7));
    assert_eq!(decoded.year, None);
    assert_eq!(decoded.tmdb_rating, None);
    Ok(())
}

#[test]
fn old_video_and_series_properties_without_tmdb_rating_decode_to_none() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(serde::Serialize)]
    struct LegacyVideoWithYear {
        name: Arc<str>,
        category_id: u32,
        stream_id: u32,
        stream_icon: Arc<str>,
        direct_source: Arc<str>,
        custom_sid: Option<Arc<str>>,
        added: Arc<str>,
        container_extension: Arc<str>,
        rating: Option<f64>,
        rating_5based: Option<f64>,
        stream_type: Option<Arc<str>>,
        trailer: Option<Arc<str>>,
        tmdb: Option<u32>,
        is_adult: i32,
        details: Option<VideoStreamDetailProperties>,
        plugin_fingerprint: Option<Arc<str>>,
        imdb: Option<u32>,
        imdb_rating: Option<f32>,
        imdb_votes: Option<u32>,
        effective_rating: Option<f32>,
        year: Option<u32>,
    }

    #[derive(serde::Serialize)]
    struct LegacySeriesWithoutTmdbRating {
        name: Arc<str>,
        category_id: u32,
        series_id: u32,
        backdrop_path: Option<Vec<Arc<str>>>,
        cast: Arc<str>,
        cover: Arc<str>,
        director: Arc<str>,
        episode_run_time: Option<Arc<str>>,
        genre: Option<Arc<str>>,
        last_modified: Option<Arc<str>>,
        plot: Option<Arc<str>>,
        rating: f64,
        rating_5based: f64,
        release_date: Option<Arc<str>>,
        youtube_trailer: Arc<str>,
        tmdb: Option<u32>,
        details: Option<SeriesStreamDetailProperties>,
        plugin_fingerprint: Option<Arc<str>>,
        imdb: Option<u32>,
        imdb_rating: Option<f32>,
        imdb_votes: Option<u32>,
        effective_rating: Option<f32>,
    }

    let legacy_video = LegacyVideoWithYear {
        name: "Movie".into(),
        category_id: 1,
        stream_id: 10,
        stream_icon: "".into(),
        direct_source: "".into(),
        custom_sid: None,
        added: "".into(),
        container_extension: "mp4".into(),
        rating: Some(7.5),
        rating_5based: None,
        stream_type: None,
        trailer: None,
        tmdb: Some(603),
        is_adult: 0,
        details: None,
        plugin_fingerprint: None,
        imdb: Some(133_093),
        imdb_rating: Some(8.7),
        imdb_votes: Some(2_000_000),
        effective_rating: Some(8.7),
        year: Some(1999),
    };
    let decoded_video: VideoStreamProperties = rmp_serde::from_slice(&rmp_serde::to_vec(&legacy_video)?)?;
    assert_eq!(decoded_video.year, Some(1999));
    assert_eq!(decoded_video.tmdb_rating, None);

    let legacy_series = LegacySeriesWithoutTmdbRating {
        name: "Show".into(),
        category_id: 2,
        series_id: 20,
        backdrop_path: None,
        cast: "".into(),
        cover: "".into(),
        director: "".into(),
        episode_run_time: None,
        genre: None,
        last_modified: None,
        plot: None,
        rating: 8.1,
        rating_5based: 4.0,
        release_date: Some("2008-01-20".into()),
        youtube_trailer: "".into(),
        tmdb: Some(1396),
        details: None,
        plugin_fingerprint: None,
        imdb: Some(903_747),
        imdb_rating: Some(9.5),
        imdb_votes: Some(2_300_000),
        effective_rating: Some(9.5),
    };
    let decoded_series: SeriesStreamProperties = rmp_serde::from_slice(&rmp_serde::to_vec(&legacy_series)?)?;
    assert_eq!(decoded_series.effective_rating, Some(9.5));
    assert_eq!(decoded_series.tmdb_rating, None);

    // copy_imdb_fields_from keeps newer non-None tmdb_rating and falls back to older when None (same TMDB id).
    let mut kept_old = VideoStreamProperties { tmdb: Some(603), tmdb_rating: None, ..Default::default() };
    kept_old.copy_imdb_fields_from(&VideoStreamProperties {
        tmdb: Some(603),
        tmdb_rating: Some(7.1),
        ..Default::default()
    });
    assert_eq!(kept_old.tmdb_rating, Some(7.1));

    let mut kept_new = VideoStreamProperties { tmdb_rating: Some(8.4), ..Default::default() };
    kept_new.copy_imdb_fields_from(&VideoStreamProperties { tmdb_rating: Some(7.1), ..Default::default() });
    assert_eq!(kept_new.tmdb_rating, Some(8.4));
    Ok(())
}

#[test]
fn video_from_info_uses_info_year_and_preserves_list_year_when_info_lacks_it() {
    let info_with_year: XtreamVideoInfo = serde_json::from_value(json!({
        "info": {
            "name": "Fetched Movie",
            "tmdb_id": "12345",
            "year": "2021"
        },
        "movie_data": {
            "name": "Fetched Movie",
            "category_id": "99",
            "stream_id": "4242",
            "direct_source": "",
            "added": "1700000000",
            "container_extension": "mkv"
        }
    }))
    .expect("info with year deserializes");

    let without_existing = VideoStreamProperties::from_info_without_existing(&info_with_year);
    assert_eq!(without_existing.year, Some(2021));

    let mut existing = existing_video_item();
    if let Some(StreamProperties::Video(video)) = existing.additional_properties.as_mut() {
        video.year = Some(2019);
    }

    let info_without_year = sample_video_info("");
    let preserved = VideoStreamProperties::from_info(&info_without_year, &existing);
    assert_eq!(preserved.year, Some(2019));

    let overridden_by_info = VideoStreamProperties::from_info(&info_with_year, &existing);
    assert_eq!(overridden_by_info.year, Some(2021));
}

#[test]
fn copy_imdb_fields_keeps_tmdb_rating_only_for_a_compatible_tmdb_id() {
    let previous =
        VideoStreamProperties { tmdb: Some(100), tmdb_rating: Some(8.4), ..VideoStreamProperties::default() };

    let mut same = VideoStreamProperties { tmdb: Some(100), ..VideoStreamProperties::default() };
    same.copy_imdb_fields_from(&previous);
    assert_eq!(same.tmdb_rating, Some(8.4));

    let mut without_id = VideoStreamProperties::default();
    without_id.copy_imdb_fields_from(&previous);
    assert_eq!(without_id.tmdb_rating, None);

    let mut changed = VideoStreamProperties { tmdb: Some(200), ..VideoStreamProperties::default() };
    changed.copy_imdb_fields_from(&previous);
    assert_eq!(changed.tmdb_rating, None);

    let previous_series =
        SeriesStreamProperties { tmdb: Some(100), tmdb_rating: Some(8.4), ..SeriesStreamProperties::default() };
    let mut changed_series = SeriesStreamProperties { tmdb: Some(200), ..SeriesStreamProperties::default() };
    changed_series.copy_imdb_fields_from(&previous_series);
    assert_eq!(changed_series.tmdb_rating, None);
}

#[test]
fn info_of_a_target_item_never_takes_its_genre() {
    let details = VideoStreamDetailProperties { genre: Some("Mapped".intern()), ..Default::default() };
    let mapped = VideoStreamProperties { details: Some(details), ..VideoStreamProperties::default() };
    let mut item = existing_video_item();
    item.additional_properties = Some(StreamProperties::Video(Box::new(mapped)));
    let props = VideoStreamProperties::from_info(&sample_video_info(""), &item);
    assert_eq!(props.filled_genre(), None);

    let mapped = SeriesStreamProperties { genre: Some("Mapped".intern()), ..SeriesStreamProperties::default() };
    let mut fetched = SeriesStreamProperties::default();
    fetched.copy_imdb_fields_from(&mapped);
    assert_eq!(fetched.filled_genre(), None);
}

#[test]
fn a_zero_tmdb_id_counts_as_missing_for_the_genre() {
    let stored =
        SeriesStreamProperties { tmdb: Some(1396), genre: Some("Drama".intern()), ..SeriesStreamProperties::default() };
    let mut zero = SeriesStreamProperties { tmdb: Some(0), ..SeriesStreamProperties::default() };
    assert!(zero.fill_genre_from(&stored));
    assert_eq!(zero.genre.as_deref(), Some("Drama"));
    let mut other = SeriesStreamProperties { tmdb: Some(7), ..SeriesStreamProperties::default() };
    assert!(!other.fill_genre_from(&stored));

    let details = VideoStreamDetailProperties { genre: Some("Action".intern()), ..Default::default() };
    let stored = VideoStreamProperties { tmdb: Some(603), details: Some(details), ..Default::default() };
    let mut without_details = VideoStreamProperties::default();
    without_details.fill_genre_from(&stored);
    assert!(without_details.details.is_none(), "missing details stay missing");
}
