//! Router and unit tests for the Stremio addon API.

use super::{addon_id, decode_catalog_id, encode_catalog_id, parse_item_id, stremio_api_register, StremioType};
use crate::{
    api::model::{create_test_app_state, AppState},
    model::{
        ApiProxyConfig, Config, ConfigInput, ConfigInputOptions, ConfigSource, ConfigTarget, M3uTargetOutput,
        SourcesConfig, StremioTargetOutput, TargetOutput, XtreamTargetOutput,
    },
    repository::{
        ensure_target_storage_path, get_target_storage_path, m3u_get_epg_file_path_for_target,
        m3u_get_file_path_for_db, m3u_write_playlist, save_user_bouquet, xtream_get_epg_file_path_for_target,
        xtream_get_file_path, xtream_get_storage_path, BPlusTree,
    },
};
use axum::{
    body::{to_bytes, Body},
    http::{header, HeaderMap, Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use shared::{
    model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, ClusterFlags, ConfigInputOptionsDto, EpgChannel, EpgProgramme,
        M3uPlaylistItem, NetworkAccessDto, PlaylistBouquetDto, PlaylistClusterBouquetDto, PlaylistGroup, PlaylistItem,
        PlaylistItemHeader, PlaylistItemType, ProxyUserCredentialsDto, ProxyUserStatus,
        SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, SeriesStreamProperties, StreamProperties,
        StremioStreamFormat, TargetType, TargetUserDto, VideoStreamDetailProperties, VideoStreamProperties, VirtualId,
        XtreamCluster, XtreamPlaylistItem,
    },
    utils::Internable,
};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tempfile::TempDir;
use tower::ServiceExt;

struct TestEnv {
    _dir: TempDir,
    app_state: Arc<AppState>,
}

fn make_target(name: &str, id: u16, outputs: Vec<TargetOutput>) -> Arc<ConfigTarget> {
    Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id,
        enabled: true,
        name: name.to_string(),
        options: None,
        sort: None,
        filter: tuliprox_core::model::StagedFilter::default(),
        output: outputs,
        rename: None,
        mapping_ids: None,
        mapping: Arc::default(),
        favourites: None,
        processing_order: shared::model::ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    })
}

fn xtream_output() -> TargetOutput { TargetOutput::Xtream(XtreamTargetOutput::default()) }

fn m3u_output(include_type_in_url: bool) -> TargetOutput {
    TargetOutput::M3u(M3uTargetOutput { include_type_in_url, ..M3uTargetOutput::default() })
}

fn stremio_output(name: Option<&str>, format: StremioStreamFormat, use_output: Option<TargetType>) -> TargetOutput {
    TargetOutput::Stremio(StremioTargetOutput {
        name: name.map(str::to_string),
        stream_format: format,
        use_output,
        ..StremioTargetOutput::default()
    })
}

fn user_dto(username: &str, password: &str, token: &str) -> ProxyUserCredentialsDto {
    ProxyUserCredentialsDto {
        username: username.to_string(),
        password: password.to_string(),
        token: Some(token.to_string()),
        max_connections: 2,
        ..Default::default()
    }
}

fn server_dto(path: Option<&str>) -> ApiProxyServerInfoDto {
    ApiProxyServerInfoDto {
        name: "default".to_string(),
        protocol: "http".to_string(),
        host: "example.test".to_string(),
        port: Some("8080".to_string()),
        path: path.map(str::to_string),
        ..Default::default()
    }
}

fn setup_env(targets: &[Arc<ConfigTarget>], users: Vec<TargetUserDto>, inputs: Vec<Arc<ConfigInput>>) -> TestEnv {
    let dir = TempDir::new().unwrap();
    let config = Config {
        storage_dir: dir.path().join("storage").to_string_lossy().into_owned(),
        user_config_dir: Some(dir.path().join("users").to_string_lossy().into_owned()),
        user_access_control: true,
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    let inputs = if inputs.is_empty() {
        vec![Arc::new(ConfigInput { name: "in1".intern(), enabled: true, ..ConfigInput::default() })]
    } else {
        inputs
    };
    let sources = SourcesConfig {
        inputs: inputs.clone(),
        sources: vec![ConfigSource {
            inputs: inputs.iter().map(|input| Arc::clone(&input.name)).collect(),
            targets: targets.to_vec(),
        }],
        ..SourcesConfig::default()
    };
    app_state.app_config.sources.store(Arc::new(sources));
    let mut api_proxy = ApiProxyConfig::from(&ApiProxyConfigDto {
        server: vec![server_dto(Some("/proxy"))],
        user: users,
        ..ApiProxyConfigDto::default()
    });
    for target_user in &mut api_proxy.user {
        for cred in &mut target_user.credentials {
            Arc::make_mut(cred).resolve_plan(&HashMap::new());
        }
    }
    app_state.app_config.set_api_proxy(api_proxy).unwrap();
    TestEnv { _dir: dir, app_state }
}

fn router(app_state: &Arc<AppState>) -> Router {
    stremio_api_register()
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(app_state))
}

async fn call(app: &Router, method: Method, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = Request::builder().method(method).uri(uri).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = to_bytes(res.into_body(), 4 * 1024 * 1024).await.unwrap().to_vec();
    (status, headers, body)
}

async fn call_json(app: &Router, method: Method, uri: &str) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, body) = call(app, method, uri).await;
    let value = if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() };
    (status, headers, value)
}

fn assert_private(headers: &HeaderMap) {
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
}

fn xtream_item(
    virtual_id: u32,
    ordinal: u32,
    group: &str,
    name: &str,
    item_type: PlaylistItemType,
    cluster: XtreamCluster,
) -> XtreamPlaylistItem {
    XtreamPlaylistItem {
        virtual_id: VirtualId::new(virtual_id),
        provider_id: virtual_id,
        name: name.intern(),
        logo: "".intern(),
        logo_small: "".intern(),
        group: group.intern(),
        title: name.intern(),
        parent_code: "".intern(),
        rec: "".intern(),
        url: format!("http://provider/{virtual_id}").intern(),
        epg_channel_id: None,
        xtream_cluster: cluster,
        additional_properties: None,
        item_type,
        category_id: 1,
        input_name: "in1".intern(),
        channel_no: 0,
        source_ordinal: ordinal,
        input_stream_id: virtual_id.to_string().intern(),
        upstream_user_agent: None,
        input_url: "".intern(),
    }
}

fn m3u_item(virtual_id: u32, ordinal: u32, group: &str, name: &str, item_type: PlaylistItemType) -> M3uPlaylistItem {
    M3uPlaylistItem {
        virtual_id: VirtualId::new(virtual_id),
        provider_id: virtual_id.to_string().intern(),
        name: name.intern(),
        chno: 0,
        logo: "".intern(),
        logo_small: "".intern(),
        group: group.intern(),
        title: name.intern(),
        parent_code: "".intern(),
        audio_track: "".intern(),
        time_shift: "".intern(),
        rec: "".intern(),
        url: format!("http://provider/{virtual_id}").intern(),
        epg_channel_id: None,
        input_name: "in1".intern(),
        item_type,
        t_stream_url: "".intern(),
        t_resource_url: None,
        t_catchup_source: None,
        t_catchup_mode: None,
        source_ordinal: ordinal,
        additional_properties: None,
        input_stream_id: virtual_id.to_string().intern(),
        upstream_user_agent: None,
        input_url: "".intern(),
    }
}

fn store_xtream(env: &TestEnv, target: &str, cluster: XtreamCluster, items: Vec<XtreamPlaylistItem>) {
    let cfg = env.app_state.app_config.config.load_full();
    let storage = xtream_get_storage_path(&cfg, target).unwrap();
    let path = xtream_get_file_path(&storage, cluster);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut tree = BPlusTree::new();
    for item in items {
        tree.insert(item.virtual_id.get(), item);
    }
    tree.store_with_index(&path, |item| item.source_ordinal).unwrap();
}

fn store_m3u(env: &TestEnv, target: &str, items: Vec<M3uPlaylistItem>) {
    let cfg = env.app_state.app_config.config.load_full();
    let target_path = get_target_storage_path(&cfg, target).unwrap();
    let path = m3u_get_file_path_for_db(&target_path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut tree = BPlusTree::new();
    for item in items {
        tree.insert(item.virtual_id.get(), item);
    }
    tree.store_with_index(&path, |item| item.source_ordinal).unwrap();
}

fn store_epg(env: &TestEnv, target: &str, xtream: bool, channels: &[EpgChannel]) {
    let cfg = env.app_state.app_config.config.load_full();
    let path = if xtream {
        xtream_get_epg_file_path_for_target(&xtream_get_storage_path(&cfg, target).unwrap())
    } else {
        m3u_get_epg_file_path_for_target(&get_target_storage_path(&cfg, target).unwrap())
    };
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
    for channel in channels {
        tree.insert(Arc::clone(&channel.id), channel.clone());
    }
    tree.store(&path).unwrap();
}

fn current_programme(title: &str, desc: Option<&str>) -> EpgProgramme {
    let now = chrono::Utc::now().timestamp();
    let mut programme = EpgProgramme::new(now - 600, now + 3600, "ch1".intern());
    programme.title = Some(title.intern());
    programme.desc = desc.map(Internable::intern);
    programme
}

fn movie_properties(ext: &str) -> StreamProperties {
    StreamProperties::Video(Box::new(VideoStreamProperties {
        stream_icon: "https://cdn.example/icon.png".intern(),
        container_extension: ext.intern(),
        rating: Some(8.5),
        year: Some(2020),
        details: Some(VideoStreamDetailProperties {
            cover_big: Some("https://cdn.example/cover-big.jpg".intern()),
            movie_image: Some("https://cdn.example/movie.jpg".intern()),
            plot: Some("A plot".intern()),
            genre: Some("Action, Drama".intern()),
            director: Some("Dir One, Dir Two".intern()),
            cast: Some("Actor A, Actor B".intern()),
            duration: Some("120 min".intern()),
            release_date: Some("2020-05-01".intern()),
            backdrop_path: Some(vec!["https://cdn.example/back.jpg".intern()]),
            ..VideoStreamDetailProperties::default()
        }),
        ..VideoStreamProperties::default()
    }))
}

fn episode(id: u32, season: u32, num: u32, title: &str) -> SeriesStreamDetailEpisodeProperties {
    SeriesStreamDetailEpisodeProperties {
        id,
        season,
        episode_num: num,
        title: title.intern(),
        container_extension: "mkv".intern(),
        release_date: "2021-01-02".intern(),
        plot: Some(format!("Plot {title}").intern()),
        movie_image: format!("https://cdn.example/ep{id}.jpg").intern(),
        ..SeriesStreamDetailEpisodeProperties::default()
    }
}

fn series_properties(with_episodes: bool) -> StreamProperties {
    StreamProperties::Series(Box::new(SeriesStreamProperties {
        cover: "https://cdn.example/series.jpg".intern(),
        genre: Some("Sci-Fi, Drama".intern()),
        plot: Some("Series plot".intern()),
        rating: 9.0,
        release_date: Some("2021-03-01".intern()),
        director: "Show Dir".intern(),
        cast: "Star A".intern(),
        episode_run_time: Some("45".intern()),
        details: Some(SeriesStreamDetailProperties {
            year: Some(2021),
            seasons: None,
            episodes: with_episodes.then(|| vec![episode(502, 1, 2, "Second"), episode(501, 1, 1, "First")]),
        }),
        ..SeriesStreamProperties::default()
    }))
}

fn basic_target(name: &str, format: StremioStreamFormat) -> Arc<ConfigTarget> {
    make_target(name, 1, vec![xtream_output(), stremio_output(Some("My Addon"), format, None)])
}

fn basic_user(target: &str) -> Vec<TargetUserDto> {
    vec![TargetUserDto { target: target.to_string(), credentials: vec![user_dto("alice", "pass", "tok1")] }]
}

#[test]
fn addon_id_slugs_and_catalog_ids() {
    assert_eq!(addon_id("sport"), "org.tuliprox.sport");
    let slugged = addon_id("My Sport!");
    assert!(slugged.starts_with("org.tuliprox.my-sport-"), "{slugged}");
    assert_eq!(slugged.len(), "org.tuliprox.my-sport-".len() + 8);
    assert_ne!(addon_id("My Sport!"), addon_id("My Sport?"));
    assert!(addon_id("!!!").starts_with("org.tuliprox.target-"), "{}", addon_id("!!!"));
    assert_ne!(addon_id(""), addon_id("x"));

    let encoded = encode_catalog_id(StremioType::Tv, "News & Sports");
    assert_eq!(decode_catalog_id(StremioType::Tv, &encoded), Some("News & Sports".to_string()));
    assert_eq!(decode_catalog_id(StremioType::Movie, &encoded), None);
    assert_eq!(decode_catalog_id(StremioType::Tv, "tuliprox_tv_!!!"), None);
    assert_eq!(decode_catalog_id(StremioType::Tv, &encode_catalog_id(StremioType::Tv, "   ")), None);
    let long_group = "a".repeat(513);
    assert_eq!(decode_catalog_id(StremioType::Tv, &encode_catalog_id(StremioType::Tv, &long_group)), None);
    let max_group = "a".repeat(512);
    assert_eq!(decode_catalog_id(StremioType::Tv, &encode_catalog_id(StremioType::Tv, &max_group)), Some(max_group));
}

#[test]
fn item_id_parsing_is_strict() {
    let parsed = parse_item_id(StremioType::Series, "tuliprox:series:12:34").unwrap();
    assert_eq!(parsed.virtual_id, 12);
    assert_eq!(parsed.episode_id, Some(34));
    assert_eq!(parse_item_id(StremioType::Tv, "tuliprox:tv:7").unwrap().episode_id, None);
    assert_eq!(parse_item_id(StremioType::Tv, "other:tv:7"), Err(StatusCode::NOT_FOUND));
    assert_eq!(parse_item_id(StremioType::Tv, "tuliprox:tv:0"), Err(StatusCode::BAD_REQUEST));
    assert_eq!(parse_item_id(StremioType::Tv, "tuliprox:tv:7:8"), Err(StatusCode::BAD_REQUEST));
    assert_eq!(parse_item_id(StremioType::Movie, "tuliprox:tv:7"), Err(StatusCode::BAD_REQUEST));
    assert_eq!(parse_item_id(StremioType::Series, "tuliprox:series:7:0"), Err(StatusCode::BAD_REQUEST));
    assert_eq!(parse_item_id(StremioType::Series, "tuliprox:series:7:8:9"), Err(StatusCode::BAD_REQUEST));
}

#[tokio::test]
async fn two_targets_have_distinct_manifests_and_isolated_catalogs() {
    let sport = make_target(
        "sport",
        1,
        vec![xtream_output(), stremio_output(Some("Sport Addon"), StremioStreamFormat::Hls, None)],
    );
    let cinema = make_target(
        "cinema",
        2,
        vec![xtream_output(), stremio_output(Some("Cinema Addon"), StremioStreamFormat::Hls, None)],
    );
    let users = vec![
        TargetUserDto { target: "sport".to_string(), credentials: vec![user_dto("alice", "pass", "tok-sport")] },
        TargetUserDto { target: "cinema".to_string(), credentials: vec![user_dto("bob", "pass", "tok-cinema")] },
    ];
    let env = setup_env(&[sport, cinema], users, Vec::new());
    store_xtream(
        &env,
        "sport",
        XtreamCluster::Live,
        vec![xtream_item(1, 1, "Football", "Match", PlaylistItemType::Live, XtreamCluster::Live)],
    );
    store_xtream(
        &env,
        "cinema",
        XtreamCluster::Video,
        vec![xtream_item(2, 1, "Films", "Film", PlaylistItemType::Video, XtreamCluster::Video)],
    );
    let app = router(&env.app_state);

    let (status, headers, sport_manifest) =
        call_json(&app, Method::GET, "/stremio/tok-sport/sport/manifest.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_private(&headers);
    assert_eq!(sport_manifest["id"], "org.tuliprox.sport");
    assert_eq!(sport_manifest["name"], "Sport Addon");
    assert_eq!(sport_manifest["types"], json!(["tv"]));
    assert_eq!(sport_manifest["catalogs"][0]["name"], "Football");
    assert!(sport_manifest.get("logo").is_none());

    let (status, _, cinema_manifest) = call_json(&app, Method::GET, "/stremio/tok-cinema/cinema/manifest.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cinema_manifest["id"], "org.tuliprox.cinema");
    assert_eq!(cinema_manifest["name"], "Cinema Addon");
    assert_ne!(sport_manifest["id"], cinema_manifest["id"]);
    assert_eq!(cinema_manifest["types"], json!(["movie"]));
    assert_eq!(cinema_manifest["catalogs"][0]["name"], "Films");

    let sport_catalog = sport_manifest["catalogs"][0]["id"].as_str().unwrap().to_string();
    let (status, _, body) =
        call_json(&app, Method::GET, &format!("/stremio/tok-sport/sport/catalog/tv/{sport_catalog}.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["metas"][0]["name"], "Match");
    // The cinema catalog id is unknown under the sport target and type.
    let cinema_catalog = cinema_manifest["catalogs"][0]["id"].as_str().unwrap().to_string();
    let (status, _, _) =
        call_json(&app, Method::GET, &format!("/stremio/tok-sport/sport/catalog/tv/{cinema_catalog}.json")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn manifest_omits_oversized_groups() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let max_group = "a".repeat(512);
    let oversized_group = "b".repeat(600);
    store_xtream(
        &env,
        "main",
        XtreamCluster::Live,
        vec![
            xtream_item(1, 1, &max_group, "Max Ch", PlaylistItemType::Live, XtreamCluster::Live),
            xtream_item(2, 2, &oversized_group, "Big Ch", PlaylistItemType::Live, XtreamCluster::Live),
        ],
    );
    let app = router(&env.app_state);
    let (status, _, manifest) = call_json(&app, Method::GET, "/stremio/tok1/main/manifest.json").await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> =
        manifest["catalogs"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec![max_group.as_str()]);
    let catalog_id = manifest["catalogs"][0]["id"].as_str().unwrap().to_string();
    let (status, _, body) =
        call_json(&app, Method::GET, &format!("/stremio/tok1/main/catalog/tv/{catalog_id}.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["metas"][0]["name"], "Max Ch");
}

#[tokio::test]
async fn manifest_name_slugging_and_defaults() {
    let target =
        make_target("My Sport!", 1, vec![xtream_output(), stremio_output(None, StremioStreamFormat::Hls, None)]);
    let users =
        vec![TargetUserDto { target: "My Sport!".to_string(), credentials: vec![user_dto("alice", "pass", "tok1")] }];
    let env = setup_env(&[target], users, Vec::new());
    store_xtream(
        &env,
        "My Sport!",
        XtreamCluster::Live,
        vec![xtream_item(1, 1, "News", "Ch", PlaylistItemType::Live, XtreamCluster::Live)],
    );
    let app = router(&env.app_state);
    let (status, _, manifest) = call_json(&app, Method::GET, "/stremio/tok1/My%20Sport!/manifest.json").await;
    assert_eq!(status, StatusCode::OK);
    let id = manifest["id"].as_str().unwrap();
    assert!(id.starts_with("org.tuliprox.my-sport-"), "{id}");
    assert_eq!(manifest["name"], "Tuliprox My Sport!");
    assert_eq!(manifest["description"], "Tuliprox target My Sport!");
    assert_eq!(manifest["version"], crate::VERSION);
    assert_eq!(manifest["resources"], json!(["catalog", "meta", "stream"]));
    assert_eq!(manifest["idPrefixes"], json!(["tuliprox:"]));
}

#[tokio::test]
async fn manifest_respects_clusters_filter_skip_and_bouquets() {
    // output_clusters: a Vod-only user sees no live or series catalogs.
    let target = basic_target("main", StremioStreamFormat::Hls);
    let mut vod_user = user_dto("vod", "pass", "tok-vod");
    vod_user.output_clusters = Some(ClusterFlags::Vod);
    let mut filtered_user = user_dto("filtered", "pass", "tok-filtered");
    filtered_user.filter = Some("Group != \"Hidden\"".to_string());
    let users = vec![TargetUserDto {
        target: "main".to_string(),
        credentials: vec![vod_user, filtered_user, user_dto("alice", "pass", "tok1")],
    }];
    let env = setup_env(&[target], users, Vec::new());
    store_xtream(
        &env,
        "main",
        XtreamCluster::Live,
        vec![
            xtream_item(1, 1, "News", "News Ch", PlaylistItemType::Live, XtreamCluster::Live),
            xtream_item(2, 2, "Hidden", "Hidden Ch", PlaylistItemType::Live, XtreamCluster::Live),
        ],
    );
    let mut movie = xtream_item(3, 1, "Films", "Film", PlaylistItemType::Video, XtreamCluster::Video);
    movie.additional_properties = Some(movie_properties("mp4"));
    store_xtream(&env, "main", XtreamCluster::Video, vec![movie]);
    let app = router(&env.app_state);

    let (_, _, manifest) = call_json(&app, Method::GET, "/stremio/tok-vod/main/manifest.json").await;
    assert_eq!(manifest["types"], json!(["movie"]));
    let (_, _, manifest) = call_json(&app, Method::GET, "/stremio/tok-filtered/main/manifest.json").await;
    let names: Vec<&str> =
        manifest["catalogs"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&"Hidden"), "{names:?}");
    assert!(names.contains(&"News"));

    // Bouquet whitelist on the Xtream view keeps only the listed live group.
    save_user_bouquet(
        &env.app_state.app_config,
        "main",
        "alice",
        &PlaylistBouquetDto {
            xtream: Some(PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), ..Default::default() }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_, _, manifest) = call_json(&app, Method::GET, "/stremio/tok1/main/manifest.json").await;
    let live_names: Vec<&str> = manifest["catalogs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "tv")
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(live_names, vec!["News"]);

    // target_skips_cluster: every input skips live, so no tv catalogs.
    let skip_input = Arc::new(ConfigInput {
        name: "in1".intern(),
        enabled: true,
        options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto { skip_live: true, ..Default::default() })),
        ..ConfigInput::default()
    });
    let target2 = basic_target("skipper", StremioStreamFormat::Hls);
    let users2 =
        vec![TargetUserDto { target: "skipper".to_string(), credentials: vec![user_dto("alice", "pass", "tok-skip")] }];
    let env2 = setup_env(&[target2], users2, vec![skip_input]);
    store_xtream(
        &env2,
        "skipper",
        XtreamCluster::Live,
        vec![xtream_item(1, 1, "News", "Ch", PlaylistItemType::Live, XtreamCluster::Live)],
    );
    let app2 = router(&env2.app_state);
    let (_, _, manifest) = call_json(&app2, Method::GET, "/stremio/tok-skip/skipper/manifest.json").await;
    assert_eq!(manifest["catalogs"], json!([]));
    assert_eq!(manifest["types"], json!([]));
}

#[tokio::test]
async fn manifest_bouquet_on_m3u_view() {
    let target = make_target(
        "m3ut",
        1,
        vec![m3u_output(false), stremio_output(Some("M3U Addon"), StremioStreamFormat::Hls, Some(TargetType::M3u))],
    );
    let users =
        vec![TargetUserDto { target: "m3ut".to_string(), credentials: vec![user_dto("alice", "pass", "tok1")] }];
    let env = setup_env(&[target], users, Vec::new());
    store_m3u(
        &env,
        "m3ut",
        vec![
            m3u_item(1, 1, "News", "News Ch", PlaylistItemType::Live),
            m3u_item(2, 2, "Sports", "Sport Ch", PlaylistItemType::Live),
        ],
    );
    save_user_bouquet(
        &env.app_state.app_config,
        "m3ut",
        "alice",
        &PlaylistBouquetDto {
            m3u: Some(PlaylistClusterBouquetDto { live: Some(vec!["Sports".to_string()]), ..Default::default() }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let app = router(&env.app_state);
    let (_, _, manifest) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/manifest.json").await;
    let names: Vec<&str> =
        manifest["catalogs"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["Sports"]);
}

fn catalog_env(item_count: u32) -> (TestEnv, String) {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let items: Vec<XtreamPlaylistItem> = (1..=item_count)
        .map(|vid| {
            let name = if vid % 2 == 0 { format!("Alpha {vid}") } else { format!("Beta {vid}") };
            xtream_item(vid, vid, "News", &name, PlaylistItemType::Live, XtreamCluster::Live)
        })
        .collect();
    store_xtream(&env, "main", XtreamCluster::Live, items);
    (env, encode_catalog_id(StremioType::Tv, "News"))
}

#[tokio::test]
async fn catalog_paging_search_and_validation() {
    let (env, catalog_id) = catalog_env(5);
    let app = router(&env.app_state);
    let base = format!("/stremio/tok1/main/catalog/tv/{catalog_id}");

    let names = |body: &Value| -> Vec<String> {
        body["metas"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect()
    };
    let (status, _, body) = call_json(&app, Method::GET, &format!("{base}.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body), vec!["Beta 1", "Alpha 2", "Beta 3", "Alpha 4", "Beta 5"]);

    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/skip=2.json")).await;
    assert_eq!(names(&body), vec!["Beta 3", "Alpha 4", "Beta 5"]);
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/skip=5.json")).await;
    assert_eq!(body["metas"], json!([]));
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/skip=100.json")).await;
    assert_eq!(body["metas"], json!([]));

    // Search is case-insensitive and decodes both %20 and +.
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/search=alpha.json")).await;
    assert_eq!(names(&body), vec!["Alpha 2", "Alpha 4"]);
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/search=Beta%203.json")).await;
    assert_eq!(names(&body), vec!["Beta 3"]);
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/search=Beta+3.json")).await;
    assert_eq!(names(&body), vec!["Beta 3"]);
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/search=alpha&skip=1.json")).await;
    assert_eq!(names(&body), vec!["Alpha 4"]);
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/search=%20%20.json")).await;
    assert_eq!(names(&body).len(), 5);
    // Unknown extra keys are ignored.
    let (status, _, body) = call_json(&app, Method::GET, &format!("{base}/genre=News.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names(&body).len(), 5);

    let (status, headers, _) = call_json(&app, Method::GET, &format!("{base}/skip=abc.json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_private(&headers);
    let (status, _, _) = call_json(&app, Method::GET, &base).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let unknown = encode_catalog_id(StremioType::Tv, "Nope");
    let (status, _, _) = call_json(&app, Method::GET, &format!("/stremio/tok1/main/catalog/tv/{unknown}.json")).await;
    // A well-formed catalog of an empty group answers with no items, an
    // unknown type or malformed id is a 404 (checked below).
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/catalog/radio/x.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/catalog/tv/tuliprox_tv_!!!.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let long_id = encode_catalog_id(StremioType::Tv, &"a".repeat(600));
    let (status, _, _) = call_json(&app, Method::GET, &format!("/stremio/tok1/main/catalog/tv/{long_id}.json")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn catalog_caps_at_one_hundred_items() {
    let (env, catalog_id) = catalog_env(105);
    let app = router(&env.app_state);
    let base = format!("/stremio/tok1/main/catalog/tv/{catalog_id}");
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}.json")).await;
    assert_eq!(body["metas"].as_array().unwrap().len(), 100);
    assert_eq!(body["metas"][0]["id"], "tuliprox:tv:1");
    assert_eq!(body["metas"][99]["id"], "tuliprox:tv:100");
    let (_, _, body) = call_json(&app, Method::GET, &format!("{base}/skip=100.json")).await;
    let metas = body["metas"].as_array().unwrap();
    assert_eq!(metas.len(), 5);
    assert_eq!(metas[0]["id"], "tuliprox:tv:101");
}

#[tokio::test]
async fn live_catalog_and_meta_include_current_epg() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let mut ch1 = xtream_item(1, 1, "News", "Channel One", PlaylistItemType::Live, XtreamCluster::Live);
    ch1.epg_channel_id = Some("ch1".intern());
    ch1.logo = "https://cdn.example/ch1.png".intern();
    let mut ch2 = xtream_item(2, 2, "News", "Channel Two", PlaylistItemType::Live, XtreamCluster::Live);
    ch2.epg_channel_id = Some("ch1".intern());
    store_xtream(&env, "main", XtreamCluster::Live, vec![ch1, ch2]);
    store_epg(
        &env,
        "main",
        true,
        &[EpgChannel {
            id: "ch1".intern(),
            title: None,
            icon: None,
            programmes: vec![current_programme("Morning Show", Some("Wake up"))],
        }],
    );
    let app = router(&env.app_state);
    let catalog_id = encode_catalog_id(StremioType::Tv, "News");
    let (status, _, body) =
        call_json(&app, Method::GET, &format!("/stremio/tok1/main/catalog/tv/{catalog_id}.json")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["metas"][0]["description"], "Morning Show - Wake up");
    assert_eq!(body["metas"][0]["poster"], "http://example.test:8080/proxy/resource/live/alice/pass/1/logo");

    let (status, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/tv/tuliprox:tv:1.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["meta"]["description"], "Morning Show - Wake up");
    assert_eq!(body["meta"]["type"], "tv");

    // Without a programme description only the title is used.
    store_epg(
        &env,
        "main",
        true,
        &[EpgChannel {
            id: "ch1".intern(),
            title: None,
            icon: None,
            programmes: vec![current_programme("Solo Title", None)],
        }],
    );
    let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/tv/tuliprox:tv:1.json").await;
    assert_eq!(body["meta"]["description"], "Solo Title");
    // A blank description behaves like a missing one.
    store_epg(
        &env,
        "main",
        true,
        &[EpgChannel {
            id: "ch1".intern(),
            title: None,
            icon: None,
            programmes: vec![current_programme("Blank Desc", Some("  "))],
        }],
    );
    let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/tv/tuliprox:tv:1.json").await;
    assert_eq!(body["meta"]["description"], "Blank Desc");
}

#[tokio::test]
async fn movie_meta_fields_and_poster_rules() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let mut movie = xtream_item(10, 1, "Films", "The Film", PlaylistItemType::Video, XtreamCluster::Video);
    movie.additional_properties = Some(movie_properties("mp4"));
    store_xtream(&env, "main", XtreamCluster::Video, vec![movie]);
    let app = router(&env.app_state);

    let (status, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/movie/tuliprox:movie:10.json").await;
    assert_eq!(status, StatusCode::OK);
    let meta = &body["meta"];
    assert_eq!(meta["name"], "The Film");
    assert_eq!(meta["description"], "A plot");
    assert_eq!(meta["releaseInfo"], "2020");
    assert_eq!(meta["runtime"], "120 min");
    assert_eq!(meta["imdbRating"], "8.5");
    assert_eq!(meta["genres"], json!(["Action", "Drama"]));
    assert_eq!(meta["director"], json!(["Dir One", "Dir Two"]));
    assert_eq!(meta["cast"], json!(["Actor A", "Actor B"]));
    // cover_big is served through its valid resource field name.
    assert_eq!(meta["poster"], "http://example.test:8080/proxy/resource/movie/alice/pass/10/nfo_cover_big");
    assert_eq!(meta["background"], "http://example.test:8080/proxy/resource/movie/alice/pass/10/nfo_backdrop_path");

    // Catalog preview carries the same poster.
    let catalog_id = encode_catalog_id(StremioType::Movie, "Films");
    let (_, _, body) =
        call_json(&app, Method::GET, &format!("/stremio/tok1/main/catalog/movie/{catalog_id}.json")).await;
    assert_eq!(body["metas"][0]["poster"], "http://example.test:8080/proxy/resource/movie/alice/pass/10/nfo_cover_big");
    assert_eq!(body["metas"][0]["releaseInfo"], "2020");
    assert_eq!(body["metas"][0]["imdbRating"], "8.5");
}

#[tokio::test]
async fn poster_falls_back_to_raw_url_for_unsupported_fields() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    // Only stream_icon (no valid resource field) is set: the raw URL is used.
    let mut movie = xtream_item(10, 1, "Films", "Icon Film", PlaylistItemType::Video, XtreamCluster::Video);
    movie.additional_properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
        stream_icon: "https://cdn.example/only-icon.png".intern(),
        container_extension: "mp4".intern(),
        ..VideoStreamProperties::default()
    })));
    store_xtream(&env, "main", XtreamCluster::Video, vec![movie]);
    let app = router(&env.app_state);
    let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/movie/tuliprox:movie:10.json").await;
    assert_eq!(body["meta"]["poster"], "https://cdn.example/only-icon.png");
}

#[tokio::test]
async fn series_meta_has_sorted_videos() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let mut series = xtream_item(20, 1, "Shows", "The Show", PlaylistItemType::SeriesInfo, XtreamCluster::Series);
    series.additional_properties = Some(series_properties(true));
    store_xtream(&env, "main", XtreamCluster::Series, vec![series]);
    let app = router(&env.app_state);

    let (status, _, body) =
        call_json(&app, Method::GET, "/stremio/tok1/main/meta/series/tuliprox:series:20.json").await;
    assert_eq!(status, StatusCode::OK);
    let meta = &body["meta"];
    assert_eq!(meta["name"], "The Show");
    assert_eq!(meta["description"], "Series plot");
    assert_eq!(meta["releaseInfo"], "2021");
    let videos = meta["videos"].as_array().unwrap();
    assert_eq!(videos.len(), 2);
    assert_eq!(videos[0]["id"], "tuliprox:series:20:501");
    assert_eq!(videos[0]["season"], 1);
    assert_eq!(videos[0]["episode"], 1);
    assert_eq!(videos[0]["title"], "First");
    assert_eq!(videos[0]["thumbnail"], "https://cdn.example/ep501.jpg");
    assert_eq!(videos[0]["overview"], "Plot First");
    assert_eq!(videos[0]["released"], "2021-01-02T00:00:00+00:00");
    assert_eq!(videos[1]["id"], "tuliprox:series:20:502");
    assert_eq!(videos[1]["episode"], 2);

    // An episode id is not a series meta id.
    let (status, _, _) =
        call_json(&app, Method::GET, "/stremio/tok1/main/meta/series/tuliprox:series:20:501.json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A missing series is a 404.
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/series/tuliprox:series:99.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn persist_m3u_production(env: &TestEnv, target: &ConfigTarget, groups: &[PlaylistGroup]) {
    let cfg = env.app_state.app_config.config.load_full();
    let target_path = ensure_target_storage_path(&cfg, target.name.as_str()).await.unwrap();
    let m3u_output = target.get_m3u_output().expect("m3u output");
    m3u_write_playlist(&env.app_state.app_config, target, m3u_output, &target_path, groups, true).await.unwrap();
}

fn m3u_playlist_groups() -> Vec<PlaylistGroup> {
    let series_info = PlaylistItem {
        header: PlaylistItemHeader {
            id: "series-30".intern(),
            virtual_id: VirtualId::new(30),
            name: "M3U Show".intern(),
            title: "M3U Show".intern(),
            group: "Shows".intern(),
            item_type: PlaylistItemType::SeriesInfo,
            xtream_cluster: XtreamCluster::Series,
            additional_properties: Some(series_properties(true)),
            input_name: "in1".intern(),
            ..PlaylistItemHeader::default()
        },
    };
    let series_episode = PlaylistItem {
        header: PlaylistItemHeader {
            id: "series-ep-31".intern(),
            virtual_id: VirtualId::new(31),
            name: "M3U Show S01E01".intern(),
            title: "M3U Show S01E01".intern(),
            group: "Shows".intern(),
            url: "http://provider/31.mkv".intern(),
            item_type: PlaylistItemType::Series,
            xtream_cluster: XtreamCluster::Series,
            input_name: "in1".intern(),
            ..PlaylistItemHeader::default()
        },
    };
    let live_channel = PlaylistItem {
        header: PlaylistItemHeader {
            id: "live-1".intern(),
            virtual_id: VirtualId::new(1),
            name: "News One".intern(),
            title: "News One".intern(),
            group: "News".intern(),
            url: "http://provider/1.ts".intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            input_name: "in1".intern(),
            ..PlaylistItemHeader::default()
        },
    };
    vec![
        PlaylistGroup {
            id: 1,
            title: "Shows".intern(),
            channels: vec![series_info, series_episode],
            xtream_cluster: XtreamCluster::Series,
        },
        PlaylistGroup {
            id: 2,
            title: "News".intern(),
            channels: vec![live_channel],
            xtream_cluster: XtreamCluster::Live,
        },
    ]
}

#[tokio::test]
async fn xtream_series_meta_without_episodes_returns_empty_videos() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let mut series = xtream_item(20, 1, "Shows", "Empty Show", PlaylistItemType::SeriesInfo, XtreamCluster::Series);
    series.additional_properties = Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
        cover: "https://cdn.example/series.jpg".intern(),
        details: Some(SeriesStreamDetailProperties::new(None, Vec::new(), Some(Vec::new()))),
        ..SeriesStreamProperties::default()
    })));
    store_xtream(&env, "main", XtreamCluster::Series, vec![series]);
    let app = router(&env.app_state);
    let (status, _, body) =
        call_json(&app, Method::GET, "/stremio/tok1/main/meta/series/tuliprox:series:20.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["meta"]["videos"], json!([]));
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/series/tuliprox:series:20.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn m3u_production_writer_omits_series_info_and_catalog() {
    let target = make_target(
        "m3ut",
        1,
        vec![m3u_output(false), stremio_output(Some("M3U Addon"), StremioStreamFormat::Hls, Some(TargetType::M3u))],
    );
    let env = setup_env(std::slice::from_ref(&target), basic_user("m3ut"), Vec::new());
    persist_m3u_production(&env, &target, &m3u_playlist_groups()).await;

    let cfg = env.app_state.app_config.config.load_full();
    let target_path = get_target_storage_path(&cfg, "m3ut").unwrap();
    let db_path = m3u_get_file_path_for_db(&target_path);
    let tree = BPlusTree::<u32, M3uPlaylistItem>::load(&db_path).unwrap();
    assert!(tree.query(&30).is_none(), "production M3U writer must drop SeriesInfo");
    assert!(tree.query(&31).is_some(), "production M3U writer must keep Series episodes");

    let app = router(&env.app_state);
    let (status, _, manifest) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/manifest.json").await;
    assert_eq!(status, StatusCode::OK);
    let catalogs = manifest["catalogs"].as_array().unwrap();
    assert!(catalogs.iter().all(|catalog| catalog["type"] != "series"), "{catalogs:?}");
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/meta/series/tuliprox:series:30.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/meta/series/tuliprox:series:31.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn stream_series_container_and_episode_guards() {
    let env = stream_env(StremioStreamFormat::Hls);
    let app = router(&env.app_state);
    let (status, _, _) = call(&app, Method::HEAD, "/stremio/tok1/main/stream/series/tuliprox:series:20:999.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(&app, Method::HEAD, "/stremio/tok1/main/stream/series/tuliprox:series:20:501.json").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/series/tuliprox:series:20.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let target = make_target(
        "m3ut",
        1,
        vec![m3u_output(false), stremio_output(Some("M3U Addon"), StremioStreamFormat::Hls, Some(TargetType::M3u))],
    );
    let env = setup_env(std::slice::from_ref(&target), basic_user("m3ut"), Vec::new());
    persist_m3u_production(&env, &target, &m3u_playlist_groups()).await;
    let app = router(&env.app_state);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/stream/series/tuliprox:series:30.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) =
        call_json(&app, Method::GET, "/stremio/tok1/m3ut/stream/series/tuliprox:series:31:502.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/stream/series/tuliprox:series:31.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

fn stream_env(format: StremioStreamFormat) -> TestEnv {
    let target = basic_target("main", format);
    // Credentials with characters that must be percent-encoded in URLs.
    let users =
        vec![TargetUserDto { target: "main".to_string(), credentials: vec![user_dto("al ice", "p@ss/word", "tok1")] }];
    let env = setup_env(&[target], users, Vec::new());
    store_xtream(
        &env,
        "main",
        XtreamCluster::Live,
        vec![xtream_item(1, 1, "News", "Channel One", PlaylistItemType::Live, XtreamCluster::Live)],
    );
    let mut movie = xtream_item(10, 1, "Films", "The Film", PlaylistItemType::Video, XtreamCluster::Video);
    movie.additional_properties = Some(movie_properties("ts"));
    store_xtream(&env, "main", XtreamCluster::Video, vec![movie]);
    let mut series = xtream_item(20, 1, "Shows", "The Show", PlaylistItemType::SeriesInfo, XtreamCluster::Series);
    series.additional_properties = Some(series_properties(true));
    store_xtream(&env, "main", XtreamCluster::Series, vec![series]);
    env
}

#[tokio::test]
async fn stream_urls_hls_ts_movie_and_series() {
    let env = stream_env(StremioStreamFormat::Hls);
    let app = router(&env.app_state);
    let (status, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/tv/tuliprox:tv:1.json").await;
    assert_eq!(status, StatusCode::OK);
    let stream = &body["streams"][0];
    assert_eq!(stream["url"], "http://example.test:8080/proxy/live/al%20ice/p%40ss%2Fword/1.m3u8");
    assert!(stream.get("behaviorHints").is_none());
    assert_eq!(stream["name"], "My Addon");

    let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/movie/tuliprox:movie:10.json").await;
    let stream = &body["streams"][0];
    assert_eq!(stream["url"], "http://example.test:8080/proxy/movie/al%20ice/p%40ss%2Fword/10.ts");
    assert_eq!(stream["behaviorHints"], json!({ "notWebReady": true }));

    let (_, _, body) =
        call_json(&app, Method::GET, "/stremio/tok1/main/stream/series/tuliprox:series:20:501.json").await;
    let stream = &body["streams"][0];
    assert_eq!(stream["url"], "http://example.test:8080/proxy/series/al%20ice/p%40ss%2Fword/501.mkv");
    assert!(stream.get("behaviorHints").is_none());

    let (status, _, _) =
        call_json(&app, Method::GET, "/stremio/tok1/main/stream/series/tuliprox:series:20:999.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/tv/tuliprox:tv:99.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/tv/other:tv:1.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/tv/tuliprox:tv:0.json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // TS format: .ts with notWebReady.
    let env = stream_env(StremioStreamFormat::Ts);
    let app = router(&env.app_state);
    let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/stream/tv/tuliprox:tv:1.json").await;
    let stream = &body["streams"][0];
    assert_eq!(stream["url"], "http://example.test:8080/proxy/live/al%20ice/p%40ss%2Fword/1.ts");
    assert_eq!(stream["behaviorHints"], json!({ "notWebReady": true }));
}

#[tokio::test]
async fn stream_urls_on_m3u_view() {
    for (include_type, live_url, movie_url) in [
        (
            true,
            "http://example.test:8080/proxy/m3u-stream/live/alice/pass/1.m3u8",
            "http://example.test:8080/proxy/m3u-stream/movie/alice/pass/10.mp4",
        ),
        (
            false,
            "http://example.test:8080/proxy/m3u-stream/alice/pass/1.m3u8",
            "http://example.test:8080/proxy/m3u-stream/alice/pass/10.mp4",
        ),
    ] {
        let target = make_target(
            "m3ut",
            1,
            vec![
                m3u_output(include_type),
                stremio_output(Some("M3U Addon"), StremioStreamFormat::Hls, Some(TargetType::M3u)),
            ],
        );
        let env = setup_env(&[target], basic_user("m3ut"), Vec::new());
        let mut movie = m3u_item(10, 1, "Films", "The Film", PlaylistItemType::Video);
        movie.additional_properties = Some(movie_properties("mp4"));
        store_m3u(&env, "m3ut", vec![m3u_item(1, 1, "News", "Channel One", PlaylistItemType::Live), movie]);
        let app = router(&env.app_state);
        let (status, _, body) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/stream/tv/tuliprox:tv:1.json").await;
        assert_eq!(status, StatusCode::OK, "include_type={include_type}");
        assert_eq!(body["streams"][0]["url"], live_url, "include_type={include_type}");
        let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/m3ut/stream/movie/tuliprox:movie:10.json").await;
        assert_eq!(body["streams"][0]["url"], movie_url, "include_type={include_type}");
    }
}

#[tokio::test]
async fn auth_failures_and_no_stremio_output() {
    let target = basic_target("main", StremioStreamFormat::Hls);
    let plain = make_target("plain", 2, vec![xtream_output()]);
    let mut disabled = user_dto("disabled", "pass", "tok-disabled");
    disabled.status = Some(ProxyUserStatus::Disabled);
    let mut expired = user_dto("expired", "pass", "tok-expired");
    expired.exp_date = Some(1);
    let mut network = user_dto("network", "pass", "tok-network");
    network.network_access =
        Some(NetworkAccessDto { allowed_countries: None, allowed_networks: Some(vec!["10.0.0.0/8".to_string()]) });
    let users = vec![
        TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", "pass", "tok1"), disabled, network, expired],
        },
        TargetUserDto { target: "plain".to_string(), credentials: vec![user_dto("carol", "pass", "tok-plain")] },
    ];
    let env = setup_env(&[target, plain], users, Vec::new());
    store_xtream(
        &env,
        "main",
        XtreamCluster::Live,
        vec![xtream_item(1, 1, "News", "Ch", PlaylistItemType::Live, XtreamCluster::Live)],
    );
    let app = router(&env.app_state);
    let auth_status = env.app_state.app_config.get_auth_error_status();

    for uri in [
        "/stremio/unknown/main/manifest.json",
        "/stremio/%20/main/manifest.json",
        "/stremio/tok-plain/main/manifest.json",
        "/stremio/tok-disabled/main/manifest.json",
        "/stremio/tok-expired/main/manifest.json",
        "/stremio/tok-network/main/manifest.json",
        "/stremio/tok1/other/manifest.json",
    ] {
        let (status, headers, body) = call(&app, Method::GET, uri).await;
        assert_eq!(status, auth_status, "{uri}");
        assert_private(&headers);
        assert!(body.is_empty(), "{uri}");
    }
    // A target without a stremio output is a 404 for its own token.
    let (status, headers, _) = call(&app, Method::GET, "/stremio/tok-plain/plain/manifest.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_private(&headers);
}

#[tokio::test]
async fn head_requests_and_cors() {
    let env = stream_env(StremioStreamFormat::Hls);
    let app = router(&env.app_state);
    let catalog_id = encode_catalog_id(StremioType::Tv, "News");
    for uri in [
        "/stremio/tok1/main/manifest.json".to_string(),
        format!("/stremio/tok1/main/catalog/tv/{catalog_id}.json"),
        "/stremio/tok1/main/meta/tv/tuliprox:tv:1.json".to_string(),
        "/stremio/tok1/main/meta/series/tuliprox:series:20.json".to_string(),
        "/stremio/tok1/main/stream/tv/tuliprox:tv:1.json".to_string(),
        "/stremio/tok1/main/stream/series/tuliprox:series:20:501.json".to_string(),
    ] {
        let (status, headers, body) = call(&app, Method::HEAD, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(body.is_empty(), "{uri}");
        assert_private(&headers);
        assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/json", "{uri}");
    }
    // HEAD on a missing item and with a bad token keeps the error status.
    let (status, headers, body) = call(&app, Method::HEAD, "/stremio/tok1/main/meta/tv/tuliprox:tv:99.json").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, Vec::<u8>::new());
    assert_private(&headers);
    let (status, _, body) = call(&app, Method::HEAD, "/stremio/bad/main/manifest.json").await;
    assert_eq!(status, env.app_state.app_config.get_auth_error_status());
    assert_eq!(body, Vec::<u8>::new());

    // CORS on a normal response and on a preflight request.
    let (status, headers, _) = call(&app, Method::GET, "/stremio/tok1/main/manifest.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "*");
    let req = Request::builder()
        .method(Method::OPTIONS)
        .uri("/stremio/tok1/main/manifest.json")
        .header(header::ORIGIN, "https://web.stremio.com")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "*");
    // Errors also carry the private cache header.
    let (status, headers, _) = call(&app, Method::GET, "/stremio/bad/main/manifest.json").await;
    assert_eq!(status, env.app_state.app_config.get_auth_error_status());
    assert_private(&headers);
}

#[tokio::test]
async fn poster_uses_raw_url_when_rewrite_disabled_and_m3u_resource_url() {
    // Rewrite disabled: the raw cover URL is used, not a resource URL.
    let target = basic_target("main", StremioStreamFormat::Hls);
    let env = setup_env(&[target], basic_user("main"), Vec::new());
    let mut movie = xtream_item(10, 1, "Films", "The Film", PlaylistItemType::Video, XtreamCluster::Video);
    movie.additional_properties = Some(movie_properties("mp4"));
    store_xtream(&env, "main", XtreamCluster::Video, vec![movie]);
    let mut config = (*env.app_state.app_config.config.load_full()).clone();
    config.reverse_proxy = Some(crate::model::ReverseProxyConfig::from(&shared::model::ReverseProxyConfigDto {
        resource_rewrite_disabled: true,
        ..shared::model::ReverseProxyConfigDto::default()
    }));
    env.app_state.app_config.config.store(Arc::new(config));
    let app = router(&env.app_state);
    let (_, _, body) = call_json(&app, Method::GET, "/stremio/tok1/main/meta/movie/tuliprox:movie:10.json").await;
    assert_eq!(body["meta"]["poster"], "https://cdn.example/cover-big.jpg");

    // M3U view: the logo is served through the m3u resource route.
    let target = make_target(
        "m3ut",
        1,
        vec![m3u_output(false), stremio_output(Some("M3U Addon"), StremioStreamFormat::Hls, Some(TargetType::M3u))],
    );
    let env = setup_env(&[target], basic_user("m3ut"), Vec::new());
    let mut item = m3u_item(1, 1, "News", "Channel One", PlaylistItemType::Live);
    item.logo = "https://cdn.example/logo.png".intern();
    store_m3u(&env, "m3ut", vec![item]);
    let app = router(&env.app_state);
    let catalog_id = encode_catalog_id(StremioType::Tv, "News");
    let (_, _, body) = call_json(&app, Method::GET, &format!("/stremio/tok1/m3ut/catalog/tv/{catalog_id}.json")).await;
    assert_eq!(body["metas"][0]["poster"], "http://example.test:8080/proxy/resource/m3u/alice/pass/1/logo");
}
