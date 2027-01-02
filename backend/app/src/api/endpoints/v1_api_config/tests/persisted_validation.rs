use super::super::{
    main_config::save_config_main,
    persisted_validation::{
        persisted_library_scan_directories, persisted_source_inputs, validate_library_input_directories,
        validate_sources_against_persisted_config,
    },
    revision::read_file_revision,
    sources_config::save_config_sources,
};
use crate::api::config_file::ConfigFile;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use shared::{model::ConfigDto, utils::HEADER_IF_MATCH};
use std::sync::Arc;

#[tokio::test]
async fn save_config_main_rejects_renaming_a_selected_library_directory() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
    use tower::ServiceExt;

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let file = temp.path().join("config.yml");
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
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
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let music_input = Arc::new(crate::model::ConfigInput {
        name: Arc::from("musicin"),
        input_type: InputType::MusicLibrary,
        directories: vec![Arc::from("music")],
        radio: None,
        ..crate::model::ConfigInput::default()
    });
    app.app_config
        .set_sources(crate::model::SourcesConfig { inputs: vec![music_input], ..Default::default() })
        .expect("live input selects the live directory name");
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    let dto = |name: &str| {
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18943;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        dto.library = Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory(name)],
            ..LibraryConfigDto::default()
        });
        dto
    };
    tokio::fs::write(&file, serde_saphyr::to_string(&dto("jazz")).unwrap()).await.unwrap();
    let before = tokio::fs::read(&file).await.unwrap();
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    let post = |body: serde_json::Value| {
        let router = router.clone();
        let file = file.clone();
        async move {
            let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/config/main")
                        .header("content-type", "application/json")
                        .header(HEADER_IF_MATCH, revision)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };

    // Renaming the directory the input selects must be rejected
    // before anything is written: the next config load would fail.
    let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("Input 'musicin'"), "{text}");
    assert!(text.contains("unknown library directory 'music'"), "{text}");
    assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "a rejected rename writes nothing");

    // Keeping the selected name saves fine.
    let response = post(serde_json::to_value(dto("music")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let stored = tokio::fs::read_to_string(&file).await.unwrap();
    assert!(stored.contains("music"), "{stored}");
}

#[tokio::test]
async fn save_config_main_checks_the_persisted_sources_not_the_live_snapshot() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };
    use tower::ServiceExt;

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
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
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    // The live snapshot selects no directory, but the persisted
    // sources file does. A main save that renames the directory
    // must be judged against the file on disk, or the next load
    // of the pair fails.
    assert!(app.app_config.sources.load().inputs.is_empty());
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    let persisted_sources = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec!["music".to_string()],
            radio: None,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&persisted_sources).unwrap()).await.unwrap();

    let dto = |name: &str| {
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18944;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        dto.library = Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory(name)],
            ..LibraryConfigDto::default()
        });
        dto
    };
    tokio::fs::write(&file, serde_saphyr::to_string(&dto("music")).unwrap()).await.unwrap();
    let before = tokio::fs::read(&file).await.unwrap();
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    let post = |body: serde_json::Value| {
        let router = router.clone();
        let file = file.clone();
        async move {
            let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/config/main")
                        .header("content-type", "application/json")
                        .header(HEADER_IF_MATCH, revision)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };

    let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "renaming a persisted-selected directory is rejected");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("Input 'musicin'"), "{text}");
    assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "a rejected rename writes nothing");

    let response = post(serde_json::to_value(dto("music")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn save_config_main_ignores_external_template_use_in_persisted_sources() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
    use tower::ServiceExt;

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    let template_file = temp.path().join("template.yml");
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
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
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    paths.template_file_path = Some(template_file.to_string_lossy().into_owned());
    app.app_config.paths.store(Arc::new(paths));

    // The persisted target filter uses a template that only the
    // external template file defines. Preparing the persisted
    // sources without that file rejects it, but the main save only
    // needs the inputs and their directory selections.
    tokio::fs::write(&template_file, "templates:\n  - name: EXTONLY\n    value: 'Name ~ \"x\"'\n").await.unwrap();
    tokio::fs::write(
            &sources_file,
            "inputs:\n  - name: musicin\n    type: music_library\n    directories: [music]\nsources:\n  - inputs: [musicin]\n    targets:\n      - name: music-target\n        filter: \"!EXTONLY!\"\n        output:\n          - type: m3u\n",
        )
        .await
        .unwrap();

    let dto = |name: &str| {
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18944;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        dto.library = Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory(name)],
            ..LibraryConfigDto::default()
        });
        dto
    };
    tokio::fs::write(&file, serde_saphyr::to_string(&dto("music")).unwrap()).await.unwrap();
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    let post = |body: serde_json::Value| {
        let router = router.clone();
        let file = file.clone();
        async move {
            let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/config/main")
                        .header("content-type", "application/json")
                        .header(HEADER_IF_MATCH, revision)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };

    let response = post(serde_json::to_value(dto("music")).unwrap()).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a main save is not rejected by template use in the persisted sources"
    );

    // The directory check still runs on the parsed inputs:
    // renaming the selected directory stays rejected.
    let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "renaming the selected directory is rejected");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("unknown library directory 'music'"), "{text}");
}

#[cfg(unix)]
#[tokio::test]
async fn persisted_counterparts_reject_when_the_parent_dir_is_untraversable() {
    use shared::model::{LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let sealed = temp.path().join("sealed");
    tokio::fs::create_dir_all(&sealed).await.unwrap();
    tokio::fs::write(sealed.join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
    let directory = LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
        name: "live".to_string(),
        content_type: LibraryContentType::Music,
        ..LibraryScanDirectoryDto::default()
    };
    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory.clone()],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(sealed.join("config.yml"), serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory],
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
    paths.config_file_path = sealed.join("config.yml").to_string_lossy().into_owned();
    paths.sources_file_path = sealed.join("source.yml").to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).expect("seal the parent dir");
    if std::fs::read(sealed.join("source.yml")).is_ok() {
        // Permitted to read anyway (for example as root): nothing to prove.
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).expect("restore access");
        return;
    }

    let err = persisted_source_inputs(&app)
        .await
        .expect_err("an untraversable sources parent rejects instead of using the live snapshot");
    assert!(err.to_string().contains("Failed to read"), "{err}");
    let err = persisted_library_scan_directories(&app)
        .await
        .expect_err("an untraversable config parent rejects instead of using the live snapshot");
    assert!(err.to_string().contains("Failed to read"), "{err}");

    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).expect("restore access");

    // A confirmed missing counterpart still falls back to the
    // live snapshot in both directions.
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.config_file_path = temp.path().join("missing-config.yml").to_string_lossy().into_owned();
    paths.sources_file_path = temp.path().join("missing-source.yml").to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    let inputs = persisted_source_inputs(&app).await.expect("a missing sources file falls back");
    assert_eq!(inputs.len(), 0, "the live snapshot has no inputs in this fixture");
    let dirs = persisted_library_scan_directories(&app).await.expect("a missing config file falls back");
    let names: Vec<&str> = dirs.iter().map(|dir| dir.name.as_str()).collect();
    assert_eq!(names, vec!["live"], "the fallback returns the live scan directories");
}

#[tokio::test]
async fn persisted_library_scan_directories_prepares_relative_roots_against_storage_dir() {
    use shared::model::{ConfigDto, LibraryConfigDto, LibraryScanDirectoryDto};

    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let media = storage.join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let expected = std::fs::canonicalize(&media).unwrap().to_string_lossy().into_owned();

    let persisted_dto = ConfigDto {
        storage_dir: Some(storage.to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: "media".to_string(),
                name: "music".to_string(),
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    let config_file = temp.path().join("config.yml");
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    let config = crate::model::Config {
        storage_dir: storage.to_string_lossy().into_owned(),
        library: Some(crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: expected.clone(),
                name: "music".to_string(),
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        })),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    let dirs = persisted_library_scan_directories(&app).await.expect("persisted dirs load");
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].path, expected, "a relative persisted root resolves under the persisted storage dir");
    assert_eq!(dirs[0].name, "music");
}

#[tokio::test]
async fn persisted_library_scan_directories_resolves_against_persisted_storage_dir() {
    use shared::model::{ConfigDto, LibraryConfigDto, LibraryScanDirectoryDto};

    let temp = tempfile::tempdir().unwrap();
    let new_storage = temp.path().join("new-storage");
    let media = new_storage.join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let expected = std::fs::canonicalize(&media).unwrap().to_string_lossy().into_owned();

    let persisted_dto = ConfigDto {
        storage_dir: Some(new_storage.to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: "media".to_string(),
                name: "music".to_string(),
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    let config_file = temp.path().join("config.yml");
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    // The live storage dir still points at the old location,
    // where no media directory exists.
    let config = crate::model::Config {
        storage_dir: temp.path().join("old-storage").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    let dirs = persisted_library_scan_directories(&app).await.expect("persisted dirs load");
    assert_eq!(dirs.len(), 1);
    assert_eq!(dirs[0].path, expected, "a relative persisted root resolves under the persisted storage dir");
    assert_eq!(dirs[0].name, "music");
}

#[tokio::test]
async fn save_config_sources_checks_the_persisted_config_not_the_live_snapshot() {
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

    // The persisted config knows only the jazz directory, while
    // the live snapshot still knows music too (hot reload off).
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
    let before = tokio::fs::read(&sources_file).await.unwrap();

    let mut updated_sources = initial_sources;
    updated_sources.inputs[0].directories = vec!["music".to_string()];
    let rev = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
    let response =
        save_config_sources(axum::extract::State(Arc::clone(&app)), headers, axum::Json(updated_sources)).await;
    assert_eq!(
        response.into_response().status(),
        StatusCode::BAD_REQUEST,
        "selecting a directory the persisted config does not have is rejected"
    );
    assert_eq!(tokio::fs::read(&sources_file).await.unwrap(), before, "a rejected sources save writes nothing");
}

#[tokio::test]
async fn save_config_sources_succeeds_when_the_persisted_config_adds_a_directory() {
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
    // The live snapshot lags the persisted config (hot reload
    // off): live knows only music, the file also knows jazz.
    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory("music")],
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

    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music"), directory("jazz")],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    let initial_sources = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
    ConfigFile::load_sources(&app).await.unwrap();

    let mut updated_sources = initial_sources;
    updated_sources.inputs[0].directories = vec!["jazz".to_string()];
    let rev = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
    let response =
        save_config_sources(axum::extract::State(Arc::clone(&app)), headers, axum::Json(updated_sources)).await;
    let status = response.into_response().status();
    let saved = tokio::fs::read_to_string(&sources_file).await.unwrap();
    assert_eq!(status, StatusCode::OK, "a directory from the persisted config saves: {saved}");
    assert!(saved.contains("jazz"), "the saved sources keep the new input: {saved}");
    let live_inputs = app.app_config.sources.load();
    assert_eq!(live_inputs.inputs.len(), 1);
    let live_directories: Vec<&str> = live_inputs.inputs[0].directories.iter().map(AsRef::as_ref).collect();
    assert_eq!(live_directories, vec!["jazz"], "the new sources go live instead of rolling back");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn save_config_main_resolves_env_in_persisted_sources_and_rejects_an_unreadable_one() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };
    use tower::ServiceExt;

    std::env::set_var("TULIPROX_TEST_CR6_MAIN_DIR", "music");
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    let directory = |name: &str| LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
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
        library: Some(live_library),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    // The persisted selection names the directory through an env
    // placeholder; only the env-resolved read can match it.
    let persisted_sources = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec!["${env:TULIPROX_TEST_CR6_MAIN_DIR}".to_string()],
            radio: None,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&persisted_sources).unwrap()).await.unwrap();

    let dto = |name: &str| {
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18945;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        dto.library = Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory(name)],
            ..LibraryConfigDto::default()
        });
        dto
    };
    tokio::fs::write(&file, serde_saphyr::to_string(&dto("music")).unwrap()).await.unwrap();
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    let post = |body: serde_json::Value| {
        let router = router.clone();
        let file = file.clone();
        async move {
            let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
            router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/config/main")
                        .header("content-type", "application/json")
                        .header(HEADER_IF_MATCH, revision)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };

    let response = post(serde_json::to_value(dto("music")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::OK, "the env-resolved selection matches the kept directory name");

    let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "renaming the resolved directory is rejected");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("unknown library directory 'music'"), "{text}");

    // An unreadable counterpart rejects the save instead of
    // falling back to the live snapshot, and writes nothing.
    tokio::fs::write(&sources_file, "inputs: [unclosed\n").await.unwrap();
    let before = tokio::fs::read(&file).await.unwrap();
    let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "an unreadable sources file rejects the main save");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("Failed to read"), "{text}");
    assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "a rejected save writes nothing");

    // A confirmed missing counterpart still falls back to the
    // live snapshot (which selects no directory here).
    tokio::fs::remove_file(&sources_file).await.unwrap();
    let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
    assert_eq!(response.status(), StatusCode::OK, "a missing sources file keeps the live fallback");
    std::env::remove_var("TULIPROX_TEST_CR6_MAIN_DIR");
}

#[tokio::test]
async fn save_config_sources_resolves_env_in_persisted_config_and_rejects_an_unreadable_one() {
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };

    std::env::set_var("TULIPROX_TEST_CR6_SOURCES_DIR", "jazz");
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

    // The persisted directory name rides on an env placeholder.
    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("${env:TULIPROX_TEST_CR6_SOURCES_DIR}")],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    let sources_with = |selection: &str| SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec![selection.to_string()],
            radio: None,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    validate_sources_against_persisted_config(&app, &sources_with("jazz"))
        .await
        .expect("the env-resolved directory name matches the selection");
    let err = validate_sources_against_persisted_config(&app, &sources_with("music"))
        .await
        .expect_err("the persisted config knows only the resolved jazz directory");
    assert!(err.to_string().contains("unknown library directory 'music'"), "{err}");

    tokio::fs::write(&config_file, "library: [unclosed\n").await.unwrap();
    let err = validate_sources_against_persisted_config(&app, &sources_with("jazz"))
        .await
        .expect_err("an unreadable config counterpart rejects instead of using the live snapshot");
    assert!(err.to_string().contains("Failed to read"), "{err}");

    tokio::fs::remove_file(&config_file).await.unwrap();
    validate_sources_against_persisted_config(&app, &sources_with("jazz"))
        .await
        .expect("a missing config file keeps the live fallback");
    std::env::remove_var("TULIPROX_TEST_CR6_SOURCES_DIR");
    let _ = sources_file;
}

#[tokio::test]
async fn save_config_sources_resolves_env_in_incoming_selection() {
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };

    std::env::set_var("TULIPROX_TEST_CR9_DIR", "jazz");
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let config_file = temp.path().join("config.yml");
    let directory = LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
        name: "jazz".to_string(),
        content_type: LibraryContentType::Music,
        ..LibraryScanDirectoryDto::default()
    };
    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory.clone()],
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
    app.app_config.paths.store(Arc::new(paths));

    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    // The incoming selection carries an env placeholder, as a
    // hand-written source.yml can. Validation resolves it in the
    // copy it checks; the saved dto keeps the placeholder.
    let sources = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec![" ${env:TULIPROX_TEST_CR9_DIR} ".to_string()],
            radio: None,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    validate_sources_against_persisted_config(&app, &sources)
        .await
        .expect("the resolved selection matches the configured directory");
    assert_eq!(sources.inputs[0].directories, vec![" ${env:TULIPROX_TEST_CR9_DIR} ".to_string()]);

    std::env::set_var("TULIPROX_TEST_CR9_DIR", "other");
    let err = validate_sources_against_persisted_config(&app, &sources)
        .await
        .expect_err("a selection resolving elsewhere stays rejected");
    assert!(err.to_string().contains("unknown library directory 'other'"), "{err}");
    std::env::remove_var("TULIPROX_TEST_CR9_DIR");
}

#[tokio::test]
async fn validate_library_directories_resolves_env_in_the_incoming_config() {
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };

    std::env::set_var("TULIPROX_TEST_NC2_NAME", "music");
    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    std::env::set_var("TULIPROX_TEST_NC2_PATH", media.to_string_lossy().into_owned());
    let sources_file = temp.path().join("source.yml");
    let config = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    let persisted_sources = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec!["music".to_string(), "media".to_string()],
            radio: None,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&persisted_sources).unwrap()).await.unwrap();

    let cfg = ConfigDto {
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: media.to_string_lossy().into_owned(),
                    name: "${env:TULIPROX_TEST_NC2_NAME}".to_string(),
                    content_type: LibraryContentType::Music,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: "${env:TULIPROX_TEST_NC2_PATH}".to_string(),
                    name: String::new(),
                    content_type: LibraryContentType::Music,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    validate_library_input_directories(&app, &cfg)
        .await
        .expect("env references in the incoming directories resolve before validation");
    std::env::remove_var("TULIPROX_TEST_NC2_NAME");
    std::env::remove_var("TULIPROX_TEST_NC2_PATH");
}

#[tokio::test]
async fn persisted_sources_directory_selection_is_trimmed_before_validation() {
    use shared::model::{
        ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
    };

    let temp = tempfile::tempdir().unwrap();
    let media = temp.path().join("media");
    tokio::fs::create_dir_all(&media).await.unwrap();
    let config_file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    let directory = LibraryScanDirectoryDto {
        path: media.to_string_lossy().into_owned(),
        name: "music".to_string(),
        content_type: LibraryContentType::Music,
        ..LibraryScanDirectoryDto::default()
    };
    let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![directory.clone()],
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

    let persisted_dto = ConfigDto {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        library: Some(LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory],
            ..LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

    // The persisted sources file holds an untrimmed selection
    // with an empty entry, as a hand edit can leave it. The
    // parse-only read applies the prepare normalization, so the
    // selection matches the directory name exactly.
    let sources_dto = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec![" music ".to_string(), String::new()],
            radio: None,
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    tokio::fs::write(&sources_file, serde_saphyr::to_string(&sources_dto).unwrap()).await.unwrap();

    let inputs = persisted_source_inputs(&app).await.expect("persisted sources read");
    assert_eq!(inputs.len(), 1);
    let names: Vec<&str> = inputs[0].directories.iter().map(AsRef::as_ref).collect();
    assert_eq!(names, vec!["music"], "the parse-only read trims selections and drops empty entries");

    validate_sources_against_persisted_config(&app, &sources_dto)
        .await
        .expect("an untrimmed incoming selection matches after normalization");
}
