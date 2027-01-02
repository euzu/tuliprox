use super::*;

#[tokio::test]
async fn movie_row_becomes_track_when_root_switches_to_music() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), vod, audio, content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let movie_first = make(&["mkv"], &["mp3"], LibraryContentType::Movie);
    movie_first.scan(false).await.expect("movie-first scan");
    let initial = movie_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
    let movie_uuid = initial[0].uuid.clone();
    assert!(movie_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

    // The root switches to music and mkv moves to the audio
    // list: the root excludes video, so the movie row is not
    // protected. The track replaces it under the same uuid and
    // the new fingerprint is stored.
    let music_now = make(&["mp4"], &["mkv"], LibraryContentType::Music);
    let result = music_now.scan(false).await.expect("music-root scan");
    assert_eq!(result.errors, 0);
    let entries = music_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    assert_eq!(entries[0].uuid, movie_uuid);
    assert_eq!(
        music_now.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&music_now.config, &music_now.config.scan_directories[0]))
    );
    let status = music_now.catalog_status().await.unwrap();
    assert_eq!((status.movies, status.total_items), (0, 1));
}

#[tokio::test]
async fn music_row_becomes_movie_when_root_switches_to_movie() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), vod, audio, content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let music_first = make(&["mkv"], &["mp4"], LibraryContentType::Music);
    music_first.scan(false).await.expect("music-first scan");
    let initial = music_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let music_uuid = initial[0].uuid.clone();
    assert!(music_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

    // The root switches to movie and mp4 moves to the video
    // list: the root excludes music, so the music row is not
    // protected. The movie replaces it under the same uuid and
    // the new fingerprint is stored.
    let movie_now = make(&["mp4", "mkv"], &["mp3"], LibraryContentType::Movie);
    let result = movie_now.scan(false).await.expect("movie-root scan");
    assert_eq!(result.errors, 0);
    let entries = movie_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, music_uuid);
    assert_eq!(
        movie_now.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&movie_now.config, &movie_now.config.scan_directories[0]))
    );
}

#[tokio::test]
async fn music_thumbnail_does_not_carry_to_movie_on_reclassification() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
    let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), vod, audio, content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let music_first = make(&["mkv"], &["mp4"], LibraryContentType::Music);
    music_first.scan(false).await.expect("music-first scan");
    let initial = music_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let mut stamped = initial[0].clone();
    stamped.thumbnail_hash = Some("album-cover-hash".to_string());
    stamped.thumbnail_mtime = Some(7);
    music_first.storage.store(&stamped).await.unwrap();

    let movie_now = make(&["mp4", "mkv"], &["mp3"], LibraryContentType::Movie);
    let result = movie_now.scan(false).await.expect("movie-root scan");
    assert_eq!(result.errors, 0);
    let entries = movie_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].thumbnail_hash, None);
    assert_eq!(entries[0].thumbnail_mtime, None);
}

#[tokio::test]
async fn music_rows_become_series_when_root_switches_to_series() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), vod, audio, content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let music_first = make(&["mp4"], &["mkv"], LibraryContentType::Music);
    music_first.scan(false).await.expect("music-first scan");
    let initial = music_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
    let mut music_uuids: Vec<String> = initial.iter().map(|entry| entry.uuid.clone()).collect();
    music_uuids.sort();
    assert!(music_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

    // The root switches to series and mkv moves to the video
    // list: the root excludes music, so no music row stays
    // beside the series row and the new fingerprint is stored.
    let series_now = make(&["mkv"], &["mp3"], LibraryContentType::Series);
    let result = series_now.scan(false).await.expect("series-root scan");
    assert_eq!(result.errors, 0);
    let entries = series_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert!(entries.iter().all(|entry| !music_uuids.contains(&entry.uuid)));
    assert_eq!(
        series_episode_paths(&entries[0]),
        vec![first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned()]
    );
    assert_eq!(
        series_now.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&series_now.config, &series_now.config.scan_directories[0]))
    );
}

#[tokio::test]
async fn series_row_becomes_tracks_when_root_switches_to_music() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), vod, audio, content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let series_first = make(&["mkv"], &["mp3"], LibraryContentType::Series);
    series_first.scan(false).await.expect("series-first scan");
    let initial = series_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    assert!(series_first.storage.load_scan_fingerprints().await.contains_key(&root_key));

    // The root switches to music and mkv moves to the audio
    // list: the root excludes video, so the replaced series
    // row leaves in this scan and the new fingerprint is stored.
    let music_now = make(&["mp4"], &["mkv"], LibraryContentType::Music);
    let result = music_now.scan(false).await.expect("music-root scan");
    assert_eq!(result.errors, 0);
    let entries = music_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
    assert!(entries.iter().all(|entry| entry.uuid != series_uuid));
    assert_eq!(
        music_now.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&music_now.config, &music_now.config.scan_directories[0]))
    );
    let status = music_now.catalog_status().await.unwrap();
    assert_eq!((status.series, status.episodes, status.total_items), (0, 0, 2));
}

#[tokio::test]
async fn disabled_sibling_does_not_reclassify_enabled_directory_repeatedly() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("MovieOne.mkv"), b"fake movie one").await.unwrap();
    tokio::fs::write(media_root.path().join("MovieTwo.mkv"), b"fake movie two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |music_enabled: bool, music_type: LibraryContentType| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "music".to_string(),
                    content_type: music_type,
                    enabled: music_enabled,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "movies".to_string(),
                    content_type: LibraryContentType::Movie,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let baseline = make(true, LibraryContentType::Music);
    baseline.scan(false).await.expect("baseline scan");
    let initial = baseline.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie"]);

    // Music is disabled and its content type changed. The movie
    // rows did not change, so they stay incremental in this scan
    // and in the next one.
    let changed_while_disabled = make(false, LibraryContentType::Auto);
    let result = changed_while_disabled.scan(false).await.expect("disabled sibling scan");
    assert_eq!((result.files_added, result.files_updated), (0, 0));
    let again = make(false, LibraryContentType::Auto);
    let result = again.scan(false).await.expect("second disabled sibling scan");
    assert_eq!((result.files_added, result.files_updated), (0, 0));

    // Re-enabling music still runs its pending reclassification
    // once; the scan after that is incremental again.
    let reenabled = make(true, LibraryContentType::Auto);
    let result = reenabled.scan(false).await.expect("re-enabled scan");
    assert_eq!((result.files_added, result.files_updated), (0, 2));
    let settled = make(true, LibraryContentType::Auto);
    let result = settled.scan(false).await.expect("settled scan");
    assert_eq!((result.files_added, result.files_updated), (0, 0));
}

#[tokio::test]
async fn unconsumed_sibling_does_not_reprocess_a_completed_root_repeatedly() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("MovieOne.mkv"), b"fake movie one").await.unwrap();
    tokio::fs::write(media_root.path().join("MovieTwo.mkv"), b"fake movie two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], consumption: Option<Vec<DirectoryConsumption>>| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(|ext| (*ext).to_string()).collect(),
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "movies".to_string(),
                    content_type: LibraryContentType::Movie,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "series".to_string(),
                    content_type: LibraryContentType::Series,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        match consumption {
            Some(plan) => processor.with_directory_consumption(plan),
            None => processor,
        }
    };
    let movie_only = || Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]);

    let baseline = make(&["mkv"], None);
    let baseline_result = baseline.scan(false).await.expect("baseline scan");
    assert_eq!(baseline_result.errors, 0);
    let initial = baseline.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie"]);

    // An unused VOD extension changes both fingerprints. Only
    // the Movie root is selected: it reclassifies once and
    // stores its fingerprint, while the Series root stays
    // pending for a later selection.
    let first = make(&["mkv", "avi"], movie_only());
    let result = first.scan(false).await.expect("movie-only reclassify scan");
    assert_eq!((result.files_added, result.files_updated), (0, 2));
    let second = make(&["mkv", "avi"], movie_only());
    let result = second.scan(false).await.expect("second movie-only scan");
    assert_eq!(
        (result.files_added, result.files_updated),
        (0, 0),
        "pending Series sibling must not reprocess completed Movie root"
    );

    // Selecting both roots runs the pending Series
    // reclassification once, then scans stay incremental.
    let both = make(&["mkv", "avi"], None);
    let result = both.scan(false).await.expect("both roots scan");
    assert_eq!((result.files_added, result.files_updated), (0, 2));
    let settled = make(&["mkv", "avi"], None);
    let result = settled.scan(false).await.expect("settled scan");
    assert_eq!((result.files_added, result.files_updated), (0, 0));
}

#[tokio::test]
async fn failed_subdirectory_file_does_not_block_nonrecursive_sibling_fingerprint() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Top.mp3"), b"fake top track").await.unwrap();
    let sub = media_root.path().join("sub");
    tokio::fs::create_dir_all(&sub).await.unwrap();
    tokio::fs::write(sub.join("Clip.mp4"), b"fake clip").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], fallback: bool| {
        let mut config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(|ext| (*ext).to_string()).collect(),
            supported_audio_extensions: audio.iter().map(|ext| (*ext).to_string()).collect(),
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "top".to_string(),
                    content_type: LibraryContentType::Auto,
                    recursive: false,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "all".to_string(),
                    content_type: LibraryContentType::Auto,
                    recursive: true,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: fallback, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        config.metadata.fallback_to_filename = fallback;
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let baseline = make(&["mkv"], &["mp3", "mp4"], true);
    let baseline_result = baseline.scan(false).await.expect("baseline scan");
    assert_eq!(baseline_result.errors, 0);
    let initial = baseline.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
    let old_fingerprints = baseline.storage.load_scan_fingerprints().await;
    let old_all = old_fingerprints
        .get(&fingerprint_key(&root_key, "all"))
        .cloned()
        .expect("baseline stores the recursive fingerprint");
    assert!(old_fingerprints.contains_key(&fingerprint_key(&root_key, "top")), "baseline stores top fingerprint");

    // mp4 moves to the video list and the resolver fails without
    // the filename fallback. Only the recursive directory
    // reaches sub/Clip.mp4, so only it stays incomplete; the
    // non-recursive sibling still stores its new fingerprint.
    let failing = make(&["mkv", "mp4"], &["mp3"], false);
    let result = failing.scan(false).await.expect("scan with failing subdirectory file");
    assert_eq!(result.errors, 1);
    let entries = failing.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"], "the failed clip keeps its music row");
    let stored = failing.storage.load_scan_fingerprints().await;
    let expected_top = classification_fingerprint(&failing.config, &failing.config.scan_directories[0]);
    assert_eq!(
        stored.get(&fingerprint_key(&root_key, "top")),
        Some(&expected_top),
        "non-recursive sibling completes despite the subdirectory failure"
    );
    assert_eq!(
        stored.get(&fingerprint_key(&root_key, "all")),
        Some(&old_all),
        "recursive directory keeps its old fingerprint"
    );
    assert_eq!(
        stored.get(&root_key),
        Some(&combined_fingerprint(&[expected_top, old_all])),
        "combined fingerprint mixes the completed top value with the pending all value"
    );
}

#[tokio::test]
async fn failed_reclassification_keeps_old_kind_sibling_fingerprint_pending() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
    let root_path = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], fallback: bool| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: root_path.clone(),
                    name: "music".to_string(),
                    content_type: LibraryContentType::Music,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: root_path.clone(),
                    name: "movie".to_string(),
                    content_type: LibraryContentType::Movie,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: fallback, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    // mp4 starts in the audio list: the file catalogs as a track
    // under the music directory.
    let first = make(&["mkv"], &["mp4"], true);
    let initial_result = first.scan(false).await.expect("first scan");
    assert_eq!(initial_result.errors, 0);
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let music_uuid = initial[0].uuid.clone();
    let before = first.storage.load_scan_fingerprints().await;
    let music_key = fingerprint_key(&root_path, "music");
    let movie_key = fingerprint_key(&root_path, "movie");
    assert!(before.contains_key(&music_key), "music fingerprint stored: {before:?}");
    assert!(before.contains_key(&movie_key), "movie fingerprint stored: {before:?}");

    // mp4 moves to the video list and the movie cannot resolve
    // without the filename fallback. The failed replacement
    // leaves the old music row unresolved, so the music
    // directory keeps its fingerprint pending as well.
    let failing = make(&["mkv", "mp4"], &["mp3"], false);
    let result = failing.scan(false).await.expect("scan with failing replacement");
    assert!(result.errors >= 1, "the replacement fails metadata resolution: {result:?}");
    let entries = failing.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"], "the old music row survives the failed replacement");
    assert_eq!(entries[0].uuid, music_uuid);
    let after = failing.storage.load_scan_fingerprints().await;
    assert_eq!(after.get(&music_key), before.get(&music_key), "the music root fingerprint stays pending");
    assert_eq!(after.get(&movie_key), before.get(&movie_key), "the movie root fingerprint stays pending");

    // With the fallback back, the retry replaces the music row
    // under the same uuid and both fingerprints advance.
    let retry = make(&["mkv", "mp4"], &["mp3"], true);
    let result = retry.scan(false).await.expect("retry scan");
    assert_eq!(result.errors, 0);
    let entries = retry.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, music_uuid);
    let stored = retry.storage.load_scan_fingerprints().await;
    assert_eq!(
        stored.get(&music_key),
        Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0])),
        "the music root fingerprint advances once the row is replaced"
    );
    assert_eq!(
        stored.get(&movie_key),
        Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[1])),
        "the movie root fingerprint advances once the row is replaced"
    );
}

#[tokio::test]
async fn failed_superseded_delete_after_switch_keeps_fingerprint_pending() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), vod, audio, content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    // mkv starts in the audio list under a music directory: both
    // episodes catalog as tracks.
    let music_first = make(&["mp4"], &["mkv"], LibraryContentType::Music);
    music_first.scan(false).await.expect("music-first scan");
    let initial = music_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
    let blocked_uuid = initial
        .iter()
        .find(|entry| entry.file_path == first.to_string_lossy())
        .expect("first episode track")
        .uuid
        .clone();
    let old_fingerprints = music_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&root_key));

    // The directory switches to series and mkv moves to the
    // video list. The series row writes, but the superseded
    // delete of one music row fails once. The directory no
    // longer accepts music, yet it still covers the unresolved
    // row, so its fingerprint stays pending.
    let failing = make(&["mkv"], &["mp3"], LibraryContentType::Series);
    let attempts = failing.storage.fail_next_delete(&blocked_uuid);
    let result = failing.scan(false).await.expect("scan with a failed superseded delete");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the superseded delete ran");
    assert_eq!(result.errors, 1, "a failed superseded delete is a scan error");
    let entries = failing.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
    assert_eq!(
        entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(),
        1,
        "the row whose delete failed remains in the catalog"
    );
    assert_eq!(
        failing.storage.load_scan_fingerprints().await,
        old_fingerprints,
        "the fingerprint stays pending while the superseded row is unresolved"
    );

    // The retry scan removes the remaining music row and stores
    // the new fingerprint.
    let retry = make(&["mkv"], &["mp3"], LibraryContentType::Series);
    let result = retry.scan(false).await.expect("retry scan");
    assert_eq!(result.errors, 0);
    let entries = retry.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(
        retry.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0])),
        "the fingerprint advances once the superseded row is gone"
    );
}

#[tokio::test]
async fn failed_orphan_delete_after_switch_keeps_fingerprint_pending() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let song = media_root.path().join("Song.mp3");
    tokio::fs::write(&song, b"fake audio").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |content_type: LibraryContentType| {
        LibraryProcessor::new(
            typed_config(media_root.path(), &["mkv"], &["mp3"], content_type),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let music_first = make(LibraryContentType::Music);
    music_first.scan(false).await.expect("music-first scan");
    let initial = music_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let music_uuid = initial[0].uuid.clone();
    let old_fingerprints = music_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&root_key));

    // The directory switches to movie and the file leaves the
    // disk. The orphan delete of the music row fails once. The
    // directory no longer accepts music, yet it still covers
    // the unresolved row, so its fingerprint stays pending.
    tokio::fs::remove_file(&song).await.unwrap();
    let failing = make(LibraryContentType::Movie);
    let attempts = failing.storage.fail_next_delete(&music_uuid);
    let result = failing.scan(false).await.expect("scan with a failed orphan delete");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the orphan delete ran");
    assert_eq!(result.errors, 1, "a failed orphan delete is a scan error");
    let entries = failing.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"], "the row whose delete failed remains");
    assert_eq!(entries[0].uuid, music_uuid);
    assert_eq!(
        failing.storage.load_scan_fingerprints().await,
        old_fingerprints,
        "the fingerprint stays pending while the orphan row is unresolved"
    );

    // The retry scan removes the orphan row and stores the new
    // fingerprint.
    let retry = make(LibraryContentType::Movie);
    let result = retry.scan(false).await.expect("retry scan");
    assert_eq!(result.errors, 0);
    let entries = retry.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), Vec::<&str>::new());
    assert_eq!(
        retry.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0])),
        "the fingerprint advances once the orphan row is gone"
    );
}

#[tokio::test]
async fn reclassify_with_failing_resolver_keeps_the_old_row_and_fingerprint() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
    let make = |vod: &[&str], audio: &[&str], fallback: bool| {
        let mut config = extension_config(media_root.path(), vod, audio);
        config.metadata.fallback_to_filename = fallback;
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };
    let root_key = media_root.path().to_string_lossy().into_owned();

    let audio_first = make(&["mkv"], &["mp4"], true);
    audio_first.scan(false).await.expect("audio-first scan");
    let initial = audio_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let music_uuid = initial[0].uuid.clone();
    let old_fingerprints = audio_first.storage.load_scan_fingerprints().await;
    let old_fingerprint = old_fingerprints.get(&root_key).cloned().expect("first scan stores a fingerprint");

    // mp4 moves to the VOD list, but the resolver cannot resolve
    // the fake file without the filename fallback. The old music
    // row and the old fingerprint stay, so the next scan retries.
    let failing = make(&["mp4", "mkv"], &["mp3"], false);
    let result = failing.scan(false).await.expect("scan with failing resolver");
    assert_eq!(result.errors, 1);
    let entries = failing.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"], "the old row survives a failed re-derivation");
    assert_eq!(entries[0].uuid, music_uuid);
    assert_eq!(failing.storage.load_scan_fingerprints().await, old_fingerprints);

    // With the fallback back, the retry reclassifies the row in
    // place under the same uuid and stores the new fingerprint.
    let retry = make(&["mp4", "mkv"], &["mp3"], true);
    let result = retry.scan(false).await.expect("retry scan");
    assert_eq!(result.errors, 0);
    let entries = retry.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, music_uuid);
    let stored = retry.storage.load_scan_fingerprints().await;
    assert_eq!(
        stored.get(&root_key),
        Some(&classification_fingerprint(&retry.config, &retry.config.scan_directories[0]))
    );
    assert_ne!(stored.get(&root_key), Some(&old_fingerprint));
}

#[tokio::test]
async fn reclassify_with_no_music_consumer_keeps_the_songs_and_the_old_fingerprint() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Song.mp3"), b"fake audio").await.unwrap();
    let make = |audio: &[&str]| {
        LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![LibraryScanDirectoryDto {
                path: media_root.path().to_string_lossy().into_owned(),
                name: "music".to_string(),
                content_type: LibraryContentType::Music,
                ..LibraryScanDirectoryDto::default()
            }],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        })
    };
    let processor = |audio: &[&str], consumption: Option<DirectoryConsumption>| {
        let processor =
            LibraryProcessor::new(make(audio), None, reqwest::Client::new(), storage.path().to_str().unwrap());
        match consumption {
            Some(plan) => processor.with_directory_consumption(vec![plan]),
            None => processor,
        }
    };
    let root_key = media_root.path().to_string_lossy().into_owned();

    let first = processor(&["mp3"], None);
    first.scan(false).await.expect("first music scan");
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let song_uuid = initial[0].uuid.clone();
    let old_fingerprints = first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&root_key));

    // The audio list changes (fingerprint change), but no input
    // in this scan consumes music. The song row and the old
    // fingerprint stay untouched.
    let unconsumed = processor(&["mp3", "flac"], Some(DirectoryConsumption::default()));
    let result = unconsumed.scan(false).await.expect("scan without a music consumer");
    assert_eq!(result.files_removed, 0);
    let entries = unconsumed.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    assert_eq!(entries[0].uuid, song_uuid);
    assert_eq!(unconsumed.storage.load_scan_fingerprints().await, old_fingerprints);

    // A music consumer again: the pending reclassify runs and
    // the new fingerprint is stored.
    let consumed = processor(&["mp3", "flac"], Some(DirectoryConsumption { video: false, music: true }));
    let result = consumed.scan(false).await.expect("scan with a music consumer");
    assert_eq!(result.errors, 0);
    assert_eq!(catalog_kinds_of(&consumed.get_all_entries().await.unwrap()), vec!["music"]);
    let stored = consumed.storage.load_scan_fingerprints().await;
    assert_eq!(
        stored.get(&root_key),
        Some(&classification_fingerprint(&consumed.config, &consumed.config.scan_directories[0]))
    );
    assert_ne!(stored.get(&root_key), old_fingerprints.get(&root_key));
}

#[cfg(unix)]
#[tokio::test]
async fn reclassify_below_a_frozen_root_keeps_everything_and_the_old_fingerprint() {
    use std::os::unix::fs::PermissionsExt;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let bad = media_root.path().join("bad");
    tokio::fs::create_dir_all(&bad).await.unwrap();
    tokio::fs::write(bad.join("Song.mp3"), b"fake audio").await.unwrap();
    tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
    let make = |audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), &["mkv"], audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };
    let root_key = media_root.path().to_string_lossy().into_owned();

    let first = make(&["mp3"]);
    first.scan(false).await.expect("first scan");
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie", "music"]);
    let mut initial_uuids: Vec<(String, String)> =
        initial.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
    initial_uuids.sort();
    let old_fingerprints = first.storage.load_scan_fingerprints().await;

    tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).await.unwrap();
    if std::fs::read_dir(&bad).is_ok() {
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        return;
    }
    let frozen = make(&["mp3", "flac"]);
    let result = frozen.scan(false).await.expect("scan with a frozen root");
    tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
    assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
    assert_eq!((result.files_added, result.files_removed), (0, 0));
    let entries = frozen.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
    let mut uuids: Vec<(String, String)> =
        entries.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
    uuids.sort();
    assert_eq!(uuids, initial_uuids, "a frozen root keeps every row as stored");
    assert_eq!(frozen.storage.load_scan_fingerprints().await, old_fingerprints);
    assert!(old_fingerprints.contains_key(&root_key));

    // The next clean scan runs the pending reclassify and stores
    // the new fingerprint.
    let clean = make(&["mp3", "flac"]);
    let result = clean.scan(false).await.expect("clean scan");
    assert_eq!(result.errors, 0);
    assert_eq!(catalog_kinds_of(&clean.get_all_entries().await.unwrap()), vec!["movie", "music"]);
    let stored = clean.storage.load_scan_fingerprints().await;
    assert_ne!(stored.get(&root_key), old_fingerprints.get(&root_key));
}

#[cfg(unix)]
#[tokio::test]
async fn reclassify_of_a_cross_root_series_with_one_frozen_root_keeps_the_series_row() {
    use std::os::unix::fs::PermissionsExt;

    let storage = tempfile::tempdir().unwrap();
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let episode_a = root_a.path().join("Show.S01E01.mkv");
    let episode_b = root_b.path().join("Show.S01E02.mkv");
    tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
    tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
    let make = |audio: &[&str]| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: [root_a.path(), root_b.path()]
                .iter()
                .map(|root| LibraryScanDirectoryDto {
                    path: root.to_string_lossy().into_owned(),
                    name: root.to_string_lossy().into_owned(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                })
                .collect(),
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let first = make(&["mp3"]);
    first.scan(false).await.expect("first scan");
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    assert_eq!(series_episode_paths(&initial[0]).len(), 2);
    let old_fingerprints = first.storage.load_scan_fingerprints().await;
    assert_eq!(old_fingerprints.len(), 4, "one path key and one video key per root: {old_fingerprints:?}");

    tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o000)).await.unwrap();
    if std::fs::read_dir(root_b.path()).is_ok() {
        tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
        return;
    }
    let frozen = make(&["mp3", "flac"]);
    let result = frozen.scan(false).await.expect("scan with frozen root B");
    tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
    assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
    let entries = frozen.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(entries[0].uuid, series_uuid, "the series row stays as stored");
    assert_eq!(series_episode_paths(&entries[0]).len(), 2, "both episodes stay in the row");
    assert_eq!(
        frozen.storage.load_scan_fingerprints().await,
        old_fingerprints,
        "neither root stores its new fingerprint from an incomplete scan"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn kind_change_below_frozen_root_writes_fresh_uuid_and_retires_old_row_on_clean_scan() {
    use std::os::unix::fs::PermissionsExt;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let bad = media_root.path().join("bad");
    tokio::fs::create_dir_all(&bad).await.unwrap();
    let hidden = bad.join("Hidden.mp3");
    let to_movie = media_root.path().join("ToMovie.mp4");
    let to_music = media_root.path().join("ToMusic.mkv");
    let same_movie = media_root.path().join("SameMovie.avi");
    tokio::fs::write(&hidden, b"hidden audio").await.unwrap();
    tokio::fs::write(&to_movie, b"clip changing to movie").await.unwrap();
    tokio::fs::write(&to_music, b"clip changing to music").await.unwrap();
    tokio::fs::write(&same_movie, b"movie v1").await.unwrap();

    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let first = make(&["mkv", "avi"], &["mp3", "mp4"]);
    first.scan(false).await.expect("initial clean scan");
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie", "music", "music"]);
    let uuid_for = |entries: &[MetadataCacheEntry], path: &Path| {
        let target = path.to_string_lossy();
        entries.iter().find(|entry| entry.file_path == target).expect("entry for path").uuid.clone()
    };
    let hidden_uuid = uuid_for(&initial, &hidden);
    let to_movie_old_uuid = uuid_for(&initial, &to_movie);
    let to_music_old_uuid = uuid_for(&initial, &to_music);
    let same_movie_uuid = uuid_for(&initial, &same_movie);

    // Freeze the root through a sibling listing failure while mp4
    // and mkv swap kinds and SameMovie.avi updates in place.
    tokio::fs::write(&same_movie, b"movie v2 updated content").await.unwrap();
    tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).await.unwrap();
    if std::fs::read_dir(&bad).is_ok() {
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        return;
    }
    let frozen = make(&["mp4", "avi"], &["mp3", "mkv"]);
    let frozen_result = frozen.scan(false).await.expect("frozen scan");
    tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
    assert_eq!(frozen_result.errors, 1);
    assert_eq!(frozen_result.files_removed, 0);

    let after_frozen = frozen.get_all_entries().await.unwrap();
    assert_eq!(after_frozen.len(), 6, "both old rows stay beside the two fresh replacement rows");
    let rows_at = |entries: &[MetadataCacheEntry], path: &Path| -> Vec<MetadataCacheEntry> {
        let target = path.to_string_lossy();
        entries.iter().filter(|entry| entry.file_path == target).cloned().collect()
    };
    let same_rows = rows_at(&after_frozen, &same_movie);
    assert_eq!(same_rows.len(), 1);
    assert_eq!(same_rows[0].uuid, same_movie_uuid, "same-kind updates keep reusing the stored uuid");
    assert_eq!(same_rows[0].file_size, 24);

    let to_movie_rows = rows_at(&after_frozen, &to_movie);
    assert_eq!(catalog_kinds_of(&to_movie_rows), vec!["movie", "music"]);
    let kept_music = to_movie_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Music(_))).unwrap();
    let fresh_movie = to_movie_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Movie(_))).unwrap();
    assert_eq!(kept_music.uuid, to_movie_old_uuid);
    assert_ne!(fresh_movie.uuid, to_movie_old_uuid);
    let fresh_movie_uuid = fresh_movie.uuid.clone();

    let to_music_rows = rows_at(&after_frozen, &to_music);
    assert_eq!(catalog_kinds_of(&to_music_rows), vec!["movie", "music"]);
    let kept_movie = to_music_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Movie(_))).unwrap();
    let fresh_music = to_music_rows.iter().find(|row| matches!(row.metadata, MediaMetadata::Music(_))).unwrap();
    assert_eq!(kept_movie.uuid, to_music_old_uuid);
    assert_ne!(fresh_music.uuid, to_music_old_uuid);
    let fresh_music_uuid = fresh_music.uuid.clone();

    // Next clean scan: the two old rows retire and the new rows stay.
    let clean = make(&["mp4", "avi"], &["mp3", "mkv"]);
    let clean_result = clean.scan(false).await.expect("clean recovery scan");
    assert_eq!(clean_result.errors, 0);
    assert_eq!(clean_result.files_removed, 2);
    let final_entries = clean.get_all_entries().await.unwrap();
    assert_eq!(final_entries.len(), 4);
    assert_eq!(uuid_for(&final_entries, &hidden), hidden_uuid);
    assert_eq!(uuid_for(&final_entries, &same_movie), same_movie_uuid);
    assert_eq!(uuid_for(&final_entries, &to_movie), fresh_movie_uuid);
    assert_eq!(uuid_for(&final_entries, &to_music), fresh_music_uuid);
}
