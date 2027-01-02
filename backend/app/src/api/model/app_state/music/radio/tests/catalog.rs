use super::*;
use crate::api::model::app_state::music::radio::catalog::filter_tracks;

fn tagged_catalog_entry(path: String) -> tuliprox_library::library::MetadataCacheEntry {
    use tuliprox_library::library::{MetadataCacheEntry, MusicMetadata};
    MetadataCacheEntry::new(
        path,
        1,
        1,
        MediaMetadata::Music(MusicMetadata {
            title: "Canim".to_string(),
            artist: "Tag Artist".to_string(),
            album_artist: Some("Tag Artist".to_string()),
            album: "Tag Album".to_string(),
            artists: vec!["Tag Artist".to_string()],
            album_artists: vec!["Tag Artist".to_string()],
            title_tagged: true,
            artist_tagged: true,
            album_artist_tagged: true,
            album_tagged: true,
            ..MusicMetadata::default()
        }),
    )
}

#[tokio::test]
async fn catalog_applies_the_stored_folder_resolution_and_tags_win() {
    use std::collections::BTreeMap;
    use tuliprox_library::library::{
        folder_cache_key, DeezerCache, FolderDecision, FolderRole, MetadataCacheEntry, MetadataStorage, MusicMetadata,
        UNKNOWN_ARTIST,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let storage_dir = dir.path().join("storage");
    let lib = dir.path().join("lib");
    let resolved_path = resolve_metadata_storage_path(None, &storage_dir.to_string_lossy());
    let storage = MetadataStorage::new(resolved_path);
    storage.initialize().await.expect("storage init");
    let mut cache = DeezerCache::default();
    cache.folders.insert(
        folder_cache_key(&lib, Path::new("DarioMoreno")),
        FolderDecision {
            role: FolderRole::Artist,
            artist: Some("Dario Moreno".to_string()),
            track_albums: BTreeMap::from([
                ("Away.mp3".to_string(), "First Album".to_string()),
                ("Canim.mp3".to_string(), "Second Album".to_string()),
            ]),
            fingerprint: "fp".to_string(),
            updated_at: 1,
        },
    );
    cache.save(&storage.deezer_dir()).await.expect("cache save");

    let plain = MetadataCacheEntry::new(
        lib.join("DarioMoreno").join("Away.mp3").to_string_lossy().into_owned(),
        1,
        1,
        MediaMetadata::Music(MusicMetadata {
            title: "Away".to_string(),
            artist: UNKNOWN_ARTIST.to_string(),
            album_artist: Some(UNKNOWN_ARTIST.to_string()),
            album: "Dario Moreno".to_string(),
            artists: vec![UNKNOWN_ARTIST.to_string()],
            album_artists: vec![UNKNOWN_ARTIST.to_string()],
            ..MusicMetadata::default()
        }),
    );
    storage.store(&plain).await.expect("store plain");
    let tagged = tagged_catalog_entry(lib.join("DarioMoreno").join("Canim.mp3").to_string_lossy().into_owned());
    storage.store(&tagged).await.expect("store tagged");

    let config = Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
        metadata_update: Some(tuliprox_core::model::MetadataUpdateConfig {
            deezer: tuliprox_core::model::DeezerConfig { enabled: true, ..Default::default() },
            ..Default::default()
        }),
        library: Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: lib.to_string_lossy().into_owned(),
                content_type: LibraryContentType::Music,
                recursive: true,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        }),
        ..Config::default()
    };
    let tracks = load_music_catalog(&config).await;
    assert_eq!(tracks.len(), 2);
    let away = tracks.iter().find(|track| track.title == "Away").expect("away track");
    assert_eq!(away.artist, "Dario Moreno");
    assert_eq!(away.album, "First Album");
    assert_eq!(away.album_artist, "Dario Moreno");
    let canim = tracks.iter().find(|track| track.title == "Canim").expect("canim track");
    assert_eq!(canim.artist, "Tag Artist");
    assert_eq!(canim.album, "Tag Album");
}

#[tokio::test]
async fn station_filter_sees_the_admin_genre_override() {
    use tuliprox_library::library::{
        MetadataCacheEntry, MetadataStorage, MusicMetadata, MusicOverrideStore, TrackMetadataPatch,
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let storage_dir = dir.path().join("storage");
    let lib = dir.path().join("lib");
    let resolved_path = resolve_metadata_storage_path(None, &storage_dir.to_string_lossy());
    let storage = MetadataStorage::new(resolved_path.clone());
    storage.initialize().await.expect("storage init");
    let path = lib.join("Band").join("Song.mp3").to_string_lossy().into_owned();
    let entry = MetadataCacheEntry::new(
        path.clone(),
        1,
        1,
        MediaMetadata::Music(MusicMetadata {
            title: "Song".to_string(),
            artist: "Band".to_string(),
            album: "Album".to_string(),
            genre: Some("Rock".to_string()),
            genres: vec!["Rock".to_string()],
            ..MusicMetadata::default()
        }),
    );
    storage.store(&entry).await.expect("store entry");
    let overrides = MusicOverrideStore::new(resolved_path, Arc::new(tokio::sync::Mutex::new(())));
    let field_edits =
        TrackMetadataPatch { genres: Some(Some(vec!["Jazz".to_string()])), ..TrackMetadataPatch::default() };
    overrides.apply(&path, &field_edits, 1000).await.expect("apply override");

    let config = Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
        library: Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: lib.to_string_lossy().into_owned(),
                content_type: LibraryContentType::Music,
                recursive: true,
                ..Default::default()
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: false,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from(""),
                series_category: Arc::from(""),
                music_category: Arc::from(""),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        }),
        ..Config::default()
    };
    let tracks = load_music_catalog(&config).await;
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].genre, "Jazz");
    let jazz_filter = shared::foundation::get_filter(r#"Genre = "Jazz""#, None).expect("filter parses");
    assert_eq!(filter_tracks(&tracks, Some(&jazz_filter), "Jazz Station").len(), 1);
    let rock_filter = shared::foundation::get_filter(r#"Genre = "Rock""#, None).expect("filter parses");
    assert_eq!(filter_tracks(&tracks, Some(&rock_filter), "Rock Station").len(), 0);
}

#[tokio::test]
async fn stale_catalog_store_is_rejected_after_invalidation() {
    let registry = RadioRegistry::new(4);
    let stale_generation = *registry.catalog_generation.lock().await;
    registry.invalidate_catalog().await;
    let stored = registry.store_catalog_if_current(stale_generation, Arc::new(vec![fake_track()])).await;
    assert!(!stored, "a scan that finished after invalidation must not repopulate the cache");
    assert!(registry.catalog.lock().await.is_none());

    let generation = *registry.catalog_generation.lock().await;
    let stored = registry.store_catalog_if_current(generation, Arc::new(vec![fake_track()])).await;
    assert!(stored);
    assert_eq!(registry.catalog.lock().await.as_ref().unwrap().1.len(), 1);
}

#[tokio::test]
async fn catalog_loads_with_the_currently_stored_config() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let registry = RadioRegistry::new(4);

    let tracks = registry.catalog(&state.app_config).await;
    assert_eq!(tracks.len(), 0, "a disabled library reads as an empty catalog");
    assert!(registry.catalog.lock().await.is_some(), "the empty snapshot is cached");
}

#[tokio::test]
async fn catalog_stays_unstored_after_shutdown() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
    let state = crate::api::model::create_test_app_state(config);
    let registry = RadioRegistry::new(4);
    registry.shutdown().await;

    let generation = *registry.catalog_generation.lock().await;
    assert!(
        !registry.store_catalog_if_current(generation, Arc::new(vec![fake_track()])).await,
        "shutdown is terminal for the store fence"
    );
    let tracks = registry.catalog(&state.app_config).await;
    assert!(tracks.is_empty());
    assert!(registry.catalog.lock().await.is_none(), "no scan repopulates the cache after shutdown");
}

#[tokio::test]
async fn shutdown_clears_the_cached_catalog() {
    let registry = RadioRegistry::new(4);
    registry.seed_catalog_for_test(vec![fake_track()]).await;
    assert!(registry.catalog.lock().await.is_some());
    registry.shutdown().await;
    assert!(registry.catalog.lock().await.is_none(), "shutdown releases the catalog snapshot");
}

#[test]
fn filter_tracks_does_not_intern_catalog_strings() {
    let unique = format!(
        "filter-unique-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos()
    );
    let mut track = fake_track();
    track.candidate_id = format!("{unique}-id");
    track.title = unique.clone();
    track.album = format!("{unique}-album");
    track.album_artist = format!("{unique}-artist");
    track.genre = format!("{unique}-genre");
    let filter = shared::foundation::get_filter(&format!("Genre = \"{unique}-genre\""), None).expect("filter parses");
    let before = shared::utils::interner_len();
    let matched = filter_tracks(&[track], Some(&filter), "Unique Station");
    assert_eq!(matched.len(), 1);
    assert_eq!(shared::utils::interner_len(), before, "filtering must not pin catalog strings in the interner");
}

#[tokio::test]
async fn expired_catalog_snapshot_is_released() {
    let registry = RadioRegistry::new(4);
    *registry.catalog.lock().await =
        Some((tokio::time::Instant::now() - CATALOG_TTL - Duration::from_secs(1), Arc::new(vec![fake_track()])));
    assert!(registry.expire_catalog_if_stale().await, "expired snapshot reports released");
    assert!(registry.catalog.lock().await.is_none(), "expired snapshot leaves the cache");

    registry.seed_catalog_for_test(vec![fake_track()]).await;
    assert!(!registry.expire_catalog_if_stale().await, "fresh snapshot stays cached");
    assert_eq!(registry.catalog.lock().await.as_ref().unwrap().1.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn catalog_snapshot_expires_after_ttl_without_a_new_request() {
    let registry = RadioRegistry::new(4);
    let generation = *registry.catalog_generation.lock().await;
    assert!(registry.store_catalog_if_current(generation, Arc::new(vec![fake_track()])).await);
    assert!(registry.catalog.lock().await.is_some(), "stored snapshot is cached");
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(CATALOG_TTL + Duration::from_secs(1)).await;
    for _ in 0..100 {
        if registry.catalog.lock().await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        registry.catalog.lock().await.is_none(),
        "the expiry timer armed at store time releases the snapshot at TTL with no further request"
    );
}

#[tokio::test]
async fn concurrent_catalog_misses_share_one_scan() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let backup = temp.path().join("backup").to_string_lossy().into_owned();
    let music_dir = temp.path().join("music");
    std::fs::create_dir(&music_dir).expect("music dir");
    let config = Config {
        storage_dir: storage,
        backup_dir: Some(backup),
        library: Some(crate::model::LibraryConfig {
            enabled: true,
            scan_directories: vec![crate::model::LibraryScanDirectory {
                enabled: true,
                path: music_dir.to_string_lossy().into_owned(),
                name: "music".to_string(),
                content_type: shared::model::LibraryContentType::Music,
                recursive: true,
                follow_symlinks: false,
                name_pattern: String::new(),
            }],
            supported_vod_extensions: Vec::new(),
            supported_audio_extensions: Vec::new(),
            metadata: crate::model::LibraryMetadataConfig {
                read_existing: crate::model::LibraryMetadataReadConfig { kodi: false, jellyfin: false, plex: false },
                fallback_to_filename: true,
                formats: Vec::new(),
            },
            playlist: crate::model::LibraryPlaylistConfig {
                movie_category: Arc::from("Local Movies"),
                series_category: Arc::from("Local Series"),
                music_category: Arc::from("Music"),
            },
            thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 0,
        }),
        ..Config::default()
    };
    let state = crate::api::model::create_test_app_state(config);
    let registry = Arc::new(RadioRegistry::new(4));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let registry = Arc::clone(&registry);
        let app_config = Arc::clone(&state.app_config);
        handles.push(tokio::spawn(async move { registry.catalog(&app_config).await }));
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.expect("catalog task joins"));
    }
    assert_eq!(results.len(), 8);
    for other in &results[1..] {
        assert!(
            Arc::ptr_eq(&results[0], other),
            "concurrent misses on one generation share the single scanned snapshot"
        );
    }
}

#[tokio::test]
async fn prepared_templated_station_filter_matches_catalog_tracks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = Config {
        storage_dir: temp.path().to_string_lossy().into_owned(),
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Config::default()
    };
    let state = crate::api::model::create_test_app_state(config);
    let mut templates = vec![shared::model::PatternTemplate {
        name: "JAZZ".to_string(),
        value: shared::model::TemplateValue::Single(r#"Genre = "Jazz""#.to_string()),
        placeholder: String::new(),
    }];
    let prepared = shared::foundation::prepare_templates(&mut templates).expect("templates prepare");
    let mut input_dto: shared::model::ConfigInputDto = serde_saphyr::from_str(
        "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      filter: \"!JAZZ!\"\n",
    )
    .expect("yaml parses");
    input_dto.prepare(0, false, &std::collections::HashSet::new(), Some(&prepared)).expect("templated input prepares");
    let station_cfg = RadioStationConfig::from(&input_dto.radio.expect("radio").stations[0]);
    let station = RadioStation::new("radio::Jazz".to_string(), station_cfg.clone());
    let mut jazz = fake_track();
    jazz.genre = "Jazz".to_string();
    let mut rock = fake_track();
    rock.candidate_id = "track-2".to_string();
    rock.genre = "Rock".to_string();
    state.radio.seed_catalog_for_test(vec![jazz, rock]).await;
    let matched = station.filtered_tracks(&state.radio, &state, &station_cfg).await;
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].genre, "Jazz");
}

#[tokio::test]
async fn filterless_station_reuses_the_cached_catalog_snapshot() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = Config {
        storage_dir: temp.path().to_string_lossy().into_owned(),
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Config::default()
    };
    let state = crate::api::model::create_test_app_state(config);
    let station_cfg = RadioStationConfig { name: Arc::from("All"), ..RadioStationConfig::default() };
    let station = RadioStation::new("radio::All".to_string(), station_cfg.clone());
    state.radio.seed_catalog_for_test(vec![fake_track()]).await;
    let cached = state.radio.catalog.lock().await.clone().expect("seeded snapshot").1;
    let filtered = station.filtered_tracks(&state.radio, &state, &station_cfg).await;
    assert!(
        Arc::ptr_eq(&filtered, &cached),
        "a filter-less station must reuse the catalog snapshot instead of cloning every track"
    );
    assert_eq!(filtered.len(), 1);
}
