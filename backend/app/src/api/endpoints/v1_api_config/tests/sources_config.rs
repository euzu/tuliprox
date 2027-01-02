use super::super::{
    revision::read_file_revision,
    sources_config::{roll_back_sources_after_update_failure, save_config_sources},
};
use crate::api::config_file::{ConfigFile, CONFIG_SOURCES_SAVE_LOCK};
use axum::{
    http::{HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
};
use shared::{
    model::{ConfigDto, ConfigType, EventMessage, SourcesConfigDto},
    utils::HEADER_IF_MATCH,
};
use std::sync::Arc;

#[tokio::test]
async fn save_config_sources_rebuilds_the_music_index_when_the_sync_changes_roots() {
    use axum::response::IntoResponse;
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let config_file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
        name: name.to_string(),
        content_type: LibraryContentType::Music,
        ..LibraryScanDirectoryDto::default()
    };
    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory("music"), directory("jazz")],
        ..LibraryConfigDto::default()
    });
    let config = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    // The persisted config knows only the jazz directory (hot reload off).
    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("jazz")],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    let initial_sources = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("input1"),
            input_type: InputType::Library,
            ..ConfigInputDto::default()
        }],
        sources: vec![shared::model::ConfigSourceDto {
            inputs: vec![Arc::from("input1")],
            targets: vec![shared::model::ConfigTargetDto {
                id: 1,
                name: "target_1".to_string(),
                output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                ..Default::default()
            }],
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
    ConfigFile::load_sources(&app).await.unwrap();

    let built_before = app.music_index.built_at_ms();
    let mut updated_sources = initial_sources;
    updated_sources.inputs[0].directories = vec!["jazz".to_string()];
    let rev = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
    let response =
        save_config_sources(axum::extract::State(Arc::clone(&app)), headers, axum::Json(updated_sources)).await;
    assert_eq!(response.into_response().status(), StatusCode::OK, "selecting the persisted directory passes");

    let live = app.app_config.config.load();
    let live_names: Vec<&str> = live
        .library
        .as_ref()
        .map_or_else(Vec::new, |library| library.scan_directories.iter().map(|dir| dir.name.as_str()).collect());
    assert_eq!(live_names, vec!["jazz"], "the sync publishes only the persisted roots");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if app.music_index.built_at_ms() != built_before {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the music index rebuild runs after the sync");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn save_config_sources_restores_live_scan_roots_when_the_reload_fails() {
    use axum::response::IntoResponse;
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(media.join("music")).await.unwrap();
    tokio::fs::create_dir_all(media.join("jazz")).await.unwrap();
    let config_file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    // Each directory name owns its own path, so a track under
    // jazz is visible only while the jazz root is live.
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.join(name).to_string_lossy().into_owned(),
        name: name.to_string(),
        content_type: LibraryContentType::Music,
        ..LibraryScanDirectoryDto::default()
    };
    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory("music")],
        ..LibraryConfigDto::default()
    });
    let config = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        storage_dir: temp.path().to_string_lossy().into_owned(),
        subsonic: Some(crate::model::SubsonicConfig { enabled: true, ..Default::default() }),
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    // One catalog track, reachable only under the jazz root.
    let jazz_track_path = media.join("jazz").join("Artist").join("Album").join("01 - Song.mp3");
    let jazz_track_id = crate::library::track_id(&jazz_track_path.to_string_lossy()).to_string();
    {
        let storage_path = crate::library::resolve_metadata_storage_path(None, temp.path().to_str().unwrap());
        let storage = crate::library::MetadataStorage::new(storage_path);
        storage.initialize().await.unwrap();
        let entry = crate::library::MetadataCacheEntry::new(
            jazz_track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.unwrap();
    }

    // The persisted config knows only the jazz directory (hot reload off).
    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("jazz")],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    let initial_sources = SourcesConfigDto {
        inputs: vec![
            ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                ..ConfigInputDto::default()
            },
            ConfigInputDto { name: Arc::from("input1"), input_type: InputType::Library, ..ConfigInputDto::default() },
        ],
        sources: vec![shared::model::ConfigSourceDto {
            inputs: vec![Arc::from("musicin"), Arc::from("input1")],
            targets: vec![
                shared::model::ConfigTargetDto {
                    id: 1,
                    name: "target_1".to_string(),
                    output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                    ..Default::default()
                },
                shared::model::ConfigTargetDto {
                    id: 2,
                    name: "musictarget".to_string(),
                    output: vec![shared::model::TargetOutputDto::Subsonic(
                        shared::model::SubsonicTargetOutputDto::default(),
                    )],
                    ..Default::default()
                },
            ],
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
    ConfigFile::load_sources(&app).await.unwrap();
    let original_sources = tokio::fs::read(&sources_file).await.unwrap();

    // A regular file at the bouquet dir makes the bouquet
    // mutation fail after the reload, when the save removes
    // target_1 (the music target stays, so the index gate is open).
    let bouquet_dir = temp.path().join("bouquets");
    tokio::fs::write(&bouquet_dir, b"blocked").await.unwrap();

    let live_names = |app: &Arc<crate::api::model::AppState>| -> Vec<String> {
        let live = app.app_config.config.load();
        live.library
            .as_ref()
            .map_or_else(Vec::new, |library| library.scan_directories.iter().map(|dir| dir.name.clone()).collect())
    };
    let mut updated_sources = initial_sources;
    updated_sources.inputs[0].directories = vec!["jazz".to_string()];
    updated_sources.sources = vec![shared::model::ConfigSourceDto {
        inputs: vec![Arc::from("musicin")],
        targets: vec![shared::model::ConfigTargetDto {
            id: 2,
            name: "musictarget".to_string(),
            output: vec![shared::model::TargetOutputDto::Subsonic(shared::model::SubsonicTargetOutputDto::default())],
            ..Default::default()
        }],
    }];
    let save = |app: Arc<crate::api::model::AppState>, sources_file: std::path::PathBuf, payload: SourcesConfigDto| async move {
        let rev = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
        save_config_sources(axum::extract::State(app), headers, axum::Json(payload)).await.into_response()
    };
    let built_before = app.music_index.built_at_ms();
    let response = save(Arc::clone(&app), sources_file.clone(), updated_sources.clone()).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "a failing reload rejects the save");
    assert_eq!(
        tokio::fs::read(&sources_file).await.unwrap(),
        original_sources,
        "the rollback restores the sources file"
    );
    assert_eq!(live_names(&app), vec!["music".to_string()], "the rollback restores the previous live scan roots");

    // The failed reload may publish an index over the jazz root
    // before the rollback build runs over the restored music root,
    // so wait for a new index without the jazz track.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if app.music_index.built_at_ms() != built_before && app.music_index.load().track(&jazz_track_id).is_none() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the rollback rebuild runs");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let rollback_built_at = app.music_index.built_at_ms();
    assert_ne!(rollback_built_at, built_before, "the rollback build published");
    assert_eq!(app.music_index.load().track_count(), 0, "the rollback index holds no jazz track");
    assert!(
        app.music_index.load().track(&jazz_track_id).is_none(),
        "the jazz track is invisible under the restored roots"
    );

    // With the bouquet dir readable again, the retry syncs the
    // roots anew and must publish an index that actually
    // contains the jazz track, the retry-only root's track.
    tokio::fs::remove_file(&bouquet_dir).await.unwrap();
    tokio::fs::create_dir_all(&bouquet_dir).await.unwrap();
    let response = save(app.clone(), sources_file.clone(), updated_sources).await;
    assert_eq!(response.status(), StatusCode::OK, "the retry succeeds: {response:?}");
    assert_eq!(live_names(&app), vec!["jazz".to_string()], "the retry publishes the persisted roots");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let index = app.music_index.load();
        if app.music_index.built_at_ms() != rollback_built_at && index.track(&jazz_track_id).is_some() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the retry rebuild publishes the jazz track");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let index = app.music_index.load();
    assert_eq!(index.track_count(), 1, "the retry index holds exactly the jazz track");
    let track = index.track(&jazz_track_id).expect("the jazz track is visible after the retry");
    assert_eq!(track.title.as_ref(), "Song");
    assert_eq!(track.path.as_ref(), jazz_track_path.to_str().expect("utf8 track path"));
}

#[tokio::test]
async fn config_reload_waits_for_the_sources_save_lock() {
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    let storage_a = temp.path().join("storage-a");
    let storage_b = temp.path().join("storage-b");
    let mut dto = ConfigDto {
        storage_dir: Some(storage_a.to_string_lossy().into_owned()),
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
    let app = crate::api::model::create_test_app_state(crate::model::Config::default());
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.sources_file_path = temp.path().join("source.yml").to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    ConfigFile::Config.reload(&config_file, &app).await.unwrap();
    assert_eq!(app.app_config.config.load().storage_dir, storage_a.to_string_lossy().into_owned());

    dto.storage_dir = Some(storage_b.to_string_lossy().into_owned());
    tokio::fs::write(&config_file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
    let save_lock = app.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let reload_app = Arc::clone(&app);
    let reload_path = config_file.clone();
    let mut reload = tokio::spawn(async move { ConfigFile::Config.reload(&reload_path, &reload_app).await });
    let finished_while_locked = tokio::time::timeout(std::time::Duration::from_secs(2), &mut reload).await.is_ok();
    assert!(!finished_while_locked, "the config reload must wait for the sources save lock");
    assert_eq!(
        app.app_config.config.load().storage_dir,
        storage_a.to_string_lossy().into_owned(),
        "no newer publication lands while the save lock is held"
    );
    drop(save_lock);
    reload.await.unwrap().unwrap();
    assert_eq!(app.app_config.config.load().storage_dir, storage_b.to_string_lossy().into_owned());
    app.cancel_tokens.load().file_watch.cancel();
}

#[tokio::test]
async fn rollback_restores_live_roots_and_rebuilds_when_disk_restore_fails() {
    use shared::model::{LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
        name: name.to_string(),
        content_type: LibraryContentType::Music,
        ..LibraryScanDirectoryDto::default()
    };
    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory("jazz")],
        ..LibraryConfigDto::default()
    });
    let config = crate::model::Config {
        storage_dir: temp.path().to_string_lossy().into_owned(),
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let previous_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory("music"), directory("jazz")],
        ..LibraryConfigDto::default()
    });
    let previous = previous_library.scan_directories.clone();

    // A regular file as the parent makes the disk restore fail.
    let blocked_parent = temp.path().join("blocked-file");
    tokio::fs::write(&blocked_parent, b"not a directory").await.unwrap();
    let sources_path = blocked_parent.join("source.yml");

    let built_before = app.music_index.built_at_ms();
    let update_err = shared::error::TuliproxError::Config("save failed".to_string());
    let response = roll_back_sources_after_update_failure(
        &app,
        &sources_path,
        Some(b"new source content\n"),
        None,
        Some(previous),
        &update_err,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let live = app.app_config.config.load();
    let live_names: Vec<&str> = live
        .library
        .as_ref()
        .map_or_else(Vec::new, |library| library.scan_directories.iter().map(|dir| dir.name.as_str()).collect());
    assert_eq!(live_names, vec!["music", "jazz"], "the live roots are restored before the failing disk rollback step");
    drop(live);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if app.music_index.built_at_ms() != built_before {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the rollback queues a music index rebuild");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn save_config_sources_uses_names_and_does_not_deadlock_on_mutation_lock() {
    use crate::api::model::create_test_app_state;
    use std::time::Duration;
    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    let config_path = temp_dir.path().to_string_lossy().to_string();
    let sources_file = temp_dir.path().join("source.yml");
    let curation: shared::model::CurationConfigDto = serde_json::from_value(serde_json::json!({"enabled": false, "catalog_selection": "curated", "tmdb": {"api": {"access_token": "discovery-test-token"}, "trending": [{"kind": "movie", "time_window": "week", "limit": 37, "create_xtream_category": false}]}})).unwrap();
    let initial_sources = SourcesConfigDto {
        inputs: vec![shared::model::ConfigInputDto {
            name: "input1".into(),
            url: "http://example.com/playlist.m3u".to_string(),
            ..Default::default()
        }],
        sources: vec![shared::model::ConfigSourceDto {
            inputs: vec!["input1".into()],
            targets: vec![shared::model::ConfigTargetDto {
                id: 1,
                name: "target_1".to_string(),
                curation: Some(curation.clone()),
                output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                ..Default::default()
            }],
        }],
        ..Default::default()
    };
    let yaml = serde_saphyr::to_string(&initial_sources).unwrap();
    tokio::fs::write(&sources_file, &yaml).await.unwrap();

    let test_config = crate::model::Config {
        backup_dir: Some(temp_dir.path().join("backup").to_string_lossy().to_string()),
        ..crate::model::Config::default()
    };
    let app_state = create_test_app_state(test_config);
    let mut paths = (*app_state.app_config.paths.load_full()).clone();
    paths.home_path.clone_from(&config_path);
    paths.config_path.clone_from(&config_path);
    paths.storage_path = config_path;
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    app_state.app_config.paths.store(Arc::new(paths));
    ConfigFile::load_sources(&app_state).await.unwrap();

    tuliprox_repository::save_target_bouquet(
        &app_state.app_config,
        "target_1",
        shared::model::TargetBouquetDto::new(
            shared::model::TargetBouquetMode::Whitelist,
            shared::model::PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), vod: None, series: None },
        ),
    )
    .await
    .unwrap();

    let mut updated_sources = initial_sources;
    updated_sources.sources[0].targets[0].name = "target_renamed".to_string();

    let mut events = app_state.event_manager.get_event_channel();
    let previous_scope = app_state.app_config.sources.load().playlist_update_scope().revision();
    let rev = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());

    let save_future = save_config_sources(
        axum::extract::State(Arc::clone(&app_state)),
        headers.clone(),
        axum::Json(updated_sources.clone()),
    );
    let response =
        tokio::time::timeout(Duration::from_secs(5), save_future).await.expect("save_config_sources must not deadlock");

    assert_eq!(response.into_response().status(), StatusCode::OK);
    let source_change = |event| matches!(event, EventMessage::ConfigChange(ConfigType::Sources));
    assert_eq!(std::iter::from_fn(|| events.try_recv().ok()).filter(|event| source_change(event.clone())).count(), 1,);
    let mut stale_scope = HeaderMap::new();
    stale_scope.insert(HEADER_IF_MATCH, HeaderValue::from_str(&previous_scope).unwrap());
    assert_eq!(app_state.playlist_sources_for_request(&stale_scope).err(), Some(StatusCode::PRECONDITION_FAILED),);
    let rejected =
        save_config_sources(axum::extract::State(Arc::clone(&app_state)), headers, axum::Json(updated_sources)).await;
    assert_eq!(rejected.into_response().status(), StatusCode::CONFLICT);
    assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(source_change));
    assert!(!tuliprox_repository::target_bouquet_exists(temp_dir.path(), "target_1").await);
    assert!(!tuliprox_repository::target_bouquet_exists(temp_dir.path(), "target_renamed").await);
    let runtime_sources = app_state.app_config.sources.load();
    assert_eq!(runtime_sources.sources[0].targets[0].name, "target_renamed");
    assert_eq!(
        shared::model::CurationConfigDto::from(runtime_sources.sources[0].targets[0].curation.as_ref().unwrap()),
        curation
    );
    let saved: SourcesConfigDto =
        serde_saphyr::from_str(&tokio::fs::read_to_string(&sources_file).await.unwrap()).unwrap();
    assert_eq!(saved.sources[0].targets[0].curation.as_ref(), Some(&curation));
}
