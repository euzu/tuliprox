use super::*;

#[test]
fn test_unique_season_count_handles_unsorted_duplicates() {
    let episodes = vec![
        EpisodeMetadata { season: 2, ..EpisodeMetadata::default() },
        EpisodeMetadata { season: 1, ..EpisodeMetadata::default() },
        EpisodeMetadata { season: 2, ..EpisodeMetadata::default() },
        EpisodeMetadata { season: 3, ..EpisodeMetadata::default() },
    ];

    assert_eq!(unique_season_count(&episodes), 3);
}

#[tokio::test]
async fn series_reconcile_first_episode_moving_to_audio_does_not_share_uuid_with_track() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mp4");
    let second = media_root.path().join("Show.S01E02.mkv");
    let third = media_root.path().join("Show.S01E03.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    tokio::fs::write(&third, b"fake episode three").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let video_first = make(&["mp4", "mkv"], &["mp3"]);
    video_first.scan(false).await.expect("initial series scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    assert_eq!(
        series_episode_paths(&initial[0]),
        vec![
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
            third.to_string_lossy().into_owned()
        ]
    );

    // Only the first episode file changes kind (mp4 moves to the
    // audio list). The fingerprint change marks the root for
    // reclassification: the series group rewrites the series row
    // in place with the remaining episodes under the same uuid,
    // and the moved file catalogs as its own track row with a
    // distinct uuid.
    let split = make(&["mkv"], &["mp3", "mp4"]);
    let result = split.scan(false).await.expect("split scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 2, 0, 0));
    let entries = split.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
    let series = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
    let track = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("music row");
    assert_eq!(series.uuid, series_uuid, "the series row keeps its uuid through the rewrite");
    assert_eq!(
        series_episode_paths(series),
        vec![second.to_string_lossy().into_owned(), third.to_string_lossy().into_owned()]
    );
    assert_eq!(track.file_path, first.to_string_lossy().into_owned());
    assert_ne!(track.uuid, series.uuid);
}

#[tokio::test]
async fn reclassify_of_all_episodes_to_tracks_removes_the_stale_series_row() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let video_first = make(&["mkv"], &["mp3"]);
    video_first.scan(false).await.expect("initial series scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();

    // Both episodes move to the audio list. No series group runs
    // in this scan, so the stale series row leaves through the
    // orphan cleanup after both track rows stand written.
    let audio_now = make(&["mp4"], &["mkv"]);
    let result = audio_now.scan(false).await.expect("all-tracks scan");
    assert_eq!(result.errors, 0);
    let entries = audio_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
    assert!(entries.iter().all(|entry| entry.uuid != series_uuid), "no stale series row remains beside the track rows");
    let mut track_paths: Vec<String> = entries.iter().map(|entry| entry.file_path.clone()).collect();
    track_paths.sort();
    let mut expected = vec![first.to_string_lossy().into_owned(), second.to_string_lossy().into_owned()];
    expected.sort();
    assert_eq!(track_paths, expected);
    assert_ne!(entries[0].uuid, entries[1].uuid);
}

#[tokio::test]
async fn reclassify_remaining_episode_with_deleted_sibling_removes_stale_series_row() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let video_first = make(&["mkv"], &["mp3"]);
    video_first.scan(false).await.expect("initial series scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();

    // Episode 1 is deleted and episode 2 moves to the audio list.
    // No series group runs, one episode is processed as a track
    // and the other is absent: the stale series row must leave.
    tokio::fs::remove_file(&first).await.unwrap();
    let audio_now = make(&["mp4"], &["mkv"]);
    let result = audio_now.scan(false).await.expect("reclassified scan");
    assert_eq!(result.errors, 0);
    let entries = audio_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    assert!(entries.iter().all(|entry| entry.uuid != series_uuid), "no zombie series row remains");
    assert_eq!(entries[0].file_path, second.to_string_lossy().into_owned());
}

#[tokio::test]
async fn reclassify_all_episodes_to_tracks_with_music_only_consumption_keeps_series_row() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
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

    let video_first = make(&["mkv"], &["mp3"], None);
    video_first.scan(false).await.expect("initial series scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&root_key));

    // Both episodes move to the audio list, but only music is
    // consumed in this scan. The track rows are written and the
    // series row stays intact, with the old fingerprint.
    let music_only = make(&["mp4"], &["mkv"], Some(DirectoryConsumption { video: false, music: true }));
    let result = music_only.scan(false).await.expect("music-only scan");
    assert_eq!(result.errors, 0);
    let entries = music_only.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music", "series"]);
    let series = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Series(_))).expect("series row");
    assert_eq!(series.uuid, series_uuid);
    assert_eq!(
        music_only.storage.load_scan_fingerprints().await,
        old_fingerprints,
        "the root stays incomplete while video is unconsumed"
    );

    // With both kinds consumed the stale series row leaves and
    // the new fingerprint is stored.
    let both = make(&["mp4"], &["mkv"], None);
    let result = both.scan(false).await.expect("both-kinds scan");
    assert_eq!(result.errors, 0);
    let entries = both.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "music"]);
    assert!(entries.iter().all(|entry| entry.uuid != series_uuid));
    let stored = both.storage.load_scan_fingerprints().await;
    assert_eq!(
        stored.get(&root_key),
        Some(&classification_fingerprint(&both.config, &both.config.scan_directories[0]))
    );
}

#[tokio::test]
async fn music_only_rescan_after_first_episode_reclassifies_keeps_one_track_row() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mp4");
    let second = media_root.path().join("Show.S01E02.mkv");
    let third = media_root.path().join("Show.S01E03.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    tokio::fs::write(&third, b"fake episode three").await.unwrap();
    let first_path = first.to_string_lossy().into_owned();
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

    let video_first = make(&["mp4", "mkv"], &["mp3"], None);
    video_first.scan(false).await.expect("initial series scan");
    assert_eq!(catalog_kinds_of(&video_first.get_all_entries().await.unwrap()), vec!["series"]);

    // Only the first episode moves to the audio list and only
    // music is consumed: the series row stays as stored, so its
    // file path and the new track row share the first episode
    // path.
    let music_only = DirectoryConsumption { video: false, music: true };
    let split = make(&["mkv"], &["mp3", "mp4"], Some(music_only));
    split.scan(false).await.expect("split scan");
    let entries = split.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
    let track_uuid =
        entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("track row").uuid.clone();

    // The next identical scan continues the track row instead
    // of writing a second one beside it.
    let again = make(&["mkv"], &["mp3", "mp4"], Some(music_only));
    let result = again.scan(false).await.expect("second music-only scan");
    assert_eq!(result.errors, 0);
    let entries = again.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music", "series"]);
    let tracks: Vec<&MetadataCacheEntry> = entries
        .iter()
        .filter(|entry| entry.file_path == first_path && matches!(entry.metadata, MediaMetadata::Music(_)))
        .collect();
    assert_eq!(tracks.len(), 1, "one row continues the scanned track path");
    assert!(matches!(tracks[0].metadata, MediaMetadata::Music(_)));
    assert_eq!(tracks[0].uuid, track_uuid);
}

#[tokio::test]
async fn series_reconcile_first_episode_deleted_keeps_series_with_remaining_episodes() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two").await.unwrap();
    let make = || {
        LibraryProcessor::new(
            extension_config(media_root.path(), &["mkv"], &["mp3"]),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let initial_processor = make();
    initial_processor.scan(false).await.expect("initial series scan");
    let initial = initial_processor.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();

    tokio::fs::remove_file(&first).await.unwrap();
    let rescanned = make();
    rescanned.scan(false).await.expect("scan without first episode");
    let entries = rescanned.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(entries[0].uuid, series_uuid);
    assert_eq!(entries[0].file_path, second.to_string_lossy().into_owned());
    assert_eq!(series_episode_paths(&entries[0]), vec![second.to_string_lossy().into_owned()]);
    let status = rescanned.catalog_status().await.unwrap();
    assert_eq!((status.series, status.episodes, status.total_items), (1, 1, 1));
}

#[tokio::test]
async fn frozen_series_row_drops_absent_episode_once_listing_succeeds() {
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
    first.scan(false).await.expect("initial scan");
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let series_uuid = initial[0].uuid.clone();
    let mut both = vec![episode_a.to_string_lossy().into_owned(), episode_b.to_string_lossy().into_owned()];
    both.sort();
    assert_eq!(series_episode_paths(&initial[0]), both);

    // A change in A while root B is missing (failed discovery):
    // root B is frozen and the series row stays exactly as stored.
    tokio::fs::write(&episode_a, b"fake episode one, changed and longer").await.unwrap();
    tokio::fs::remove_dir_all(root_b.path()).await.unwrap();
    let degraded = make();
    let result = degraded.scan(false).await.expect("scan with missing root B");
    assert!(result.errors >= 1, "a failed listing is a scan error: {result:?}");
    assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
    let kept = degraded.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&kept), vec!["series"]);
    assert_eq!(kept[0].uuid, series_uuid);
    assert_eq!(series_episode_paths(&kept[0]), both);

    // The listing of B succeeds again and B is gone. The clean
    // scan drops B, applies the A change and the counts follow.
    tokio::fs::create_dir_all(root_b.path()).await.unwrap();
    let recovered = make();
    let result = recovered.scan(false).await.expect("scan with empty root B");
    assert_eq!((result.files_updated, result.errors), (1, 0));
    let entries = recovered.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(series_episode_paths(&entries[0]), vec![episode_a.to_string_lossy().into_owned()]);
    let status = recovered.catalog_status().await.unwrap();
    assert_eq!((status.series, status.episodes, status.total_items), (1, 1, 1));
}

#[tokio::test]
async fn series_reconcile_merges_two_rows_on_a_clean_scan() {
    let storage = tempfile::tempdir().unwrap();
    let main_root = tempfile::tempdir().unwrap();
    let failed_root_a = tempfile::tempdir().unwrap();
    let failed_root_b = tempfile::tempdir().unwrap();
    let first_scanned = main_root.path().join("Show.S01E01.mkv");
    let second_scanned = main_root.path().join("Show.S01E02.mkv");
    let first_failed = failed_root_a.path().join("Show.S01E03.mkv");
    let second_failed = failed_root_b.path().join("Show.S01E04.mkv");
    tokio::fs::write(&first_scanned, b"fake episode one").await.unwrap();
    tokio::fs::write(&second_scanned, b"fake episode two").await.unwrap();
    tokio::fs::write(&first_failed, b"fake episode three").await.unwrap();
    tokio::fs::write(&second_failed, b"fake episode four").await.unwrap();

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vec!["mkv".to_string()],
        supported_audio_extensions: vec!["mp3".to_string()],
        scan_directories: [main_root.path(), failed_root_a.path(), failed_root_b.path()]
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
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    processor.storage.initialize().await.unwrap();
    let seed_row = |first: &Path, second: &Path, second_episode: u32| {
        MetadataCacheEntry::new(
            first.to_string_lossy().into_owned(),
            0,
            0,
            MediaMetadata::Series(SeriesMetadata {
                title: "Show".to_string(),
                episodes: Some(vec![
                    EpisodeMetadata {
                        title: "One".to_string(),
                        season: 1,
                        episode: second_episode - 2,
                        file_path: first.to_string_lossy().into_owned(),
                        file_size: 1,
                        file_modified: 1,
                        ..EpisodeMetadata::default()
                    },
                    EpisodeMetadata {
                        title: "Two".to_string(),
                        season: 1,
                        episode: second_episode,
                        file_path: second.to_string_lossy().into_owned(),
                        file_size: 1,
                        file_modified: 1,
                        ..EpisodeMetadata::default()
                    },
                ]),
                ..SeriesMetadata::default()
            }),
        )
    };
    let row_a = seed_row(&first_scanned, &first_failed, 3);
    let row_b = seed_row(&second_scanned, &second_failed, 4);
    let uuid_a = row_a.uuid.clone();
    let uuid_b = row_b.uuid.clone();
    processor.storage.store(&row_a).await.unwrap();
    processor.storage.store(&row_b).await.unwrap();

    let result = processor.scan(false).await.expect("merging scan");
    assert_eq!(result.errors, 0);
    let entries = processor.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_ne!(entries[0].uuid, uuid_a);
    assert_ne!(entries[0].uuid, uuid_b);
    let mut expected = vec![
        first_scanned.to_string_lossy().into_owned(),
        first_failed.to_string_lossy().into_owned(),
        second_scanned.to_string_lossy().into_owned(),
        second_failed.to_string_lossy().into_owned(),
    ];
    expected.sort();
    assert_eq!(series_episode_paths(&entries[0]), expected);
    let status = processor.catalog_status().await.unwrap();
    assert_eq!((status.series, status.episodes, status.total_items), (1, 4, 1));
}

#[tokio::test]
async fn series_reconcile_retries_failed_superseded_delete_on_next_unchanged_scan() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first = media_root.path().join("Show.S01E01.mkv");
    let second = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first, b"fake episode one").await.unwrap();
    tokio::fs::write(&second, b"fake episode two is longer").await.unwrap();
    let make = || {
        LibraryProcessor::new(
            extension_config(media_root.path(), &["mkv"], &["mp3"]),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    // Seed a readable superseded row: a series row holding both
    // episodes plus a per-file music row for the first episode,
    // with no fingerprint file. No scan here changes the
    // classification fingerprint.
    let seed = make();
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
    let superseded_row = MetadataCacheEntry::new(
        first.to_string_lossy().into_owned(),
        first_size,
        first_modified,
        MediaMetadata::Music(MusicMetadata::default()),
    );
    let blocked_uuid = superseded_row.uuid.clone();
    seed.storage.store(&series_row).await.unwrap();
    seed.storage.store(&superseded_row).await.unwrap();
    assert_eq!(catalog_kinds_of(&seed.get_all_entries().await.unwrap()), vec!["music", "series"]);

    // The reconcile delete of the superseded row runs after the
    // series rewrite and fails once through the injected hook:
    // the scan counts one error and the row stays.
    let failing = make();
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

    // The unchanged retry scan sees the same superseded row,
    // rewrites the series and removes it.
    let retry = make();
    let result = retry.scan(false).await.expect("retry scan");
    assert_eq!(result.errors, 0);
    let entries = retry.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(entries.iter().filter(|entry| entry.uuid == blocked_uuid).count(), 0);
    assert_eq!(series_episode_paths(&entries[0]).len(), 2);
}

#[test]
fn path_owner_index_registers_every_owner_per_path_once() {
    let episode = |season: u32, number: u32, path: &str| EpisodeMetadata {
        season,
        episode: number,
        file_path: path.to_string(),
        ..EpisodeMetadata::default()
    };
    let series_row = MetadataCacheEntry::new(
        "show/ep1.mkv".to_string(),
        0,
        0,
        MediaMetadata::Series(SeriesMetadata {
            episodes: Some(vec![episode(1, 1, "show/ep1.mkv"), episode(1, 2, "show/ep2.mkv")]),
            ..SeriesMetadata::default()
        }),
    );
    let music_row =
        MetadataCacheEntry::new("show/ep1.mkv".to_string(), 0, 0, MediaMetadata::Music(MusicMetadata::default()));
    let movie_row = MetadataCacheEntry::new(
        "other/movie.mkv".to_string(),
        0,
        0,
        MediaMetadata::Movie(crate::library::metadata::MovieMetadata::default()),
    );
    let second_series_row = MetadataCacheEntry::new(
        "show/ep1.mkv".to_string(),
        0,
        0,
        MediaMetadata::Series(SeriesMetadata { episodes: Some(Vec::new()), ..SeriesMetadata::default() }),
    );
    let entries = vec![series_row, music_row, movie_row, second_series_row];
    let index = PathOwnerIndex::build(&entries);
    let uuids_for =
        |keys: &[&str]| index.entries_for(keys).iter().map(|entry| entry.uuid.clone()).collect::<Vec<String>>();

    // The first episode path has three owners: the series row
    // keyed by it, a per-file row, and a second series row.
    assert_eq!(
        uuids_for(&["show/ep1.mkv"]),
        vec![entries[0].uuid.clone(), entries[1].uuid.clone(), entries[3].uuid.clone()]
    );
    // The second episode path reaches only the series row, via
    // its stored episode path.
    assert_eq!(uuids_for(&["show/ep2.mkv"]), vec![entries[0].uuid.clone()]);
    // Repeated and overlapping keys return each owner once, in
    // snapshot order.
    assert_eq!(
        uuids_for(&["show/ep2.mkv", "show/ep1.mkv", "show/ep2.mkv"]),
        vec![entries[0].uuid.clone(), entries[1].uuid.clone(), entries[3].uuid.clone()]
    );
    assert_eq!(uuids_for(&["other/movie.mkv"]), vec![entries[2].uuid.clone()]);
    assert!(index.entries_for(&["missing.mkv"]).is_empty());
    assert!(index.entries_for(&[]).is_empty());
}

#[test]
fn series_uuid_claim_allocates_distinct_uuid_on_collision() {
    let mut claims = ScanUuidClaims::default();
    let preferred = "11111111-1111-4111-8111-111111111111".to_string();
    let (first, reused) = claim_scan_uuid(&mut claims, &preferred, "/media/Show.S01E01.mkv");
    assert!(reused);
    assert_eq!(first, preferred);
    let (second, reused) = claim_scan_uuid(&mut claims, &preferred, "/media/Show.S01E01.mkv");
    assert!(!reused);
    assert_ne!(second, preferred);
    assert!(claims.claimed.contains(&second));
    let allocated = allocate_scan_uuid(&mut claims, "/media/Show.S01E01.mkv");
    assert_ne!(allocated, first);
    assert_ne!(allocated, second);
    assert!(claims.claimed.contains(&allocated));
    assert_eq!(stable_scan_uuid("/media/Show.S01E01.mkv"), stable_scan_uuid("/media/Show.S01E01.mkv"));
    assert_ne!(stable_scan_uuid("/media/a.mkv"), stable_scan_uuid("/media/b.mkv"));
}

#[tokio::test]
async fn series_reconcile_defers_merge_while_owner_is_protected_and_merges_on_full_scan() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let ep1 = dir_b.path().join("Show.S01E01.mkv");
    let ep2 = dir_a.path().join("Show.S01E02.mkv");
    let ep3 = dir_a.path().join("Show.S01E03.mkv");
    tokio::fs::write(&ep1, b"episode 1").await.unwrap();
    tokio::fs::write(&ep2, b"episode 2").await.unwrap();
    tokio::fs::write(&ep3, b"episode 3").await.unwrap();

    let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
    seed.storage.initialize().await.unwrap();
    let protected_owner = seeded_series_owner(&ep1, &[(&ep1, 1), (&ep2, 2)]);
    let consumed_owner = seeded_series_owner(&ep3, &[(&ep3, 3)]);
    let uuid_protected = protected_owner.uuid.clone();
    let uuid_consumed = consumed_owner.uuid.clone();
    seed.storage.store(&protected_owner).await.unwrap();
    seed.storage.store(&consumed_owner).await.unwrap();

    // Only dir_a is consumed: protected_owner has ep1 in unconsumed
    // dir_b, so the merge defers and both owners stay as stored
    // without creating a second series row for ep2.
    let partial = two_dir_series_processor(
        storage.path(),
        dir_a.path(),
        dir_b.path(),
        Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
    );
    let partial_result = partial.scan(false).await.expect("partial scan");
    assert_eq!(
        (partial_result.files_added, partial_result.files_updated, partial_result.files_removed, partial_result.errors),
        (0, 0, 0, 0)
    );
    let after_partial = partial.get_all_entries().await.unwrap();
    let mut stored_uuids: Vec<String> = after_partial.iter().map(|entry| entry.uuid.clone()).collect();
    stored_uuids.sort();
    let mut expected_uuids = vec![uuid_protected.clone(), uuid_consumed.clone()];
    expected_uuids.sort();
    assert_eq!(stored_uuids, expected_uuids, "owners stay untouched while an owner is protected");
    let ep2_str = ep2.to_string_lossy().into_owned();
    let rows_owning_ep2 = after_partial.iter().filter(|entry| series_episode_paths(entry).contains(&ep2_str)).count();
    assert_eq!(rows_owning_ep2, 1, "consumed episode ep2 must not appear in two series rows");

    // Next full scan consumes both directories: the merge runs and
    // retires both old owners after the merged row commits.
    let full = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
    let full_result = full.scan(false).await.expect("full scan");
    assert_eq!(full_result.errors, 0);
    let after_full = full.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&after_full), vec!["series"]);
    assert_ne!(after_full[0].uuid, uuid_protected);
    assert_ne!(after_full[0].uuid, uuid_consumed);
    let mut all_three = vec![
        ep1.to_string_lossy().into_owned(),
        ep2.to_string_lossy().into_owned(),
        ep3.to_string_lossy().into_owned(),
    ];
    all_three.sort();
    assert_eq!(series_episode_paths(&after_full[0]), all_three);
    let status = full.catalog_status().await.unwrap();
    assert_eq!((status.series, status.episodes, status.total_items), (1, 3, 1));
}

#[tokio::test]
async fn series_reconcile_defers_merge_when_non_primary_episode_is_protected() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let ep1 = dir_b.path().join("Show.S01E01.mkv");
    let ep2 = dir_a.path().join("Show.S01E02.mkv");
    let ep3 = dir_a.path().join("Show.S01E03.mkv");
    tokio::fs::write(&ep1, b"episode 1").await.unwrap();
    tokio::fs::write(&ep2, b"episode 2").await.unwrap();
    tokio::fs::write(&ep3, b"episode 3").await.unwrap();

    let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
    seed.storage.initialize().await.unwrap();
    // Primary file_path sits in consumed dir_a (ep2) while stored
    // episode ep1 sits in unconsumed dir_b: whole-entry protection
    // still defers the merge.
    let non_primary_protected = seeded_series_owner(&ep2, &[(&ep2, 2), (&ep1, 1)]);
    let second_consumed = seeded_series_owner(&ep3, &[(&ep3, 3)]);
    let uuid_non_primary = non_primary_protected.uuid.clone();
    let uuid_second = second_consumed.uuid.clone();
    seed.storage.store(&non_primary_protected).await.unwrap();
    seed.storage.store(&second_consumed).await.unwrap();

    let partial = two_dir_series_processor(
        storage.path(),
        dir_a.path(),
        dir_b.path(),
        Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
    );
    let result = partial.scan(false).await.expect("partial scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
    let kept_entries = partial.get_all_entries().await.unwrap();
    let mut kept_uuids: Vec<String> = kept_entries.iter().map(|entry| entry.uuid.clone()).collect();
    kept_uuids.sort();
    let mut expected_kept = vec![uuid_non_primary, uuid_second];
    expected_kept.sort();
    assert_eq!(kept_uuids, expected_kept);
}

#[tokio::test]
async fn series_reconcile_defers_whole_connected_component_in_both_group_orders() {
    for reverse in [false, true] {
        let storage = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let alpha_episode = dir_a.path().join("ShowA.S01E01.mkv");
        let bravo_first = dir_a.path().join("ShowB.S01E01.mkv");
        let bravo_second = dir_a.path().join("ShowB.S01E02.mkv");
        let bravo_protected = dir_b.path().join("ShowB.S01E03.mkv");
        tokio::fs::write(&alpha_episode, b"episode 1").await.unwrap();
        tokio::fs::write(&bravo_first, b"episode 1").await.unwrap();
        tokio::fs::write(&bravo_second, b"episode 2").await.unwrap();
        tokio::fs::write(&bravo_protected, b"episode 3").await.unwrap();

        let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
        seed.storage.initialize().await.unwrap();
        // Shared owner is entirely in consumed dir_a (not protected on its own),
        // while ShowB also touches protected_owner (which has bravo_protected in unconsumed dir_b).
        let shared_owner = seeded_series_owner(&alpha_episode, &[(&alpha_episode, 1), (&bravo_first, 1)]);
        let protected_owner = seeded_series_owner(&bravo_protected, &[(&bravo_protected, 3), (&bravo_second, 2)]);
        let shared_uuid = shared_owner.uuid.clone();
        let protected_uuid = protected_owner.uuid.clone();
        let expected_shared_paths = series_episode_paths(&shared_owner);
        let expected_protected_paths = series_episode_paths(&protected_owner);
        seed.storage.store(&shared_owner).await.unwrap();
        seed.storage.store(&protected_owner).await.unwrap();

        let partial = two_dir_series_processor(
            storage.path(),
            dir_a.path(),
            dir_b.path(),
            Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
        );
        let result = partial.scan_with_series_order(reverse).await.expect("ordered partial scan");
        assert_eq!(
            (result.files_added, result.files_updated, result.files_removed, result.errors),
            (0, 0, 0, 0),
            "reverse={reverse}: component deferral must write nothing when all scanned episodes already exist"
        );
        let entries = partial.get_all_entries().await.unwrap();
        assert_eq!(entries.len(), 2, "reverse={reverse}: both owners must stay untouched");
        let kept_shared = entries.iter().find(|entry| entry.uuid == shared_uuid).expect("shared owner kept");
        let kept_protected = entries.iter().find(|entry| entry.uuid == protected_uuid).expect("protected owner kept");
        assert_eq!(series_episode_paths(kept_shared), expected_shared_paths, "reverse={reverse}");
        assert_eq!(series_episode_paths(kept_protected), expected_protected_paths, "reverse={reverse}");
    }
}

#[tokio::test]
async fn deferred_series_group_with_new_or_changed_episode_reports_incomplete_scan() {
    let storage = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let ep1 = dir_b.path().join("Show.S01E01.mkv");
    let ep2 = dir_a.path().join("Show.S01E02.mkv");
    let ep3 = dir_a.path().join("Show.S01E03.mkv");
    tokio::fs::write(&ep1, b"episode 1").await.unwrap();
    tokio::fs::write(&ep2, b"episode 2").await.unwrap();
    tokio::fs::write(&ep3, b"episode 3").await.unwrap();

    let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
    seed.storage.initialize().await.unwrap();
    let protected_owner = seeded_series_owner(&ep1, &[(&ep1, 1), (&ep2, 2)]);
    let consumed_owner = seeded_series_owner(&ep3, &[(&ep3, 3)]);
    seed.storage.store(&protected_owner).await.unwrap();
    seed.storage.store(&consumed_owner).await.unwrap();

    // Add a brand-new episode in consumed dir_a while protected_owner blocks the merge.
    let ep4 = dir_a.path().join("Show.S01E04.mkv");
    tokio::fs::write(&ep4, b"episode 4").await.unwrap();

    let partial = two_dir_series_processor(
        storage.path(),
        dir_a.path(),
        dir_b.path(),
        Some(vec![DirectoryConsumption { video: true, music: false }, DirectoryConsumption::default()]),
    );
    let result = partial.scan_for_target_rebuild().await.expect("scan_for_target_rebuild");
    assert_eq!(
        (result.files_added, result.files_updated, result.files_removed, result.errors),
        (0, 0, 0, 1),
        "deferred series group with an unsaved new episode must report an error so callers see an incomplete scan"
    );
    let entries = partial.get_all_entries().await.unwrap();
    let ep4_str = ep4.to_string_lossy().into_owned();
    assert!(entries.iter().all(|entry| !series_episode_paths(entry).contains(&ep4_str)));
}

#[tokio::test]
async fn deferred_series_with_episode_now_discovered_as_track_reports_incomplete_scan() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let ep1 = dir_b.path().join("Show.S01E01.mkv");
    let ep2 = dir_a.path().join("Show.S01E02.mkv");
    let ep3 = dir_a.path().join("Show.S01E03.mkv");
    // The stored S01E04 episode uses an extension the audio list now
    // claims, so this scan discovers it as a music track, not as a
    // series episode of any series group.
    let stale = dir_a.path().join("Show.S01E04.mp4");
    tokio::fs::write(&ep1, b"episode 1").await.unwrap();
    tokio::fs::write(&ep2, b"episode 2").await.unwrap();
    tokio::fs::write(&ep3, b"episode 3").await.unwrap();
    tokio::fs::write(&stale, b"episode 4").await.unwrap();

    let seed = two_dir_series_processor(storage.path(), dir_a.path(), dir_b.path(), None);
    seed.storage.initialize().await.unwrap();
    let protected_owner = seeded_series_owner(&ep1, &[(&ep1, 1), (&ep2, 2), (&stale, 4)]);
    let consumed_owner = seeded_series_owner(&ep3, &[(&ep3, 3)]);
    let protected_uuid = protected_owner.uuid.clone();
    seed.storage.store(&protected_owner).await.unwrap();
    seed.storage.store(&consumed_owner).await.unwrap();

    // dir_b stays unconsumed, so the merge of the two owners defers.
    // The stale episode lies in consumed dir_a and no series group
    // discovers it in this scan, so the deferred group is incomplete
    // even though a track group discovers the same file path.
    let partial = two_dir_series_processor(
        storage.path(),
        dir_a.path(),
        dir_b.path(),
        Some(vec![DirectoryConsumption { video: true, music: true }, DirectoryConsumption::default()]),
    );
    let result = partial.scan(false).await.expect("partial scan");
    assert_eq!(
        (result.files_added, result.files_updated, result.files_removed, result.errors),
        (1, 0, 0, 1),
        "track row is written, and the deferred series group holding the stale episode must report an error"
    );
    let entries = partial.get_all_entries().await.unwrap();
    assert_eq!(entries.len(), 3, "both series owners stay, plus the new track row");
    let stale_str = stale.to_string_lossy().into_owned();
    let kept_protected = entries.iter().find(|entry| entry.uuid == protected_uuid).expect("protected owner kept");
    assert!(
        series_episode_paths(kept_protected).contains(&stale_str),
        "deferred series row keeps the stale episode as stored"
    );
    let track_rows: Vec<&MetadataCacheEntry> = entries
        .iter()
        .filter(|entry| entry.file_path == stale_str && matches!(entry.metadata, MediaMetadata::Music(_)))
        .collect();
    assert_eq!(track_rows.len(), 1, "the stale episode file is cataloged as a track in this scan");
}
