mod access;
mod browse;
mod media;
mod playback;
mod playlists;
mod queue;
mod radio;
mod spotify;

pub(super) use super::*;
#[allow(unused_imports)]
pub(super) use super::{
    access::*, browse::*, dto::*, media::*, playback::*, playlists::*, queue::*, radio::*, spotify::*,
};
pub(super) use crate::{
    api::{
        endpoints::music::subsonic::lyrics::store_test_entries,
        model::{
            create_test_app_state,
            music::import::{EmbedFetchError, SpotifyEmbedFetcher},
            AppState, MusicView, PlayStat, PlaylistData, QueueData, TargetMusicSet, UserStateData, WebPlayAdmission,
            MAX_PLAYLIST_ENTRIES, MAX_PLAY_QUEUE_ENTRIES,
        },
    },
    auth::{
        create_bound_access_token, create_cover_access_token, create_jwt_api_user, scope, verify_bound_access_token,
    },
    model::{
        ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, LibraryConfig, LibraryMetadataConfig,
        LibraryPlaylistConfig, LibraryScanDirectory, SourcesConfig,
    },
};
pub(super) use axum::{
    body::{to_bytes, Body},
    extract::Extension,
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::Response,
};
pub(super) use shared::model::{
    ApiProxyConfigDto, InputType, LibraryContentType, MusicAlbumDto, MusicPageDto, MusicQueuePageDto, MusicSearchDto,
    MusicTrackDto, Permission, PlayerCapabilitiesDto, PlayerFeaturesDto, ProxyUserCredentialsDto, TargetUserDto,
    UserId, WebAuthConfigDto, WebUiConfigDto, XtreamTargetOutputDto,
};
pub(super) use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};
pub(super) use tempfile::TempDir;
pub(super) use tower::ServiceExt;
pub(super) use tuliprox_library::library::{
    music_index::{MusicIndex, MusicScanDir},
    MediaMetadata, MetadataCacheEntry, MusicMetadata,
};

pub(super) const DAY: i64 = 24 * 60 * 60 * 1000;

pub(super) fn test_track(title: &str, artist: &str, album: &str) -> MusicMetadata {
    MusicMetadata {
        title: title.to_string(),
        artist: artist.to_string(),
        album_artist: Some(artist.to_string()),
        album: album.to_string(),
        suffix: "mp3".to_string(),
        content_type: "audio/mpeg".to_string(),
        ..MusicMetadata::default()
    }
}

pub(super) fn entry(path: &str, metadata: MusicMetadata) -> MetadataCacheEntry {
    MetadataCacheEntry::new(path.to_string(), 1, 1, MediaMetadata::Music(metadata))
}

pub(super) fn build_test_index(lib: &std::path::Path) -> (MusicIndex, Vec<MetadataCacheEntry>) {
    let base = lib.to_string_lossy().into_owned();
    let mut abbey_one = test_track("Abbey One", "Alpha Artist", "Abbey");
    abbey_one.year = Some(1969);
    abbey_one.genre = Some("Jazz".to_string());
    abbey_one.track = Some(1);
    abbey_one.duration_secs = Some(100);
    abbey_one.created = 1_700_000_100;
    abbey_one.cover_path = Some(format!("{base}/Alpha Artist/Abbey/cover.jpg"));
    abbey_one.lyrics = Some("embedded one\nembedded two".to_string());
    abbey_one.lyrics_path = Some(format!("{base}/Alpha Artist/Abbey/01 - Abbey One.lrc"));
    let mut abbey_two = test_track("Abbey Two", "Alpha Artist", "Abbey");
    abbey_two.year = Some(1969);
    abbey_two.genre = Some("Jazz".to_string());
    abbey_two.track = Some(2);
    abbey_two.duration_secs = Some(110);
    abbey_two.created = 1_700_000_100;
    abbey_two.lyrics = Some("plain two".to_string());
    let mut alpha = test_track("Alpha Song", "Beta Band", "Zoo");
    alpha.year = Some(1975);
    alpha.genre = Some("Rock".to_string());
    alpha.track = Some(1);
    alpha.duration_secs = Some(120);
    alpha.created = 1_700_000_400;
    let mut zulu = test_track("Zulu Song", "Beta Band", "Zoo");
    zulu.year = Some(1975);
    zulu.genre = Some("Rock".to_string());
    zulu.track = Some(2);
    zulu.duration_secs = Some(130);
    zulu.created = 1_700_000_400;
    let mut middle = test_track("Middle Song", "Solo", "Middle");
    middle.year = Some(2000);
    middle.genre = Some("Pop".to_string());
    middle.track = Some(1);
    middle.duration_secs = Some(90);
    middle.created = 1_700_000_300;
    let mut other = test_track("Other Song", "Other Artist", "Other Album");
    other.year = Some(2020);
    other.genre = Some("Blues".to_string());
    other.track = Some(1);
    other.duration_secs = Some(80);
    other.created = 1_700_000_500;
    let entries = vec![
        entry(&format!("{base}/Alpha Artist/Abbey/01 - Abbey One.mp3"), abbey_one),
        entry(&format!("{base}/Alpha Artist/Abbey/02 - Abbey Two.mp3"), abbey_two),
        entry(&format!("{base}/Beta Band/Zoo/01 - Alpha Song.mp3"), alpha),
        entry(&format!("{base}/Beta Band/Zoo/02 - Zulu Song.mp3"), zulu),
        entry(&format!("{base}/Solo/Middle/01 - Middle Song.mp3"), middle),
        entry(&format!("{base}/Other Artist/Other Album/01 - Other Song.mp3"), other),
    ];
    let index = MusicIndex::build(
        &entries,
        &[MusicScanDir {
            path: base,
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }],
        "The",
    );
    (index, entries)
}

pub(super) struct Ids {
    pub(super) abbey_one: String,
    pub(super) abbey_two: String,
    pub(super) alpha: String,
    pub(super) zulu: String,
    pub(super) middle: String,
    pub(super) other: String,
    pub(super) abbey_album: String,
    pub(super) zoo_album: String,
    pub(super) middle_album: String,
    pub(super) other_album: String,
    pub(super) alpha_artist: String,
    pub(super) beta_artist: String,
    pub(super) other_artist: String,
}

pub(super) fn ids_of(index: &MusicIndex) -> Ids {
    let track = |title: &str| {
        index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
    };
    let album = |name: &str| {
        index.albums().iter().find(|album| album.name.as_ref() == name).expect("fixture album").id.to_string()
    };
    let artist = |name: &str| {
        index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
    };
    Ids {
        abbey_one: track("Abbey One"),
        abbey_two: track("Abbey Two"),
        alpha: track("Alpha Song"),
        zulu: track("Zulu Song"),
        middle: track("Middle Song"),
        other: track("Other Song"),
        abbey_album: album("Abbey"),
        zoo_album: album("Zoo"),
        middle_album: album("Middle"),
        other_album: album("Other Album"),
        alpha_artist: artist("Alpha Artist"),
        beta_artist: artist("Beta Band"),
        other_artist: artist("Other Artist"),
    }
}

pub(super) fn music_user(username: &str, music: bool, music_id: Option<&str>) -> ProxyUserCredentialsDto {
    ProxyUserCredentialsDto {
        username: username.to_string(),
        password: "pass".to_string(),
        ui_enabled: true,
        music_id: music_id.map(str::to_string),
        player_features: Some(PlayerFeaturesDto { music: Some(music), ..Default::default() }),
        ..Default::default()
    }
}

pub(super) fn make_target(id: u16, name: &str) -> Arc<ConfigTarget> {
    Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id,
        enabled: true,
        name: name.to_string(),
        options: None,
        sort: None,
        filter: tuliprox_core::model::StagedFilter::default(),
        output: vec![
            tuliprox_core::model::TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
                &XtreamTargetOutputDto::default(),
            )),
            tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
                &shared::model::M3uTargetOutputDto::default(),
            )),
            tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default()),
        ],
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

pub(super) fn make_music_only_target(id: u16, name: &str) -> Arc<ConfigTarget> {
    let mut target = make_target(id, name);
    Arc::make_mut(&mut target).output =
        vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
    target
}

pub(super) fn make_plain_target(id: u16, name: &str) -> Arc<ConfigTarget> {
    let mut target = make_target(id, name);
    Arc::make_mut(&mut target).output = vec![tuliprox_core::model::TargetOutput::M3u(
        tuliprox_core::model::M3uTargetOutput::from(&shared::model::M3uTargetOutputDto::default()),
    )];
    target
}

pub(super) fn write_catalog(state: &AppState, target: &str, ids: &[String]) {
    let config = state.app_config.config.load();
    let target_path = tuliprox_repository::get_target_storage_path(&config, target).expect("target path");
    std::fs::create_dir_all(&target_path).expect("target dir");
    let file = serde_json::json!({ "version": 1, "track_ids": ids });
    std::fs::write(
        tuliprox_repository::get_target_music_tracks_file_path(&target_path),
        serde_json::to_string_pretty(&file).expect("catalog json"),
    )
    .expect("catalog write");
}

pub(super) struct Env {
    pub(super) _dir: TempDir,
    pub(super) _lib: TempDir,
    pub(super) state: Arc<AppState>,
    pub(super) index: Arc<MusicIndex>,
    pub(super) ids: Ids,
    pub(super) alice: String,
    pub(super) mallory: String,
    pub(super) carol: String,
    pub(super) eve: String,
    pub(super) nora: String,
}

pub(super) fn router(state: &Arc<AppState>) -> axum::Router {
    crate::api::endpoints::me_player_api::me_player_api_register("")
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(state))
}

pub(super) async fn get(state: &Arc<AppState>, token: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request builds");
    let response = router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

pub(super) async fn get_raw(
    state: &Arc<AppState>,
    token: &str,
    uri: &str,
    accept: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(uri).header("Authorization", format!("Bearer {token}"));
    if let Some(accept) = accept {
        builder = builder.header("Accept", accept);
    }
    let request = builder.body(Body::empty()).expect("request builds");
    let response = router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
    (status, headers, bytes.to_vec())
}

pub(super) async fn call_jwt(
    state: &Arc<AppState>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method(method).uri(uri).header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        builder = builder.header("Content-Type", "application/json");
    }
    let request =
        builder.body(body.map_or_else(Body::empty, |value| Body::from(value.to_string()))).expect("request builds");
    let response = router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

pub(super) fn media_router(state: &Arc<AppState>) -> axum::Router {
    axum::Router::new()
        .merge(crate::api::endpoints::me_player_api::me_player_api_register(""))
        .nest("/api/v1", music_media_api_register(axum::Router::new()))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(state))
}

pub(super) async fn call_media(
    state: &Arc<AppState>,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method("GET").uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(Body::empty()).expect("request builds");
    let response = media_router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads").to_vec();
    (status, headers, bytes)
}

pub(super) const MEDIA_SONG_BYTES: &[u8] = b"0123456789ABCDEFGHIJ";

#[allow(clippy::used_underscore_binding)]
pub(super) fn abbey_dir(env: &Env) -> std::path::PathBuf { env._lib.path().join("Alpha Artist").join("Abbey") }

pub(super) fn write_media_files(env: &Env) {
    let dir = abbey_dir(env);
    std::fs::create_dir_all(&dir).expect("album dir");
    std::fs::write(dir.join("01 - Abbey One.mp3"), MEDIA_SONG_BYTES).expect("song writes");
    std::fs::write(dir.join("02 - Abbey Two.mp3"), b"second-song-bytes").expect("song writes");
}

pub(super) fn write_cover_file(env: &Env) {
    let dir = abbey_dir(env);
    std::fs::create_dir_all(&dir).expect("album dir");
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.extend_from_slice(b"fake-jpeg-cover-payload-for-the-media-tests");
    std::fs::write(dir.join("cover.jpg"), bytes).expect("cover writes");
}

pub(super) fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub(super) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_string)
}

pub(super) fn stream_token(env: &Env, subject: &str, resource: &str) -> String {
    create_bound_access_token(&env.state.app_config.access_token_secret, 3600, scope::MUSIC_STREAM, subject, resource)
}

pub(super) fn subject_handle(key: &str) -> String { tuliprox_core::model::music_state_subject_handle(key) }

pub(super) fn item_ids(page: &serde_json::Value) -> Vec<String> {
    page["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["id"].as_str().expect("id").to_string())
        .collect()
}

pub(super) fn titles(items: &[serde_json::Value]) -> Vec<String> {
    items.iter().map(|item| item["title"].as_str().expect("title").to_string()).collect()
}

pub(super) async fn setup_env() -> Env {
    let dir = TempDir::new().expect("storage temp dir");
    let lib = TempDir::new().expect("lib temp dir");
    let web_auth_dto = WebAuthConfigDto {
        enabled: true,
        issuer: "test".to_string(),
        secret: "test-secret".to_string(),
        ..Default::default()
    };
    let web_ui_dto =
        WebUiConfigDto { enabled: true, auth: Some(web_auth_dto.clone()), user_ui_enabled: true, ..Default::default() };
    let lib_path = lib.path().to_string_lossy().into_owned();
    let mut config = Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        web_ui: Some((&web_ui_dto).into()),
        library: Some(LibraryConfig {
            enabled: true,
            scan_directories: vec![LibraryScanDirectory {
                enabled: true,
                path: lib_path.clone(),
                content_type: LibraryContentType::Music,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: LibraryMetadataConfig {
                read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                    kodi: false,
                    jellyfin: false,
                    plex: false,
                },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        }),
        ..Default::default()
    };
    config.backup_dir = Some(dir.path().join("backup").to_string_lossy().into_owned());
    let state = create_test_app_state(config);
    // The admin-reader JWT below names a configured web user,
    // like a real deployment: admin media tokens redeem only
    // while that account keeps its permission.
    {
        let mut loaded = (*state.app_config.config.load_full()).clone();
        if let Some(auth) = loaded.web_ui.as_mut().and_then(|ui| ui.auth.as_mut()) {
            auth.t_users = Some(vec![crate::model::WebUiUser {
                username: "admin-reader".to_string(),
                password_hash: "reader-secret".to_string(),
                groups: vec!["admin".to_string()],
            }]);
        }
        state.app_config.config.store(Arc::new(loaded));
    }
    state.app_config.sources.store(Arc::new(SourcesConfig {
        inputs: vec![
            Arc::new(ConfigInput {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                ..ConfigInput::default()
            }),
            Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig {
                    stations: vec![
                        tuliprox_core::model::RadioStation { name: Arc::from("Jazz"), ..Default::default() },
                        tuliprox_core::model::RadioStation { name: Arc::from("Blues"), ..Default::default() },
                    ],
                }),
                ..ConfigInput::default()
            }),
        ],
        sources: vec![ConfigSource {
            inputs: vec![Arc::from("musicin"), Arc::from("test-radio")],
            targets: vec![
                make_target(1, "main"),
                make_target(2, "other"),
                make_target(3, "empty"),
                make_music_only_target(4, "musiconly"),
                make_plain_target(5, "plain"),
            ],
        }],
        ..Default::default()
    }));
    let dto = ApiProxyConfigDto {
        user: vec![
            TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    music_user("alice", true, Some("alice-id")),
                    music_user("carol", false, Some("carol-id")),
                    music_user("eve", true, None),
                ],
            },
            TargetUserDto {
                target: "other".to_string(),
                credentials: vec![music_user("mallory", true, Some("mallory-id"))],
            },
            TargetUserDto { target: "empty".to_string(), credentials: vec![music_user("nora", true, Some("nora-id"))] },
        ],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("alice-id")),
        ("carol", Some("carol-id")),
        ("mallory", Some("mallory-id")),
        ("nora", Some("nora-id")),
    ]);

    let (index, entries) = build_test_index(lib.path());
    store_test_entries(&state, &entries);
    let ids = ids_of(&index);
    let generation = state.music_index.begin_rebuild();
    assert!(state.music_index.publish(generation, index.clone()), "index publishes");
    write_catalog(
        &state,
        "main",
        &[ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()],
    );
    write_catalog(&state, "other", std::slice::from_ref(&ids.other));
    write_catalog(
        &state,
        "musiconly",
        &[ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()],
    );

    let lrc_dir = lib.path().join("Alpha Artist").join("Abbey");
    std::fs::create_dir_all(&lrc_dir).expect("album dir");
    std::fs::write(lrc_dir.join("01 - Abbey One.lrc"), "[offset:100]\n[00:01.00]first\n[00:02.00]second\n")
        .expect("lrc write");

    let now = now_ms();
    let seed_ids = (&ids.abbey_one, &ids.abbey_two, &ids.alpha, &ids.zulu, &ids.middle, &ids.other);
    let (abbey_one, abbey_two, alpha, zulu, middle, other) = (
        seed_ids.0.clone(),
        seed_ids.1.clone(),
        seed_ids.2.clone(),
        seed_ids.3.clone(),
        seed_ids.4.clone(),
        seed_ids.5.clone(),
    );
    let (abbey_one_kept, other_kept) = (abbey_one.clone(), other.clone());
    state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.set_play(abbey_one.clone(), PlayStat { count: 5, last_ms: now - 70 * DAY });
            data.set_play(alpha.clone(), PlayStat { count: 4, last_ms: now - 61 * DAY });
            data.set_play(zulu.clone(), PlayStat { count: 2, last_ms: now - DAY });
            data.set_play(middle.clone(), PlayStat { count: 4, last_ms: now - 10 * DAY });
            data.set_starred(abbey_one.clone(), now - 90 * DAY);
            data.set_starred(abbey_two.clone(), now - 90 * DAY);
            data.set_starred(middle.clone(), now - 90 * DAY);
            data.set_rating(zulu.clone(), 5);
            for _ in 0..3 {
                data.record_recent_play(&abbey_one, now - 28 * DAY);
            }
            data.record_recent_play(&alpha, now - 14 * DAY);
            data.record_recent_play(&middle, now - 10 * DAY);
            data.record_recent_play(&other, now - DAY);
            for _ in 0..2 {
                data.record_recent_play(&zulu, now - 60_000);
            }
            data.record_recent_play(&abbey_two, now - 30_000);
            data.upsert_playlist(PlaylistData {
                id: "pl-mine".to_string(),
                name: "Mine".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: vec![abbey_one.clone(), other.clone(), zulu.clone()],
                source_url: None,
                order: 0,
                revision: 0,
            });
            data.upsert_playlist(PlaylistData {
                id: "pl-alice-public".to_string(),
                name: "Alice Public".to_string(),
                comment: Some("shared".to_string()),
                public: true,
                created_ms: 3_000,
                changed_ms: 4_000,
                entries: vec![alpha.clone()],
                source_url: None,
                order: 1,
                revision: 0,
            });
            data.next_playlist_order = 2;
            Ok(())
        })
        .await
        .expect("alice state seeds");
    state
        .subsonic_users
        .update("music:mallory-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-public".to_string(),
                name: "Mallory Public".to_string(),
                comment: None,
                public: true,
                created_ms: 5_000,
                changed_ms: 6_000,
                entries: vec![other_kept.clone(), abbey_one_kept],
                source_url: None,
                order: 0,
                revision: 0,
            });
            data.upsert_playlist(PlaylistData {
                id: "pl-private".to_string(),
                name: "Mallory Private".to_string(),
                comment: None,
                public: false,
                created_ms: 7_000,
                changed_ms: 8_000,
                entries: vec![other_kept],
                source_url: None,
                order: 1,
                revision: 0,
            });
            data.next_playlist_order = 2;
            Ok(())
        })
        .await
        .expect("mallory state seeds");

    let web_auth =
        state.app_config.config.load().web_ui.as_ref().expect("web ui").auth.as_ref().expect("web auth").clone();
    let token = |username: &str| create_jwt_api_user(&web_auth, username, UserId::api(username)).expect("jwt");
    Env {
        _dir: dir,
        _lib: lib,
        state,
        index: Arc::new(index),
        ids,
        alice: token("alice"),
        mallory: token("mallory"),
        carol: token("carol"),
        eve: token("eve"),
        nora: token("nora"),
    }
}

pub(super) fn remove_subsonic_outputs(state: &AppState) {
    let mut sources = state.app_config.sources.load_full();
    for source in &mut Arc::make_mut(&mut sources).sources {
        for target in &mut source.targets {
            Arc::make_mut(target)
                .output
                .retain(|output| !matches!(output, tuliprox_core::model::TargetOutput::Subsonic(_)));
        }
    }
    state.app_config.sources.store(sources);
}

pub(super) async fn persist_radio_station(state: &Arc<AppState>, target_name: &str, station_name: &str) {
    use shared::model::{PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType, XtreamCluster};
    let station_id = shared::model::radio_station_id("test-radio", station_name);
    let url: Arc<str> = shared::model::radio_station_url(&station_id).into();
    let mut groups = vec![PlaylistGroup {
        id: 0,
        title: Arc::from("test-radio"),
        channels: vec![PlaylistItem {
            header: PlaylistItemHeader {
                uuid: shared::utils::generate_local_playlist_uuid("test-radio", PlaylistItemType::Live, &url),
                id: station_id.clone().into(),
                name: Arc::from(station_name),
                title: Arc::from(station_name),
                group: Arc::from("test-radio"),
                logo: Arc::from(""),
                input_url: Arc::clone(&url),
                url,
                xtream_cluster: XtreamCluster::Live,
                item_type: PlaylistItemType::Live,
                input_name: Arc::from("test-radio"),
                ..PlaylistItemHeader::default()
            },
        }],
        xtream_cluster: XtreamCluster::Live,
    }];
    let target = make_target(1, target_name);
    tuliprox_repository::persist_playlist(
        &state.app_config,
        &mut groups,
        None,
        &target,
        Some(&state.playlists),
        tuliprox_repository::TargetPlaylistPersistOptions::default(),
    )
    .await
    .expect("radio playlist persists");
}

pub(super) fn admin_router(state: &Arc<AppState>) -> axum::Router {
    axum::Router::new()
        .nest("/api/v1", admin_music_api_register_with_permissions(state))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(state))
}

pub(super) fn admin_token(env: &Env, permission: Permission) -> String {
    let web_auth =
        env.state.app_config.config.load().web_ui.as_ref().expect("web ui").auth.as_ref().expect("web auth").clone();
    let pwd_version = web_auth.pwd_version_for("admin-reader").unwrap_or(0);
    crate::auth::create_jwt_web_user(
        &web_auth,
        "admin-reader",
        permission.into(),
        pwd_version,
        UserId::from("web:reader"),
    )
    .expect("jwt")
}

pub(super) async fn get_admin(
    state: &Arc<AppState>,
    token: Option<&str>,
    uri: &str,
) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = token {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let request = builder.body(Body::empty()).expect("request builds");
    let response = admin_router(state).oneshot(request).await.expect("router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}
