use super::*;
use crate::api::model::app_state::music::radio::visibility::playlist_station_allowed;

#[tokio::test]
async fn head_info_reports_running_runtime_codec_until_the_format_handoff() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline, 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(state.radio.station_head_info("test-radio::Jazz").await.map(|(codec, _)| codec), Some(CodecKind::Mp3));

    // The configured format flips to AAC, but GET still joins
    // the running MP3 runtime until the boundary handoff.
    station.apply_config(station_config_with_format(192, RadioFormat::Aac)).await;
    assert_eq!(
        state.radio.station_head_info("test-radio::Jazz").await.map(|(codec, _)| codec),
        Some(CodecKind::Mp3),
        "HEAD reports the codec GET would join"
    );
    drop(listener);
}

#[tokio::test]
async fn visible_subsonic_only_stations_read_the_processed_m3u_database() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let mut target = test_target("subsonic-only");
    target.output =
        vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        })],
        sources: vec![tuliprox_core::model::ConfigSource {
            inputs: vec![Arc::from("test-radio")],
            targets: vec![Arc::new(target.clone())],
        }],
        ..Default::default()
    }));

    let radio_item = |virtual_id: u32, url: &str, name: &str| shared::model::M3uPlaylistItem {
        virtual_id: shared::model::VirtualId::new(virtual_id),
        provider_id: Arc::from("7"),
        name: Arc::from(name),
        chno: 0,
        logo: Arc::from(""),
        logo_small: Arc::from(""),
        group: Arc::from("Radio"),
        title: Arc::from(""),
        parent_code: Arc::from(""),
        audio_track: Arc::from(""),
        time_shift: Arc::from(""),
        rec: Arc::from(""),
        url: Arc::from(url),
        epg_channel_id: None,
        input_name: Arc::from("test-radio"),
        item_type: PlaylistItemType::Live,
        t_stream_url: Arc::from(""),
        t_resource_url: None,
        t_catchup_source: None,
        t_catchup_mode: None,
        source_ordinal: 0,
        additional_properties: None,
        input_stream_id: Arc::from(""),
        upstream_user_agent: None,
        input_url: Arc::from(""),
    };
    let persist = |items: Vec<(u32, shared::model::M3uPlaylistItem)>| {
        let cfg = state.app_config.config.load();
        let target_path =
            tuliprox_repository::get_target_storage_path(&cfg, "subsonic-only").expect("target storage path");
        let path = tuliprox_repository::m3u_get_file_path_for_db(&target_path);
        drop(cfg);
        std::fs::create_dir_all(path.parent().expect("db parent")).expect("target storage dir created");
        let mut tree = crate::repository::BPlusTree::<u32, shared::model::M3uPlaylistItem>::new();
        for (id, item) in items {
            tree.insert(id, item);
        }
        tree.store(&path).expect("m3u database persists");
    };

    // The processed database renamed the station during target
    // processing: the listing shows the processed name.
    persist(vec![(7, radio_item(7, "radio://test-radio::Jazz", "Jazz FM"))]);
    let visible = visible_radio_stations(&state.app_config, &target).await;
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].name, "Jazz FM", "subsonic-only listing reads the processed database");

    // A processed database without the station suppresses the
    // configuration fallback instead of resurrecting it.
    persist(vec![(8, radio_item(8, "http://example.invalid/other", "Other"))]);
    let visible = visible_radio_stations(&state.app_config, &target).await;
    assert_eq!(visible.len(), 0, "existing empty database keeps the config fallback off");

    // Losing the database after a publication fails closed: the
    // marker keeps the configuration fallback off.
    let target_path = tuliprox_repository::get_target_storage_path(&state.app_config.config.load(), "subsonic-only")
        .expect("target storage path");
    tuliprox_repository::write_radio_lineup_marker(&target_path).expect("marker written");
    std::fs::remove_file(tuliprox_repository::m3u_get_file_path_for_db(&target_path)).expect("database removed");
    let visible = visible_radio_stations(&state.app_config, &target).await;
    assert_eq!(visible.len(), 0, "missing database after publication must not resurrect excluded stations");
}

#[tokio::test]
async fn visible_radio_stations_resolves_subsonic_only_target_from_inputs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);

    let mut target = test_target("subsonic-only");
    target.output =
        vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
    let input = Arc::new(ConfigInput {
        name: Arc::from("test-radio"),
        input_type: shared::model::InputType::MusicRadio,
        enabled: true,
        radio: Some(tuliprox_core::model::RadioInputConfig {
            stations: vec![RadioStationConfig {
                logo: Some(Arc::from("https://example.invalid/jazz.png")),
                ..station_config(192)
            }],
        }),
        ..ConfigInput::default()
    });
    let sources = tuliprox_core::model::SourcesConfig {
        inputs: vec![input],
        sources: vec![tuliprox_core::model::ConfigSource {
            inputs: vec![Arc::from("test-radio")],
            targets: vec![Arc::new(target.clone())],
        }],
        ..Default::default()
    };
    state.app_config.sources.store(Arc::new(sources));

    let visible = visible_radio_stations(&state.app_config, &target).await;
    assert_eq!(visible.len(), 1, "subsonic-only target must resolve configured music_radio stations");
    assert_eq!(visible[0].id, "test-radio::Jazz");
    assert_eq!(visible[0].name, "Jazz");
    assert_eq!(visible[0].logo.as_deref(), Some("https://example.invalid/jazz.png"));
}

fn forged_radio_state() -> Arc<AppState> {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    // Keep the tempdir alive for the process: the test state
    // writes playout files under it. The OS reclaims /tmp.
    Box::leak(Box::new(temp));
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    crate::api::model::create_test_app_state(config)
}

#[tokio::test]
async fn forged_m3u_radio_item_cannot_stream_a_station_from_another_input() {
    use crate::api::api_utils::serve_visible_radio_station;
    use axum::http::{Method, StatusCode};
    use shared::model::{M3uPlaylistItem, PlaylistItem, PlaylistItemHeader};

    let state = forged_radio_state();
    let mut vip = station_config(192);
    vip.name = Arc::from("Vip");
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
    state.radio.stations.lock().await.insert("secret-radio::Vip".to_string(), Arc::clone(&station));
    *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![
            Arc::new(ConfigInput {
                name: Arc::from("evil-m3u"),
                input_type: shared::model::InputType::M3u,
                enabled: true,
                ..ConfigInput::default()
            }),
            Arc::new(ConfigInput {
                name: Arc::from("secret-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![vip] }),
                ..ConfigInput::default()
            }),
        ],
        ..tuliprox_core::model::SourcesConfig::default()
    }));

    let m3u_item = M3uPlaylistItem::from(&PlaylistItem {
        header: PlaylistItemHeader {
            title: Arc::from("Vip"),
            name: Arc::from("Vip"),
            input_name: Arc::from("evil-m3u"),
            url: Arc::from("radio://secret-radio::Vip"),
            input_url: Arc::from("radio://secret-radio::Vip"),
            ..Default::default()
        },
    });
    let station = VisibleRadioStation {
        id: "secret-radio::Vip".to_string(),
        name: "Vip".to_string(),
        logo: None,
        virtual_id: 7,
        xtream_item: None,
        m3u_item: Some(m3u_item),
    };
    let mut credentials = ProxyUserCredentials::default();
    credentials.username = "alice".to_string();
    let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55201".parse().unwrap());
    let target = test_target("test");
    let response = serve_visible_radio_station(
        &state,
        &target,
        &credentials,
        &station,
        &axum::http::HeaderMap::default(),
        &fingerprint,
        &Method::GET,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(pipeline.starts(), 0, "a forged radio url in an M3U input must not start the station");
}

#[tokio::test]
async fn playlist_station_item_requires_the_music_radio_source_of_the_target() {
    let state = forged_radio_state();
    let mut vip = station_config(192);
    vip.name = Arc::from("Vip");
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![
            Arc::new(ConfigInput {
                name: Arc::from("evil-m3u"),
                input_type: shared::model::InputType::M3u,
                enabled: true,
                ..ConfigInput::default()
            }),
            Arc::new(ConfigInput {
                name: Arc::from("secret-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![vip.clone()] }),
                ..ConfigInput::default()
            }),
            Arc::new(ConfigInput {
                name: Arc::from("old-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: false,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![vip] }),
                ..ConfigInput::default()
            }),
        ],
        sources: vec![tuliprox_core::model::ConfigSource {
            inputs: vec![Arc::from("evil-m3u"), Arc::from("secret-radio"), Arc::from("old-radio")],
            targets: vec![Arc::new(test_target("mixed"))],
        }],
        ..Default::default()
    }));

    assert!(playlist_station_allowed(&state.app_config, "mixed", "secret-radio", "secret-radio::Vip"));
    assert!(!playlist_station_allowed(&state.app_config, "mixed", "evil-m3u", "secret-radio::Vip"));
    assert!(!playlist_station_allowed(&state.app_config, "mixed", "secret-radio", "secret-radio::Nope"));
    assert!(!playlist_station_allowed(&state.app_config, "mixed", "old-radio", "old-radio::Vip"));
    assert!(!playlist_station_allowed(&state.app_config, "mixed", "secret-radio", "other-radio::Vip"));
}

#[tokio::test]
async fn disabled_music_radio_input_is_neither_desired_nor_visible() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let mut target = test_target("subsonic-only");
    target.output =
        vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: false,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        })],
        sources: vec![tuliprox_core::model::ConfigSource {
            inputs: vec![Arc::from("test-radio")],
            targets: vec![Arc::new(target.clone())],
        }],
        ..Default::default()
    }));

    assert_eq!(desired_stations(&state).len(), 0, "disabled input registers no desired stations");
    let visible = visible_radio_stations(&state.app_config, &target).await;
    assert_eq!(visible.len(), 0, "disabled input exposes no visible stations");
}

#[tokio::test]
async fn head_info_ignores_a_disabled_music_radio_input() {
    use crate::api::api_utils::radio_head_info_for_station;
    let state = forged_radio_state();
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: false,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    }));
    let station = VisibleRadioStation {
        id: "test-radio::Jazz".to_string(),
        name: "Jazz".to_string(),
        logo: None,
        virtual_id: 0,
        xtream_item: None,
        m3u_item: None,
    };
    assert_eq!(radio_head_info_for_station(&state, &station).await, None);
}

#[tokio::test]
async fn head_info_ignores_a_registered_station_of_a_disabled_input() {
    use crate::api::api_utils::radio_head_info_for_station;
    let state = forged_radio_state();
    let pipeline = FakePipeline::new();
    let (station, _supervisor) = fake_station(pipeline, 192).await;
    state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
    state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: false,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    }));
    let visible = VisibleRadioStation {
        id: "test-radio::Jazz".to_string(),
        name: "Jazz".to_string(),
        logo: None,
        virtual_id: 0,
        xtream_item: None,
        m3u_item: None,
    };
    assert_eq!(
        radio_head_info_for_station(&state, &visible).await,
        None,
        "a disabled input answers HEAD like GET: 404, even while its station is still registered"
    );
}
