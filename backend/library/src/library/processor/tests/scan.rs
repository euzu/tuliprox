use super::*;

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn scan_gating_keeps_unconsumed_entries_until_force_rescan_or_removed_directory() {
    use super::super::super::scanner::DirectoryConsumption;
    use shared::model::InputType;
    use std::sync::Arc;
    use tuliprox_core::model::ConfigInput;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Some Movie.mkv"), b"fake video").await.unwrap();
    tokio::fs::write(media_root.path().join("Some Song.mp3"), b"fake audio").await.unwrap();

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![LibraryScanDirectoryDto {
            path: media_root.path().to_string_lossy().into_owned(),
            name: "media".to_string(),
            content_type: LibraryContentType::Auto,
            ..LibraryScanDirectoryDto::default()
        }],
        // Filename fallback lets the fake movie resolve offline.
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let catalog_kinds = |entries: &[MetadataCacheEntry]| -> Vec<&'static str> {
        let mut kinds: Vec<&'static str> = entries
            .iter()
            .map(|entry| match entry.metadata {
                MediaMetadata::Movie(_) => "movie",
                MediaMetadata::Music(_) => "music",
                MediaMetadata::Series(_) => "series",
            })
            .collect();
        kinds.sort_unstable();
        kinds
    };
    let processor = |inputs: Vec<Arc<ConfigInput>>| {
        LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), storage.path().to_str().unwrap())
            .with_scan_inputs(&inputs)
    };
    let library_input = |enabled: bool| {
        Arc::new(ConfigInput {
            name: Arc::from("video"),
            input_type: InputType::Library,
            enabled,
            ..ConfigInput::default()
        })
    };
    let music_input = Arc::new(ConfigInput {
        name: Arc::from("music"),
        input_type: InputType::MusicLibrary,
        enabled: true,
        ..ConfigInput::default()
    });

    // Video only: the mp3 never enters the catalog (and is never probed).
    let video_only = processor(vec![library_input(true)]);
    let result = video_only.scan(false).await.expect("video-only scan");
    assert_eq!((result.files_scanned, result.files_added), (1, 1));
    assert_eq!(catalog_kinds(&video_only.get_all_entries().await.unwrap()), vec!["movie"]);

    // Both kinds: the mp3 joins the catalog.
    let both = processor(vec![library_input(true), music_input.clone()]);
    let result = both.scan(false).await.expect("both-kinds scan");
    assert_eq!((result.files_scanned, result.files_added), (2, 1));
    assert_eq!(catalog_kinds(&both.get_all_entries().await.unwrap()), vec!["movie", "music"]);
    let snapshot = |entries: &[MetadataCacheEntry]| {
        let mut pairs: Vec<(String, String)> =
            entries.iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect();
        pairs.sort();
        pairs
    };
    let catalogued = snapshot(&both.get_all_entries().await.unwrap());
    assert_eq!(catalogued.len(), 2);

    // No consuming input: nothing scans and nothing is probed, and
    // the catalogued entries stay untouched.
    let none = processor(vec![]);
    let result = none.scan(false).await.expect("no-consumer scan");
    assert_eq!((result.files_scanned, result.files_added, result.files_updated, result.files_removed), (0, 0, 0, 0));
    assert_eq!(snapshot(&none.get_all_entries().await.unwrap()), catalogued);

    // A disabled input consumes nothing either, so the entries stay.
    let disabled = processor(vec![library_input(false), {
        let mut music = (*music_input).clone();
        music.enabled = false;
        Arc::new(music)
    }]);
    let result = disabled.scan(false).await.expect("disabled-inputs scan");
    assert_eq!((result.files_scanned, result.files_removed), (0, 0));
    assert_eq!(snapshot(&disabled.get_all_entries().await.unwrap()), catalogued);

    // A consumer again: the normal incremental scan finds both
    // files unchanged. The fake mp3 fails its probe while ffprobe
    // is present, so its entry stays incomplete and rebuilds once;
    // without ffprobe the sidecar shortcut leaves it untouched.
    // Either way nothing is added and no entry is recreated.
    let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
    let both_again = processor(vec![library_input(true), music_input.clone()]);
    let result = both_again.scan(false).await.expect("consumer-again scan");
    assert_eq!(
        (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
        (2, 0, usize::from(can_probe), 0)
    );
    assert_eq!(snapshot(&both_again.get_all_entries().await.unwrap()), catalogued);

    // One kind unconsumed: only that kind scans, the other kind
    // stays in the catalog.
    let video_only = processor(vec![library_input(true)]);
    let result = video_only.scan(false).await.expect("video-only rescan");
    assert_eq!((result.files_scanned, result.files_added, result.files_updated, result.files_removed), (1, 0, 0, 0));
    assert_eq!(catalog_kinds(&video_only.get_all_entries().await.unwrap()), vec!["movie", "music"]);

    // Direct consumption: music only over the same directory.
    let music_only =
        LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), storage.path().to_str().unwrap())
            .with_directory_consumption(vec![DirectoryConsumption { video: false, music: true }]);
    let result = music_only.scan(false).await.expect("music-only scan");
    assert_eq!(
        (result.files_scanned, result.files_added, result.files_updated, result.files_removed),
        (1, 0, usize::from(can_probe), 0)
    );
    assert_eq!(catalog_kinds(&music_only.get_all_entries().await.unwrap()), vec!["movie", "music"]);

    // A force rescan keeps the pruning behavior: with no consumer
    // it removes the unscanned entries.
    let forced = processor(vec![]);
    let result = forced.scan(true).await.expect("forced no-consumer scan");
    assert_eq!((result.files_scanned, result.files_removed), (0, 2));
    assert!(forced.get_all_entries().await.unwrap().is_empty());

    // A directory removed from the config prunes its entries too.
    let both = processor(vec![library_input(true), music_input.clone()]);
    let result = both.scan(false).await.expect("recatalog scan");
    assert_eq!(result.files_added, 2);
    let removed_config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let removed = LibraryProcessor::new(removed_config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    let result = removed.scan(false).await.expect("removed-directory scan");
    assert_eq!((result.files_scanned, result.files_removed), (0, 2));
    assert!(removed.get_all_entries().await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_root_discovery_keeps_entries_and_successful_listing_still_prunes() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let subdir = media_root.path().join("sub");
    tokio::fs::create_dir_all(&subdir).await.unwrap();
    tokio::fs::write(subdir.join("Some Movie.mkv"), b"fake video").await.unwrap();
    tokio::fs::write(subdir.join("Some Song.mp3"), b"fake audio").await.unwrap();
    let processor = |root: &Path| {
        LibraryProcessor::new(
            extension_config(root, &["mkv"], &["mp3"]),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let first = processor(media_root.path());
    let result = first.scan(false).await.expect("initial scan");
    assert_eq!((result.files_added, result.files_removed), (2, 0));
    assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie", "music"]);

    // The whole scan root is gone: discovery fails, so the root is
    // frozen in this scan and the absence is not read as deleted
    // files. The scan reports the failure as an error.
    tokio::fs::remove_dir_all(media_root.path()).await.unwrap();
    let missing = processor(media_root.path());
    let result = missing.scan(false).await.expect("missing-root scan");
    assert_eq!((result.files_scanned, result.files_removed, result.errors), (0, 0, 1));
    assert_eq!(catalog_kinds_of(&missing.get_all_entries().await.unwrap()), vec!["movie", "music"]);

    // A successful empty listing still prunes the absent files.
    tokio::fs::create_dir_all(media_root.path()).await.unwrap();
    let empty = processor(media_root.path());
    let result = empty.scan(false).await.expect("empty-root scan");
    assert_eq!((result.files_scanned, result.files_removed, result.errors), (0, 2, 0));
    assert!(empty.get_all_entries().await.unwrap().is_empty());
}

/// A failed Recording root below an ordinary root reports an error
/// but does not freeze the ordinary root, so a deleted ordinary
/// file still prunes in the same scan.
#[tokio::test]
async fn failed_recording_root_does_not_freeze_ordinary_root() {
    let storage = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let media = base.path().join("media");
    let dvr = media.join("dvr");
    tokio::fs::create_dir_all(&dvr).await.unwrap();
    let movie = media.join("Some Movie.mkv");
    tokio::fs::write(&movie, b"fake video").await.unwrap();
    let make = || {
        LibraryProcessor::new(
            LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                supported_vod_extensions: vec!["mkv".to_string()],
                supported_audio_extensions: vec!["mp3".to_string()],
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: media.to_string_lossy().into_owned(),
                        name: "media".to_string(),
                        content_type: LibraryContentType::Auto,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: dvr.to_string_lossy().into_owned(),
                        name: "dvr".to_string(),
                        content_type: LibraryContentType::Recording,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
                ..LibraryConfigDto::default()
            }),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let first = make();
    assert_eq!(first.scan(false).await.expect("initial scan").files_added, 1);

    tokio::fs::remove_file(&movie).await.unwrap();
    tokio::fs::remove_dir_all(&dvr).await.unwrap();
    let result = make().scan(false).await.expect("scan with failed recording root");
    assert_eq!((result.files_removed, result.errors), (1, 1));
    assert!(make().get_all_entries().await.unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_listing_freezes_root_removals_until_next_clean_scan() {
    use std::os::unix::fs::PermissionsExt;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let good = media_root.path().join("good");
    let bad = media_root.path().join("bad");
    tokio::fs::create_dir_all(&good).await.unwrap();
    tokio::fs::create_dir_all(&bad).await.unwrap();
    let movie_a = good.join("A Movie.mkv");
    tokio::fs::write(&movie_a, b"fake video").await.unwrap();
    tokio::fs::write(bad.join("Some Song.mp3"), b"fake audio").await.unwrap();
    let make = || {
        LibraryProcessor::new(
            extension_config(media_root.path(), &["mkv"], &["mp3"]),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let first = make();
    assert_eq!(first.scan(false).await.expect("initial scan").files_added, 2);
    let initial = first.get_all_entries().await.unwrap();
    let uuid_a = initial
        .iter()
        .find(|entry| entry.file_path == movie_a.to_string_lossy().into_owned())
        .expect("movie A row")
        .uuid
        .clone();

    // A is deleted in a listable subdirectory and C is new there,
    // while the bad subdirectory cannot be listed. The failed
    // listing freezes the whole root: A stays, C is added, the
    // scan reports an error.
    tokio::fs::remove_file(&movie_a).await.unwrap();
    tokio::fs::write(good.join("C Song.mp3"), b"fake audio c").await.unwrap();
    tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000)).await.unwrap();
    if std::fs::read_dir(&bad).is_ok() {
        // Permitted to read anyway (for example as root): nothing to prove.
        tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        return;
    }
    let frozen = make();
    let result = frozen.scan(false).await.expect("scan with failed listing");
    tokio::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).await.unwrap();
    assert_eq!((result.files_added, result.files_removed), (1, 0));
    assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
    let entries = frozen.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music", "music"]);
    assert_eq!(
        entries.iter().find(|entry| entry.file_path == movie_a.to_string_lossy().into_owned()).map(|e| e.uuid.clone()),
        Some(uuid_a.clone()),
        "the deleted file row stays untouched under the freeze"
    );
    assert_eq!(entries.iter().filter(|entry| entry.file_path.contains("C Song")).count(), 1);

    // The next clean scan applies the removal of A.
    let clean = make();
    let result = clean.scan(false).await.expect("clean scan");
    assert_eq!((result.files_added, result.files_removed, result.errors), (0, 1, 0));
    let entries = clean.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
    assert!(entries.iter().all(|entry| entry.uuid != uuid_a));
}

#[cfg(unix)]
#[tokio::test]
async fn failed_listing_freezes_series_row_until_clean_scan() {
    use std::os::unix::fs::PermissionsExt;
    let storage = tempfile::tempdir().unwrap();
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let episode_a = root_a.path().join("Show.S01E01.mkv");
    let episode_b = root_b.path().join("Show.S01E02.mkv");
    tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
    tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
    let make = || {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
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

    let first = make();
    assert_eq!(first.scan(false).await.expect("initial scan").files_added, 1);
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    let MediaMetadata::Series(initial_series) = &initial[0].metadata else { panic!("expected series") };
    let initial_episodes = initial_series.episodes.as_ref().expect("initial episodes");
    assert_eq!(initial_episodes.len(), 2);
    let initial_size_a = initial_episodes
        .iter()
        .find(|episode| episode.file_path == episode_a.to_string_lossy().into_owned())
        .expect("episode A row")
        .file_size;
    assert_eq!(initial_size_a, 16);

    // A changes while B cannot be listed. Root B is frozen, so
    // the series row stays exactly as stored: no rebuild with the
    // new A size, no retained-episode merge.
    tokio::fs::write(&episode_a, b"fake episode one, changed and longer").await.unwrap();
    tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o000)).await.unwrap();
    if std::fs::read_dir(root_b.path()).is_ok() {
        // Permitted to read anyway (for example as root): nothing to prove.
        tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
        return;
    }
    let frozen = make();
    let result = frozen.scan(false).await.expect("scan with failed B listing");
    tokio::fs::set_permissions(root_b.path(), std::fs::Permissions::from_mode(0o755)).await.unwrap();
    assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
    assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));

    let entries = frozen.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(entries[0].uuid, series_uuid);
    let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
    let episodes = series.episodes.as_ref().expect("series episodes");
    assert_eq!(episodes.len(), 2, "both episodes stay as stored under the freeze");
    assert_eq!(
        episodes
            .iter()
            .find(|episode| episode.file_path == episode_a.to_string_lossy().into_owned())
            .map(|e| e.file_size),
        Some(initial_size_a),
        "the changed episode is not written while the series is frozen"
    );

    // The next clean scan applies the change to A.
    let clean = make();
    let result = clean.scan(false).await.expect("clean scan");
    assert_eq!((result.files_updated, result.errors), (1, 0));
    let entries = clean.get_all_entries().await.unwrap();
    assert_eq!(entries[0].uuid, series_uuid);
    let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
    let episodes = series.episodes.as_ref().expect("series episodes");
    assert_eq!(episodes.len(), 2);
    assert_eq!(
        episodes
            .iter()
            .find(|episode| episode.file_path == episode_a.to_string_lossy().into_owned())
            .map(|e| e.file_size),
        Some(36)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn frozen_non_recursive_root_does_not_freeze_nested_series_root() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let series_root = media_root.path().join("series");
    tokio::fs::create_dir_all(&series_root).await.unwrap();
    let episode_one = series_root.join("Show.S01E01.mkv");
    tokio::fs::write(&episode_one, b"one").await.unwrap();
    tokio::fs::write(series_root.join("Show.S01E02.mkv"), b"two").await.unwrap();
    let make = || {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "media".to_string(),
                    content_type: LibraryContentType::Auto,
                    recursive: false,
                    follow_symlinks: true,
                    name_pattern: String::new(),
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: series_root.to_string_lossy().into_owned(),
                    name: "series".to_string(),
                    content_type: LibraryContentType::Series,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let first = make();
    first.scan(false).await.expect("first scan");
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);

    let longer = b"one-longer-content";
    tokio::fs::write(&episode_one, longer).await.unwrap();
    std::os::unix::fs::symlink(media_root.path().join("missing-target"), media_root.path().join("broken")).unwrap();

    let frozen = make();
    let result = frozen.scan(false).await.expect("scan with a frozen non-recursive root");
    assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
    let entries = frozen.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
    let episodes = series.episodes.as_ref().expect("series episodes");
    let first_episode =
        episodes.iter().find(|episode| episode.file_path.ends_with("Show.S01E01.mkv")).expect("first episode");
    assert_eq!(first_episode.file_size, u64::try_from(longer.len()).unwrap());
}

#[tokio::test]
async fn non_recursive_root_does_not_cover_subdirectory_for_video_consumption() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let shows_root = media_root.path().join("shows");
    tokio::fs::create_dir_all(&shows_root).await.unwrap();
    tokio::fs::write(shows_root.join("Show.S01E01.mkv"), b"fake episode one").await.unwrap();
    tokio::fs::write(shows_root.join("Show.S01E02.mkv"), b"fake episode two").await.unwrap();
    let shows_key = shows_root.to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], consumption: Option<Vec<DirectoryConsumption>>| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "media".to_string(),
                    recursive: false,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: shows_root.to_string_lossy().into_owned(),
                    name: "shows".to_string(),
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

    let video_first = make(&["mkv"], &["mp3"], None);
    video_first.scan(false).await.expect("initial series scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&shows_key));

    // Both episodes move to the audio list. The parent root is
    // non-recursive, so its video consumption never reaches the
    // episodes: the track rows are written and the series row
    // stays intact, with the old fingerprints.
    let parent_video = make(
        &["mp4"],
        &["mkv"],
        Some(vec![
            DirectoryConsumption { video: true, music: false },
            DirectoryConsumption { video: false, music: true },
        ]),
    );
    let result = parent_video.scan(false).await.expect("parent-video scan");
    assert_eq!(result.errors, 0);
    let entries = parent_video.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
    let series = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
    assert_eq!(series.uuid, series_uuid);
    // The shows fingerprints stay pending for the unconsumed
    // video side there; the parent video fingerprint advances
    // with its own completed video side.
    let after_parent_video = parent_video.storage.load_scan_fingerprints().await;
    assert_eq!(after_parent_video.get(&shows_key), old_fingerprints.get(&shows_key));
    assert_eq!(
        after_parent_video.get(&fingerprint_video_key(&shows_key, "shows")),
        old_fingerprints.get(&fingerprint_video_key(&shows_key, "shows"))
    );
    let media_key = media_root.path().to_string_lossy().into_owned();
    assert_eq!(after_parent_video.get(&media_key), old_fingerprints.get(&media_key));
    assert_eq!(
        after_parent_video.get(&fingerprint_video_key(&media_key, "media")),
        Some(&video_classification_fingerprint(&parent_video.config, &parent_video.config.scan_directories[0]))
    );
}

#[tokio::test]
async fn failed_prune_delete_counts_as_scan_error_in_best_effort_mode() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
    let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
        let processor = LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        );
        match consumption {
            Some(plan) => processor.with_directory_consumption(vec![plan]),
            None => processor,
        }
    };

    // mkv starts in the video list: the file catalogs as a movie.
    let video_first = make(&["mkv"], &["mp3"], None);
    video_first.scan(false).await.expect("video-first scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
    let movie_uuid = initial[0].uuid.clone();

    // mkv moves to the audio list with only music consumed: the
    // track writes under a new uuid and the movie row stays.
    let music_only = make(&["mp4"], &["mkv"], Some(DirectoryConsumption { video: false, music: true }));
    let result = music_only.scan(false).await.expect("music-only scan");
    assert_eq!(result.errors, 0);
    let entries = music_only.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
    let track_uuid =
        entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("track row").uuid.clone();
    assert_ne!(track_uuid, movie_uuid);

    // Both kinds consumed in a best-effort scan: the confirmed
    // track retires the movie row, but the unlink fails once.
    // The scan must count the error, keep both rows for the
    // retry, and keep the replacement.
    let failing = make(&["mp4"], &["mkv"], None);
    let attempts = failing.storage.fail_next_delete(&movie_uuid);
    let result = failing.scan(false).await.expect("best-effort scan with a failed prune delete");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1, "the prune delete ran");
    assert_eq!(result.errors, 1, "a failed prune delete is a scan error in every mode");
    let entries = failing.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
    assert_eq!(
        entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("track row").uuid,
        track_uuid,
        "the replacement track row stays"
    );

    // The next scan retries the prune and removes the movie row.
    let retry = make(&["mp4"], &["mkv"], None);
    let result = retry.scan(false).await.expect("retry scan");
    assert_eq!(result.errors, 0);
    let entries = retry.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    assert_eq!(entries[0].uuid, track_uuid);
}

#[tokio::test]
async fn music_root_video_consumption_does_not_cover_auto_child() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let shows_root = media_root.path().join("shows");
    tokio::fs::create_dir_all(&shows_root).await.unwrap();
    tokio::fs::write(shows_root.join("Show.S01E01.mkv"), b"fake episode one").await.unwrap();
    tokio::fs::write(shows_root.join("Show.S01E02.mkv"), b"fake episode two").await.unwrap();
    let shows_key = shows_root.to_string_lossy().into_owned();
    let make = |vod: &[&str], audio: &[&str], consumption: Option<Vec<DirectoryConsumption>>| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "media".to_string(),
                    content_type: LibraryContentType::Music,
                    recursive: true,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: shows_root.to_string_lossy().into_owned(),
                    name: "shows".to_string(),
                    content_type: LibraryContentType::Auto,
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

    let video_first = make(&["mkv"], &["mp3"], None);
    video_first.scan(false).await.expect("initial series scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&shows_key));

    // Both episodes move to the audio list. The recursive music
    // parent covers the episodes by path, but a music root never
    // scans video, so its video consumption must not count as
    // coverage: the track rows are written and the series row
    // stays intact, with the old fingerprints.
    let parent_video = make(
        &["mp4"],
        &["mkv"],
        Some(vec![
            DirectoryConsumption { video: true, music: false },
            DirectoryConsumption { video: false, music: true },
        ]),
    );
    let result = parent_video.scan(false).await.expect("parent-video scan");
    assert_eq!(result.errors, 0);
    let entries = parent_video.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
    let series = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
    assert_eq!(series.uuid, series_uuid);
    assert_eq!(parent_video.storage.load_scan_fingerprints().await, old_fingerprints);
}

#[tokio::test]
async fn video_only_series_scan_keeps_unconsumed_music_rows() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let make = |vod: &[&str], audio: &[&str], consumption: Option<DirectoryConsumption>| {
        let processor = LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        );
        match consumption {
            Some(plan) => processor.with_directory_consumption(vec![plan]),
            None => processor,
        }
    };
    let video_only = || make(&["mkv"], &["mp3"], Some(DirectoryConsumption { video: true, music: false }));

    // mkv starts in the audio list: both episode files catalog
    // as music tracks.
    let audio_first = make(&["mp4"], &["mkv"], None);
    audio_first.scan(false).await.expect("audio-first scan");
    let initial = audio_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music", "music"]);
    let mut music_uuids: Vec<String> = initial.iter().map(|entry| entry.uuid.clone()).collect();
    music_uuids.sort();

    // mkv moves to the video list, but only video is consumed:
    // the files form a series row, and the unconsumed music
    // rows stay beside it.
    let result = video_only().scan(false).await.expect("video-only series scan");
    assert_eq!(result.errors, 0);
    let entries = video_only().get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
    let mut kept_uuids: Vec<String> = entries
        .iter()
        .filter(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
        .map(|entry| entry.uuid.clone())
        .collect();
    kept_uuids.sort();
    assert_eq!(kept_uuids, music_uuids, "the music rows keep their uuids");
    let series = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
    assert_eq!(
        series_episode_paths(series),
        vec![first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned()]
    );
    assert_eq!(
        (result.files_added, result.files_updated, result.files_removed),
        (1, 0, 0),
        "the series row is new and the protected rows force no rewrite"
    );

    // A repeat video-only scan: the reclassification stays
    // pending while music is unconsumed (the old fingerprint
    // is kept), so the series rewrites, and the protected
    // music rows survive beside it.
    let result = video_only().scan(false).await.expect("repeat video-only scan");
    assert_eq!(result.errors, 0);
    let entries = video_only().get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
    let mut kept_uuids: Vec<String> = entries
        .iter()
        .filter(|entry| matches!(entry.metadata, MediaMetadata::Music(_)))
        .map(|entry| entry.uuid.clone())
        .collect();
    kept_uuids.sort();
    assert_eq!(kept_uuids, music_uuids, "the music rows keep their uuids");

    // With both kinds consumed the music rows leave after the
    // series rewrite, and only the series row remains.
    let both = make(&["mkv"], &["mp3"], None);
    let result = both.scan(false).await.expect("both-kinds scan");
    assert_eq!(result.errors, 0);
    let entries = both.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert!(entries.iter().all(|entry| !music_uuids.contains(&entry.uuid)));
}

#[tokio::test]
async fn protected_music_row_does_not_force_series_rewrite_on_unchanged_scan() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two is longer").await.unwrap();
    let make = |consumption: Option<DirectoryConsumption>| {
        let processor = LibraryProcessor::new(
            extension_config(media_root.path(), &["mkv"], &["mp3"]),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        );
        match consumption {
            Some(plan) => processor.with_directory_consumption(vec![plan]),
            None => processor,
        }
    };

    // Seed a series row holding both episodes plus a per-file
    // music row for the first episode, with no stored
    // fingerprint, so no reclassification is pending.
    let seed = make(None);
    seed.storage.initialize().await.unwrap();
    assert!(seed.storage.load_scan_fingerprints().await.is_empty());
    let file_stamp = |path: PathBuf| async move {
        let metadata = tokio::fs::metadata(&path).await.unwrap();
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(0));
        (metadata.len(), modified)
    };
    let (first_size, first_modified) = file_stamp(first.clone()).await;
    let (second_size, second_modified) = file_stamp(second.clone()).await;
    let episode_row = |path: &Path, number: u32, size: u64, modified: i64| EpisodeMetadata {
        title: format!("Episode {number}"),
        season: 1,
        episode: number,
        file_path: path.to_string_lossy().into_owned(),
        file_size: size,
        file_modified: modified,
        ..EpisodeMetadata::default()
    };
    let series_row = MetadataCacheEntry::new(
        first.to_string_lossy().into_owned(),
        first_size,
        first_modified,
        MediaMetadata::Series(SeriesMetadata {
            title: "Show".to_string(),
            episodes: Some(vec![
                episode_row(&first, 1, first_size, first_modified),
                episode_row(&second, 2, second_size, second_modified),
            ]),
            ..SeriesMetadata::default()
        }),
    );
    let series_uuid = series_row.uuid.clone();
    let music_row = MetadataCacheEntry::new(
        first.to_string_lossy().into_owned(),
        first_size,
        first_modified,
        MediaMetadata::Music(MusicMetadata::default()),
    );
    let music_uuid = music_row.uuid.clone();
    seed.storage.store(&series_row).await.unwrap();
    seed.storage.store(&music_row).await.unwrap();
    assert_eq!(catalog_kinds_of(&seed.get_all_entries().await.unwrap()), vec!["music", "series"]);

    // A video-only scan finds the series unchanged: the
    // protected music row neither forces a rewrite nor leaves.
    let video_only = make(Some(DirectoryConsumption { video: true, music: false }));
    let result = video_only.scan(false).await.expect("video-only unchanged scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
    let entries = video_only.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
    assert!(entries.iter().any(|entry| entry.uuid == series_uuid), "the series row is untouched");
    assert!(entries.iter().any(|entry| entry.uuid == music_uuid), "the music row stays");

    // With both kinds consumed the music row leaves after the
    // series rewrite.
    let both = make(None);
    let result = both.scan(false).await.expect("both-kinds scan");
    assert_eq!(result.errors, 0);
    let entries = both.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(entries[0].uuid, series_uuid);
}

#[tokio::test]
async fn overlapping_roots_catalog_one_row_from_the_deepest_root() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let artist_root = media_root.path().join("Artist");
    let album_dir = artist_root.join("Album (2001)");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
    let make = || {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "media".to_string(),
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: artist_root.to_string_lossy().into_owned(),
                    name: "artist".to_string(),
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    // The track lies under both recursive roots: one discovery
    // wins, from the deepest root, on the first and every later
    // scan.
    let first = make();
    let result = first.scan(false).await.expect("first overlapping scan");
    assert_eq!((result.files_scanned, result.files_added, result.errors), (1, 1, 0));
    let entries = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
    assert_eq!(music.artist, "Unknown Artist");
    assert_eq!(music.album, "Album");
    assert_eq!(music.title, "Song");

    let second = make();
    let result = second.scan(false).await.expect("second overlapping scan");
    assert_eq!(result.files_scanned, 1);
    let entries = second.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
}

#[tokio::test]
async fn overlapping_recording_root_does_not_drop_movie_from_catalog() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let movie = media_root.path().join("Feature.Film.2024.mkv");
    tokio::fs::write(&movie, b"fake movie").await.unwrap();

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vec!["mkv".to_string()],
        supported_audio_extensions: vec!["mp3".to_string()],
        scan_directories: vec![
            LibraryScanDirectoryDto {
                path: media_root.path().to_string_lossy().into_owned(),
                name: "dvr".to_string(),
                content_type: LibraryContentType::Recording,
                ..LibraryScanDirectoryDto::default()
            },
            LibraryScanDirectoryDto {
                path: media_root.path().to_string_lossy().into_owned(),
                name: "movies".to_string(),
                content_type: LibraryContentType::Movie,
                ..LibraryScanDirectoryDto::default()
            },
        ],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    let result = processor.scan(false).await.expect("scan with overlapping recording root");
    assert_eq!(result.errors, 0);
    let entries = processor.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].file_path, movie.to_string_lossy().into_owned());
    let status = processor.catalog_status().await.unwrap();
    assert_eq!((status.movies, status.total_items), (1, 1));
}

#[tokio::test]
async fn recording_root_video_consumption_keeps_disabled_movie_row_and_exposes_dvr_discovery() {
    use shared::model::InputType;
    use tuliprox_core::model::ConfigInput;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let movie = media_root.path().join("Feature.Film.2024.mkv");
    tokio::fs::write(&movie, b"fake movie").await.unwrap();

    let make_config = |movie_enabled: bool| {
        LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    enabled: movie_enabled,
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "movies".to_string(),
                    content_type: LibraryContentType::Movie,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    enabled: true,
                    path: media_root.path().to_string_lossy().into_owned(),
                    name: "dvr".to_string(),
                    content_type: LibraryContentType::Recording,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        })
    };
    let dvr_video_input = vec![Arc::new(ConfigInput {
        name: Arc::from("dvr_video"),
        input_type: InputType::Library,
        enabled: true,
        directories: vec![Arc::from("dvr")],
        radio: None,
        ..ConfigInput::default()
    })];
    let all_video_input = vec![Arc::new(ConfigInput {
        name: Arc::from("all_video"),
        input_type: InputType::Library,
        enabled: true,
        ..ConfigInput::default()
    })];

    let initial_processor =
        LibraryProcessor::new(make_config(true), None, reqwest::Client::new(), storage.path().to_str().unwrap())
            .with_scan_inputs(&all_video_input);
    let initial_scan = initial_processor.scan(false).await.expect("initial movie scan");
    assert_eq!((initial_scan.files_added, initial_scan.errors), (1, 0));
    let initial_entries = initial_processor.get_all_entries().await.unwrap();
    assert_eq!(initial_entries.len(), 1);
    let movie_uuid = initial_entries[0].uuid.clone();

    // Disable the Movie root while the Recording root stays enabled and selected by a video input.
    let disabled_cfg = make_config(false);
    let dvr_scanner = LibraryScanner::new(disabled_cfg.clone())
        .with_consumption(consumption_from_inputs(&dvr_video_input, &disabled_cfg.scan_directories));
    let dvr_files = dvr_scanner.scan_all().await.expect("dvr discovery");
    assert_eq!(dvr_files.len(), 1, "Recording discoveries stay available to the DVR projection");
    assert_eq!(dvr_files[0].content_type, LibraryContentType::Recording);

    let disabled_processor =
        LibraryProcessor::new(disabled_cfg, None, reqwest::Client::new(), storage.path().to_str().unwrap())
            .with_scan_inputs(&dvr_video_input);
    let disabled_scan = disabled_processor.scan(false).await.expect("scan with disabled movie root");
    assert_eq!((disabled_scan.files_removed, disabled_scan.errors), (0, 0));
    let kept_entries = disabled_processor.get_all_entries().await.unwrap();
    assert_eq!(kept_entries.len(), 1, "cached Movie row must stay for re-enable");
    assert_eq!(kept_entries[0].uuid, movie_uuid);

    // Also when Movie root is enabled, selecting only the Recording root keeps the unconsumed Movie row.
    let unconsumed_movie_cfg = make_config(true);
    let unconsumed_processor =
        LibraryProcessor::new(unconsumed_movie_cfg, None, reqwest::Client::new(), storage.path().to_str().unwrap())
            .with_scan_inputs(&dvr_video_input);
    let unconsumed_scan = unconsumed_processor.scan(false).await.expect("scan with only dvr selected");
    assert_eq!((unconsumed_scan.files_removed, unconsumed_scan.errors), (0, 0));
    let still_kept = unconsumed_processor.get_all_entries().await.unwrap();
    assert_eq!(still_kept.len(), 1);
    assert_eq!(still_kept[0].uuid, movie_uuid);
}

#[cfg(unix)]
#[tokio::test]
async fn non_utf8_media_file_is_counted_as_skipped_without_catalog_row() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let valid_movie = media_root.path().join("Valid.Movie.2024.mkv");
    let bad_name = OsStr::from_bytes(b"Broken.\xff.Movie.2024.mkv");
    let bad_movie = media_root.path().join(bad_name);
    tokio::fs::write(&valid_movie, b"valid video").await.unwrap();
    tokio::fs::write(&bad_movie, b"non-utf8 video").await.unwrap();

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vec!["mkv".to_string()],
        supported_audio_extensions: vec!["mp3".to_string()],
        scan_directories: vec![LibraryScanDirectoryDto {
            path: media_root.path().to_string_lossy().into_owned(),
            name: "movies".to_string(),
            content_type: LibraryContentType::Movie,
            ..LibraryScanDirectoryDto::default()
        }],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    let result = processor.scan(false).await.expect("scan with non-utf8 file");
    assert_eq!(
        result,
        LibraryScanResult {
            files_scanned: 1,
            groups_scanned: 1,
            files_added: 1,
            files_updated: 0,
            files_removed: 0,
            files_skipped: 1,
            errors: 0,
        }
    );
    let entries = processor.get_all_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_path, valid_movie.to_string_lossy().into_owned());
}

#[tokio::test]
async fn failed_fingerprint_store_counts_as_scan_error() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let movie = media_root.path().join("Pinned.Movie.2024.mkv");
    tokio::fs::write(&movie, b"video").await.unwrap();
    // Creating a directory at the fingerprint file path makes the atomic rename fail.
    let storage_path = resolve_metadata_storage_path(None, storage.path().to_str().unwrap());
    tokio::fs::create_dir_all(storage_path.join("scan_fingerprints.json")).await.unwrap();

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vec!["mkv".to_string()],
        scan_directories: vec![LibraryScanDirectoryDto {
            path: media_root.path().to_string_lossy().into_owned(),
            name: "movies".to_string(),
            content_type: LibraryContentType::Movie,
            ..LibraryScanDirectoryDto::default()
        }],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    let result = processor.scan(false).await.expect("scan completes even when fingerprint store fails");
    assert_eq!(result.files_added, 1);
    assert_eq!(result.errors, 1);
}

#[tokio::test]
async fn series_entry_without_episodes_prunes_by_primary_path() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let missing_show = media_root.path().join("Missing Show").join("S01E01.mkv");

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vec!["mkv".to_string()],
        scan_directories: vec![LibraryScanDirectoryDto {
            path: media_root.path().to_string_lossy().into_owned(),
            name: "series".to_string(),
            content_type: LibraryContentType::Series,
            ..LibraryScanDirectoryDto::default()
        }],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    processor.storage.initialize().await.unwrap();
    let empty_series = MetadataCacheEntry::new(
        missing_show.to_string_lossy().into_owned(),
        0,
        0,
        MediaMetadata::Series(SeriesMetadata {
            title: "Missing Show".to_string(),
            episodes: None,
            ..SeriesMetadata::default()
        }),
    );
    processor.storage.store(&empty_series).await.unwrap();

    let result = processor.scan(false).await.expect("scan prunes series row without episodes");
    assert_eq!(result.files_removed, 1);
    assert_eq!(result.errors, 0);
    assert!(processor.get_all_entries().await.unwrap().is_empty());
}
