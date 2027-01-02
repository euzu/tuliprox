use super::*;

#[tokio::test]
async fn find_folder_cover_caches_directory_lookups() {
    let temp = tempfile::tempdir().unwrap();
    tokio::fs::write(temp.path().join("cover.jpg"), b"cover").await.unwrap();
    let mut cache = HashMap::new();
    let first = find_folder_cover(&track_file(temp.path().join("01 - One.mp3"), 1, 1), &[], &mut cache).await.unwrap();
    let second = find_folder_cover(&track_file(temp.path().join("02 - Two.mp3"), 1, 1), &[], &mut cache).await.unwrap();
    assert_eq!(first, second);
    let cover_name = first.as_ref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy().into_owned());
    assert_eq!(cover_name.as_deref(), Some("cover.jpg"));
    assert_eq!(cache.len(), 1);
}

#[tokio::test]
async fn disc_named_scan_root_does_not_pick_up_cover_above_the_root() {
    let storage = tempfile::tempdir().unwrap();
    let media = tempfile::tempdir().unwrap();
    let root = media.path().join("disk1");
    tokio::fs::create_dir_all(&root).await.unwrap();
    tokio::fs::write(media.path().join("cover.jpg"), b"cover outside the root").await.unwrap();
    tokio::fs::write(root.join("01 - Song.mp3"), b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), &root);
    let result = processor.scan(false).await.unwrap();
    assert_eq!(result.errors, 0);
    let music = scanned_music(storage.path(), &root).await;
    assert_eq!(music.len(), 1);
    assert_eq!(music[0].cover_path, None);
}

#[tokio::test]
async fn folder_cover_skips_directory_with_cover_name() {
    let temp = tempfile::tempdir().unwrap();
    let album = temp.path().join("Album");
    tokio::fs::create_dir_all(album.join("cover.jpg")).await.unwrap();
    tokio::fs::write(album.join("folder.jpg"), b"real cover").await.unwrap();
    assert_eq!(find_cover_in_dir(&album, false).await.unwrap(), Some(album.join("folder.jpg")));
    assert_eq!(find_cover_in_dir(&album, true).await.unwrap(), Some(album.join("folder.jpg")));
}

#[cfg(unix)]
#[tokio::test]
async fn folder_cover_symlink_counts_only_when_following() {
    let temp = tempfile::tempdir().unwrap();
    let album = temp.path().join("Album");
    tokio::fs::create_dir_all(&album).await.unwrap();
    tokio::fs::write(album.join("folder.jpg"), b"real cover").await.unwrap();
    std::os::unix::fs::symlink("folder.jpg", album.join("cover.jpg")).unwrap();
    assert_eq!(find_cover_in_dir(&album, false).await.unwrap(), Some(album.join("folder.jpg")));
    assert_eq!(find_cover_in_dir(&album, true).await.unwrap(), Some(album.join("cover.jpg")));
}

#[tokio::test]
async fn lyrics_lookup_skips_directory_named_like_sidecar() {
    let temp = tempfile::tempdir().unwrap();
    let album = temp.path().join("Album");
    tokio::fs::create_dir_all(album.join("01 - Song.lrc")).await.unwrap();
    let file = track_file(album.join("01 - Song.mp3"), 10, 42);
    let mut state = music_state(false);
    assert_eq!(find_track_lyrics_path(&file, &[], &mut state).await.unwrap(), None);
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_folder_cover_is_skipped_when_root_does_not_follow_symlinks() {
    let storage = tempfile::tempdir().unwrap();
    let media = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("real.jpg");
    tokio::fs::write(&target, b"outside cover").await.unwrap();
    let album_dir = media.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
    std::os::unix::fs::symlink(&target, album_dir.join("cover.jpg")).unwrap();
    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![LibraryScanDirectoryDto {
            path: media.path().to_string_lossy().into_owned(),
            content_type: LibraryContentType::Music,
            follow_symlinks: false,
            name_pattern: String::new(),
            ..LibraryScanDirectoryDto::default()
        }],
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    let result = processor.scan(false).await.unwrap();
    assert_eq!(result.errors, 0);
    let entries = processor.get_all_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
    assert_eq!(music.cover_path, None);
}

#[tokio::test]
async fn failed_cover_extraction_retries_up_to_three_attempts_per_folder() {
    let temp = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(temp.path(), temp.path());
    let album_dir = temp.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let file = ScannedMediaFile {
        path: album_dir.join("01 - Song.mp3"),
        file_path: album_dir.join("01 - Song.mp3").to_string_lossy().into_owned(),
        file_name: "01 - Song.mp3".to_string(),
        extension: "mp3".to_string(),
        is_audio: true,
        size_bytes: 10,
        modified_timestamp: 1,
        content_type: shared::model::LibraryContentType::Music,
        relative_folders: Vec::new(),
        name_pattern: None,
    };
    let probe = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
    let mut state = MusicScanState {
        can_probe: false,
        cover_hashes: HashMap::new(),
        cover_attempts: HashMap::new(),
        folder_covers: HashMap::new(),
        folder_listings: HashMap::new(),
        ffmpeg_available: Some(false),
        cover_extracted: false,
    };
    for _ in 0..5 {
        let cover = processor.resolve_music_cover(&file, Some(&probe), &mut state, None).await;
        assert_eq!(cover, (None, None));
    }
    assert_eq!(state.cover_attempts.get(&album_dir), Some(&3));
    assert_eq!(
        state.cover_hashes.get(&album_dir),
        Some(&None),
        "exhausted attempts cache a negative result for the rest of the scan"
    );
}

#[tokio::test]
async fn folder_listing_failure_with_no_stored_cover_retries_embedded_art() {
    let temp = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(temp.path(), temp.path());
    let album_dir = temp.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let file = ScannedMediaFile {
        path: album_dir.join("01 - Song.mp3"),
        file_path: album_dir.join("01 - Song.mp3").to_string_lossy().into_owned(),
        file_name: "01 - Song.mp3".to_string(),
        extension: "mp3".to_string(),
        is_audio: true,
        size_bytes: 10,
        modified_timestamp: 1,
        content_type: shared::model::LibraryContentType::Music,
        relative_folders: Vec::new(),
        name_pattern: None,
    };
    let probe = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
    let hash = "coverhash123".to_string();
    let mut state = MusicScanState {
        can_probe: false,
        cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
        cover_attempts: HashMap::new(),
        folder_covers: HashMap::from([((album_dir.clone(), true), None)]),
        folder_listings: HashMap::new(),
        ffmpeg_available: Some(false),
        cover_extracted: false,
    };

    let retried = processor.resolve_music_cover(&file, Some(&probe), &mut state, Some((None, None))).await;
    let expected_path = processor.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
    assert_eq!(retried, (Some(expected_path), Some(hash.clone())));

    let kept = processor
        .resolve_music_cover(&file, Some(&probe), &mut state, Some((Some("kept.jpg".to_string()), None)))
        .await;
    assert_eq!(kept, (Some("kept.jpg".to_string()), None));
}

#[tokio::test]
async fn sidecar_refresh_with_no_stored_cover_retries_embedded_art() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = track_file(album_dir.join("01 - Song.mp3"), 10, 1);
    let existing = MetadataCacheEntry::new(
        file.file_path.clone(),
        file.size_bytes,
        file.modified_timestamp,
        MediaMetadata::Music(crate::library::MusicMetadata::default()),
    );
    let hash = "coverhash123".to_string();

    // The folder listing fails this scan and no cover is stored.
    let mut failed_state = MusicScanState {
        can_probe: false,
        cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
        cover_attempts: HashMap::new(),
        folder_covers: HashMap::from([((album_dir.clone(), true), None)]),
        folder_listings: HashMap::from([(
            (album_dir.clone(), true),
            Some(DirListing { names: vec!["01 - Song.mp3".to_string()], unreadable: Vec::new() }),
        )]),
        ffmpeg_available: Some(false),
        cover_extracted: false,
    };
    let action = processor.refresh_track_sidecars(&file, &existing, &mut failed_state).await.expect("refresh");
    assert_eq!(action, ProcessAction::Updated);
    let entries = processor.get_all_entries().await.unwrap();
    assert_eq!(entries.len(), 1);
    let MediaMetadata::Music(stored) = &entries[0].metadata else { panic!("music entry") };
    let expected_path = processor.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
    assert_eq!(stored.cover_path.as_deref(), Some(expected_path.as_str()));
    assert_eq!(entries[0].thumbnail_hash.as_deref(), Some(hash.as_str()));

    // The folder listing succeeds without a cover and none is stored.
    let mut empty_state = MusicScanState {
        can_probe: false,
        cover_hashes: HashMap::from([(album_dir.clone(), Some(hash.clone()))]),
        cover_attempts: HashMap::new(),
        folder_covers: HashMap::new(),
        folder_listings: HashMap::new(),
        ffmpeg_available: Some(false),
        cover_extracted: false,
    };
    let action = processor.refresh_track_sidecars(&file, &existing, &mut empty_state).await.expect("refresh");
    assert_eq!(action, ProcessAction::Updated);
}

#[tokio::test]
async fn scan_music_unchanged_track_picks_up_added_and_removed_sidecars() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());

    let first = processor.scan(false).await.unwrap();
    assert_eq!((first.files_added, first.files_updated), (1, 0));

    tokio::fs::write(album_dir.join("cover.jpg"), b"cover bytes").await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.lrc"), b"[00:01.00] words").await.unwrap();
    let second = processor.scan(false).await.unwrap();
    assert_eq!((second.files_added, second.files_updated), (0, 1));
    let music = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(music.len(), 1);
    assert_eq!(music[0].cover_path.as_deref().map(|path| path.ends_with("cover.jpg")), Some(true));
    assert_eq!(music[0].lyrics_path.as_deref().map(|path| path.ends_with("01 - Song.lrc")), Some(true));

    let stable = processor.scan(false).await.unwrap();
    // With ffprobe present the fake audio file fails its probe, so
    // the entry stays incomplete and each scan rebuilds it. Without
    // ffprobe no probe can complete, so the sidecar shortcut applies.
    let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
    assert_eq!((stable.files_added, stable.files_updated), (0, usize::from(can_probe)));

    tokio::fs::remove_file(album_dir.join("cover.jpg")).await.unwrap();
    tokio::fs::remove_file(album_dir.join("01 - Song.lrc")).await.unwrap();
    let third = processor.scan(false).await.unwrap();
    assert_eq!((third.files_added, third.files_updated), (0, 1));
    let music = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(music[0].cover_path, None);
    assert_eq!(music[0].lyrics_path, None);
}

#[tokio::test]
async fn movie_entry_becomes_track_when_scan_dir_is_music() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path.clone(), 10, 42);
    let existing = MetadataCacheEntry::new(
        file.file_path.clone(),
        10,
        42,
        MediaMetadata::Movie(crate::library::MovieMetadata::default()),
    );
    let uuid = existing.uuid.clone();
    processor.storage.store(&existing).await.unwrap();
    let existing_map: HashMap<String, Vec<MetadataCacheEntry>> =
        HashMap::from([(file.file_path.clone(), vec![existing])]);
    let mut state = music_state(false);
    let action = processor
        .process_track(
            &track_group(file.clone()),
            &existing_map,
            false,
            &mut state,
            &[],
            &mut ScanUuidClaims::default(),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(action, ProcessAction::Updated);
    let stored = processor.get_all_entries().await.unwrap();
    // A music root excludes video, so the movie row is not
    // protected as unconsumed: the track replaces it in place
    // under the same uuid, like a kind change with both kinds
    // consumed.
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].uuid, uuid);
    match &stored[0].metadata {
        MediaMetadata::Music(music) => {
            assert_eq!(music.artist, "Artist");
            assert_eq!(music.album, "Album");
            assert_eq!(music.title, "Song");
        }
        other => panic!("expected music entry, got {other:?}"),
    }
}

#[tokio::test]
async fn folder_cover_loss_falls_back_to_cached_embedded_cover() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let stored = MusicMetadata {
        cover_path: Some(album_dir.join("cover.jpg").to_string_lossy().into_owned()),
        ..MusicMetadata::default()
    };
    let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
    processor.storage.store(&existing).await.unwrap();
    let mut state = music_state(false);
    state.cover_hashes.insert(album_directory(&file.path, &file.relative_folders), Some("embeddedhash".to_string()));
    let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
    assert_eq!(action, ProcessAction::Updated);
    let entries = processor.get_all_entries().await.unwrap();
    let music = match &entries[0].metadata {
        MediaMetadata::Music(music) => music,
        other => panic!("expected music entry, got {other:?}"),
    };
    let expected_path = processor.storage.get_thumbnail_path("embeddedhash").to_string_lossy().into_owned();
    assert_eq!(music.cover_path.as_deref(), Some(expected_path.as_str()));
    assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("embeddedhash"));
}

#[tokio::test]
async fn folder_cover_above_new_root_is_retired_for_embedded_art() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let disk1 = media_root.path().join("library");
    tokio::fs::create_dir_all(&disk1).await.unwrap();
    let track_path = disk1.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    // The only scan root is now the library folder; the stored
    // folder cover sits above it and a clean lookup finds none.
    let processor = music_scan_processor(storage.path(), &disk1);
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let stored = MusicMetadata {
        cover_path: Some(media_root.path().join("cover.jpg").to_string_lossy().into_owned()),
        ..MusicMetadata::default()
    };
    let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
    processor.storage.store(&existing).await.unwrap();
    let mut state = music_state(false);
    state.cover_hashes.insert(disk1.clone(), Some("embeddedhash".to_string()));
    let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
    assert_eq!(action, ProcessAction::Updated);
    let entries = processor.get_all_entries().await.unwrap();
    let music = match &entries[0].metadata {
        MediaMetadata::Music(music) => music,
        other => panic!("expected music entry, got {other:?}"),
    };
    let expected_path = processor.storage.get_thumbnail_path("embeddedhash").to_string_lossy().into_owned();
    assert_eq!(music.cover_path.as_deref(), Some(expected_path.as_str()));
    assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("embeddedhash"));
}

#[tokio::test]
async fn embedded_cover_outside_root_is_kept_when_no_folder_cover_found() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let disk1 = media_root.path().join("library");
    tokio::fs::create_dir_all(&disk1).await.unwrap();
    let track_path = disk1.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), &disk1);
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let thumbnail_path = processor.storage.get_thumbnail_path("storedhash").to_string_lossy().into_owned();
    let stored = MusicMetadata { cover_path: Some(thumbnail_path.clone()), ..MusicMetadata::default() };
    let mut existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
    existing.thumbnail_hash = Some("storedhash".to_string());
    processor.storage.store(&existing).await.unwrap();
    let mut state = music_state(false);
    let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
    assert_eq!(action, ProcessAction::Unchanged);
    let entries = processor.get_all_entries().await.unwrap();
    let music = match &entries[0].metadata {
        MediaMetadata::Music(music) => music,
        other => panic!("expected music entry, got {other:?}"),
    };
    assert_eq!(music.cover_path.as_deref(), Some(thumbnail_path.as_str()));
    assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("storedhash"));
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_candidate_with_unreadable_target_fails_the_listing() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    // Self-referential symlinks fail their stat on every
    // runner, also a privileged one that ignores mode 000.
    let lyrics_candidate = album_dir.join("01 - Song.lrc");
    let cover_candidate = album_dir.join("cover.jpg");
    std::os::unix::fs::symlink(&lyrics_candidate, &lyrics_candidate).unwrap();
    std::os::unix::fs::symlink(&cover_candidate, &cover_candidate).unwrap();
    assert!(
        tokio::fs::metadata(&lyrics_candidate).await.is_err(),
        "the loop symlink must fail its stat before the lookup assertions"
    );
    assert!(
        tokio::fs::metadata(&cover_candidate).await.is_err(),
        "the loop cover symlink must fail its stat before the lookup assertions"
    );
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = track_file(track_path, 10, 42);
    let mut state = music_state(false);
    let lyrics_result = find_track_lyrics_path(&file, &processor.config.scan_directories, &mut state).await;
    let cover_result = find_folder_cover(&file, &processor.config.scan_directories, &mut state.folder_covers).await;
    assert!(lyrics_result.is_err(), "unreadable lyrics candidate must fail the listing: {lyrics_result:?}");
    assert!(cover_result.is_err(), "unreadable cover candidate must fail the listing: {cover_result:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_lyrics_candidate_of_second_track_keeps_its_stored_path() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let file_a = track_file(album_dir.join("01 - A.mp3"), 10, 42);
    let file_b = track_file(album_dir.join("02 - B.mp3"), 10, 42);
    tokio::fs::write(&file_a.path, b"fake audio a").await.unwrap();
    tokio::fs::write(&file_b.path, b"fake audio b").await.unwrap();
    // The lyrics candidate of track A is a symlink loop: its
    // stat fails on every runner, privileged or not.
    let lyrics_a = album_dir.join("01 - A.lrc");
    std::os::unix::fs::symlink(&lyrics_a, &lyrics_a).unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();

    let stored_lyrics = lyrics_a.to_string_lossy().into_owned();
    let existing_a = MetadataCacheEntry::new(
        file_a.file_path.clone(),
        10,
        42,
        MediaMetadata::Music(MusicMetadata { lyrics_path: Some(stored_lyrics.clone()), ..MusicMetadata::default() }),
    );
    let existing_b =
        MetadataCacheEntry::new(file_b.file_path.clone(), 10, 42, MediaMetadata::Music(MusicMetadata::default()));
    processor.storage.store(&existing_a).await.unwrap();
    processor.storage.store(&existing_b).await.unwrap();

    let mut state = music_state(false);
    // Track B reads the folder first: the unreadable A candidate
    // is not B's candidate, so B sees a clean listing and stores
    // its own readable lyrics sidecar.
    let lyrics_b = album_dir.join("02 - B.lrc");
    tokio::fs::write(&lyrics_b, b"lyrics b").await.unwrap();
    let action_b = processor.refresh_track_sidecars(&file_b, &existing_b, &mut state).await.unwrap();
    assert_eq!(action_b, ProcessAction::Updated, "B stores its readable sidecar despite the unreadable A candidate");
    let entries_b = processor.get_all_entries().await.unwrap();
    let entry_b = entries_b.iter().find(|entry| entry.file_path == file_b.file_path).expect("entry B");
    let MediaMetadata::Music(music_b) = &entry_b.metadata else { panic!("expected music entry B") };
    assert_eq!(music_b.lyrics_path.as_deref(), Some(lyrics_b.to_string_lossy().as_ref()));
    // Track A must not read that cached omission as absence: its
    // stored lyrics path stays.
    let action_a = processor.refresh_track_sidecars(&file_a, &existing_a, &mut state).await.unwrap();
    assert_eq!(action_a, ProcessAction::Unchanged, "unreadable A candidate keeps the stored entry");
    let entries = processor.get_all_entries().await.unwrap();
    let entry_a = entries.iter().find(|entry| entry.file_path == file_a.file_path).expect("entry A");
    let MediaMetadata::Music(music_a) = &entry_a.metadata else { panic!("expected music entry A") };
    assert_eq!(music_a.lyrics_path.as_deref(), Some(stored_lyrics.as_str()));

    // A full metadata build with the same cached listing keeps
    // the stored path through the same per-track classification.
    let (metadata, _) = processor
        .build_music_metadata(&track_group(file_a), &mut state, None, Some((None, None, Some(stored_lyrics.clone()))))
        .await;
    let MediaMetadata::Music(built) = metadata else { panic!("expected built music metadata") };
    assert_eq!(built.lyrics_path.as_deref(), Some(stored_lyrics.as_str()));
}

#[cfg(unix)]
#[tokio::test]
async fn refresh_applies_folder_cover_when_lyrics_candidate_is_unreadable() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    tokio::fs::write(album_dir.join("cover.jpg"), b"cover bytes").await.unwrap();
    let lyrics_candidate = album_dir.join("01 - Song.lrc");
    std::os::unix::fs::symlink(&lyrics_candidate, &lyrics_candidate).unwrap();
    assert!(tokio::fs::metadata(&lyrics_candidate).await.is_err(), "the loop symlink must fail its stat");
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let stored_lyrics = lyrics_candidate.to_string_lossy().into_owned();
    let existing = MetadataCacheEntry::new(
        file.file_path.clone(),
        10,
        42,
        MediaMetadata::Music(MusicMetadata { lyrics_path: Some(stored_lyrics.clone()), ..MusicMetadata::default() }),
    );
    processor.storage.store(&existing).await.unwrap();
    let mut state = music_state(false);
    let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
    assert_eq!(action, ProcessAction::Updated, "a valid folder cover applies despite the unreadable lyrics candidate");
    let entries = processor.get_all_entries().await.unwrap();
    let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
    assert_eq!(music.cover_path.as_deref(), Some(album_dir.join("cover.jpg").to_string_lossy().as_ref()));
    assert_eq!(music.lyrics_path.as_deref(), Some(stored_lyrics.as_str()), "the stored lyrics path survives");
}

#[cfg(unix)]
#[tokio::test]
async fn refresh_applies_lyrics_when_cover_candidate_is_unreadable() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.lrc"), b"lyrics").await.unwrap();
    let cover_candidate = album_dir.join("cover.jpg");
    std::os::unix::fs::symlink(&cover_candidate, &cover_candidate).unwrap();
    assert!(tokio::fs::metadata(&cover_candidate).await.is_err(), "the loop symlink must fail its stat");
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let stored_cover = album_dir.join("old-cover.jpg").to_string_lossy().into_owned();
    let mut existing = MetadataCacheEntry::new(
        file.file_path.clone(),
        10,
        42,
        MediaMetadata::Music(MusicMetadata {
            cover_path: Some(stored_cover.clone()),
            lyrics_path: Some(album_dir.join("old.lrc").to_string_lossy().into_owned()),
            ..MusicMetadata::default()
        }),
    );
    existing.thumbnail_hash = Some("storedhash".to_string());
    processor.storage.store(&existing).await.unwrap();
    let mut state = music_state(false);
    let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
    assert_eq!(action, ProcessAction::Updated, "a valid lyrics lookup applies despite the unreadable cover candidate");
    let entries = processor.get_all_entries().await.unwrap();
    let MediaMetadata::Music(music) = &entries[0].metadata else { panic!("expected music entry") };
    assert_eq!(music.cover_path.as_deref(), Some(stored_cover.as_str()), "the stored cover survives");
    assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("storedhash"), "the stored thumbnail hash survives");
    assert_eq!(music.lyrics_path.as_deref(), Some(album_dir.join("01 - Song.lrc").to_string_lossy().as_ref()));
}

#[test]
fn follow_symlinks_tie_uses_last_root_like_serving() {
    let make = |follow_symlinks: bool| LibraryScanDirectory {
        enabled: true,
        path: "/media".to_string(),
        name: "media".to_string(),
        content_type: LibraryContentType::Music,
        recursive: true,
        follow_symlinks,
        name_pattern: String::new(),
    };
    let dir = Path::new("/media/album");
    assert!(
        !follow_symlinks_for_directory(&[make(true), make(false)], dir),
        "serving picks the last equally deep root, so discovery must too"
    );
    assert!(follow_symlinks_for_directory(&[make(false), make(true)], dir));
}

#[tokio::test]
async fn refresh_keeps_stored_paths_when_dir_listing_fails() {
    let storage = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(storage.path(), storage.path());
    processor.storage.initialize().await.unwrap();
    let missing_dir = storage.path().join("missing").join("Album");
    let track_path = missing_dir.join("01 - Song.mp3");
    let file = track_file(track_path, 10, 42);
    let stored = MusicMetadata {
        cover_path: Some(missing_dir.join("cover.jpg").to_string_lossy().into_owned()),
        lyrics_path: Some(missing_dir.join("01 - Song.lrc").to_string_lossy().into_owned()),
        ..MusicMetadata::default()
    };
    let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
    processor.storage.store(&existing).await.unwrap();
    let mut state = music_state(false);
    let action = processor.refresh_track_sidecars(&file, &existing, &mut state).await.unwrap();
    assert_eq!(action, ProcessAction::Unchanged);
    let entries = processor.get_all_entries().await.unwrap();
    let MediaMetadata::Music(music) = &entries[0].metadata else {
        panic!("expected music entry");
    };
    assert_eq!(music.cover_path.as_deref(), Some(missing_dir.join("cover.jpg").to_string_lossy().as_ref()));
    assert_eq!(music.lyrics_path.as_deref(), Some(missing_dir.join("01 - Song.lrc").to_string_lossy().as_ref()));
}

#[tokio::test]
async fn no_art_probe_does_not_cache_negative_cover_result() {
    let temp = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(temp.path(), temp.path());
    let album_dir = temp.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let file = track_file(album_dir.join("01 - Song.mp3"), 10, 42);
    let probe = ParsedMusicProbe { has_cover_art: false, ..ParsedMusicProbe::default() };
    let mut state = music_state(false);
    for _ in 0..3 {
        let cover = processor.resolve_music_cover(&file, Some(&probe), &mut state, None).await;
        assert_eq!(cover, (None, None));
    }
    assert_eq!(state.cover_hashes.get(&album_dir), None, "a no-art probe is a per-track result only");
    assert!(!state.cover_attempts.contains_key(&album_dir));
}

#[tokio::test]
async fn track_with_art_after_no_art_track_in_same_album_gets_extracted() {
    let temp = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(temp.path(), temp.path());
    let album_dir = temp.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let first_file = track_file(album_dir.join("01 - Song.mp3"), 10, 42);
    let second_file = track_file(album_dir.join("02 - Song.mp3"), 10, 42);
    let no_art = ParsedMusicProbe { has_cover_art: false, ..ParsedMusicProbe::default() };
    let with_art = ParsedMusicProbe { has_cover_art: true, ..ParsedMusicProbe::default() };
    let mut state = music_state(false);
    state.ffmpeg_available = Some(false);
    let first_cover = processor.resolve_music_cover(&first_file, Some(&no_art), &mut state, None).await;
    assert_eq!(first_cover, (None, None));
    assert_eq!(state.cover_hashes.get(&album_dir), None, "first track without art caches nothing for the album");
    let second_cover = processor.resolve_music_cover(&second_file, Some(&with_art), &mut state, None).await;
    assert_eq!(second_cover, (None, None), "extraction fails without ffmpeg in this fixture");
    assert_eq!(
        state.cover_attempts.get(&album_dir),
        Some(&1),
        "second track with art reaches extraction instead of a cached negative result"
    );
}

#[tokio::test]
async fn incomplete_rebuild_keeps_stored_sidecars_when_listing_fails() {
    let storage = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(storage.path(), storage.path());
    processor.storage.initialize().await.unwrap();
    let missing_dir = storage.path().join("missing").join("Album");
    let track_path = missing_dir.join("01 - Song.mp3");
    let file = track_file(track_path, 10, 42);
    let stored_cover = missing_dir.join("cover.jpg").to_string_lossy().into_owned();
    let stored_lyrics = missing_dir.join("01 - Song.lrc").to_string_lossy().into_owned();
    let stored = MusicMetadata {
        cover_path: Some(stored_cover.clone()),
        lyrics_path: Some(stored_lyrics.clone()),
        probe_incomplete: true,
        ..MusicMetadata::default()
    };
    let mut existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
    existing.thumbnail_hash = Some("storedhash".to_string());
    processor.storage.store(&existing).await.unwrap();
    let existing_map: HashMap<String, Vec<MetadataCacheEntry>> =
        HashMap::from([(file.file_path.clone(), vec![existing])]);
    let mut state = music_state(true);
    let action = processor
        .process_track(&track_group(file), &existing_map, false, &mut state, &[], &mut ScanUuidClaims::default(), &[])
        .await
        .unwrap();
    assert_eq!(action, ProcessAction::Updated);
    let entries = processor.get_all_entries().await.unwrap();
    let MediaMetadata::Music(music) = &entries[0].metadata else {
        panic!("expected music entry");
    };
    assert_eq!(music.cover_path.as_deref(), Some(stored_cover.as_str()));
    assert_eq!(music.lyrics_path.as_deref(), Some(stored_lyrics.as_str()));
    assert_eq!(entries[0].thumbnail_hash.as_deref(), Some("storedhash"));
}

#[tokio::test]
async fn embedded_fallback_checks_attempt_cap_before_probing() {
    let temp = tempfile::tempdir().unwrap();
    let processor = music_scan_processor(temp.path(), temp.path());
    processor.storage.initialize().await.unwrap();
    let album_dir = temp.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let file = track_file(track_path, 10, 42);
    let mut state = music_state(true);
    state.cover_attempts.insert(album_dir.clone(), 3);
    let cover = processor.embedded_cover_fallback(&file, &mut state).await;
    assert_eq!(cover, (None, None));
    assert_eq!(state.cover_hashes.get(&album_dir), Some(&None), "exhausted attempts cache a negative result");
}

#[tokio::test]
async fn failed_dir_listing_is_cached_for_the_scan() {
    let temp = tempfile::tempdir().unwrap();
    let missing_dir = temp.path().join("missing").join("Album");
    let file = track_file(missing_dir.join("01 - Song.mp3"), 10, 42);
    let mut state = music_state(false);
    let first = find_track_lyrics_path(&file, &[], &mut state).await;
    assert!(first.is_err());
    assert!(state.folder_listings.contains_key(&(missing_dir.clone(), false)), "failed listing caches as unknown");
    let second = find_track_lyrics_path(&file, &[], &mut state).await;
    assert!(second.is_err());
}

#[tokio::test]
async fn failed_folder_cover_listing_is_cached_for_the_scan() {
    let temp = tempfile::tempdir().unwrap();
    let missing_dir = temp.path().join("missing").join("Album");
    let mut cache = HashMap::new();
    let first = find_folder_cover(&track_file(missing_dir.join("01 - Song.mp3"), 10, 42), &[], &mut cache).await;
    assert!(first.is_err());
    assert!(!cache.is_empty(), "failed cover listing caches as unknown");
    let second = find_folder_cover(&track_file(missing_dir.join("02 - Two.mp3"), 10, 42), &[], &mut cache).await;
    assert!(second.is_err());
}

#[test]
fn extracted_cover_size_limit_is_ten_mebibytes() {
    assert!(cover_output_acceptable(0));
    assert!(cover_output_acceptable(MAX_EXTRACTED_COVER_BYTES));
    assert!(!cover_output_acceptable(MAX_EXTRACTED_COVER_BYTES + 1));
    assert_eq!(MAX_EXTRACTED_COVER_BYTES, 10 * 1024 * 1024);
}

#[test]
fn orphan_sweep_runs_for_extracted_covers_without_thumbnail_feature() {
    assert!(!orphan_thumbnail_sweep_needed(false, false));
    assert!(orphan_thumbnail_sweep_needed(true, false));
    assert!(orphan_thumbnail_sweep_needed(false, true));
    assert!(orphan_thumbnail_sweep_needed(true, true));
}
