use super::*;

#[tokio::test]
async fn scan_music_folder_layout_derives_names_and_finds_folder_cover() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album (2001)");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    tokio::fs::write(album_dir.join("03 - Song Name.mp3"), b"fake audio").await.unwrap();
    tokio::fs::write(album_dir.join("cover.jpg"), b"cover bytes").await.unwrap();

    let music = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(music.len(), 1);
    let track = &music[0];
    assert_eq!(track.artist, "Artist");
    assert_eq!(track.album, "Album");
    assert_eq!(track.title, "Song Name");
    assert_eq!(track.track, Some(3));
    assert_eq!(track.disc, None);
    assert_eq!(track.year, Some(2001));
    assert_eq!(track.suffix, "mp3");
    assert_eq!(track.content_type, "audio/mpeg");
    assert_eq!(track.album_artist.as_deref(), Some("Artist"));
    assert_eq!(track.artists, vec!["Artist".to_string()]);
    assert_eq!(track.album_artists, vec!["Artist".to_string()]);
    assert_eq!(track.size_bytes, 10);
    assert_eq!(
        track.cover_path.as_deref().map(|path| path.ends_with("cover.jpg")),
        Some(true),
        "cover_path: {:?}",
        track.cover_path
    );
}

#[tokio::test]
async fn scan_music_file_in_scan_root_uses_unknown_artist_and_album() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    tokio::fs::write(music_root.path().join("Plain Song.mp3"), b"fake audio").await.unwrap();

    let music = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(music.len(), 1);
    assert_eq!(music[0].artist, "Unknown Artist");
    assert_eq!(music[0].album, "Unknown Album");
    assert_eq!(music[0].title, "Plain Song");
    assert_eq!(music[0].track, None);
    assert_eq!(music[0].cover_path, None);
}

#[tokio::test]
async fn scan_music_disc_folder_uses_parent_album() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let disc_dir = music_root.path().join("Artist").join("Album").join("CD2");
    tokio::fs::create_dir_all(&disc_dir).await.unwrap();
    tokio::fs::write(disc_dir.join("01 - Song.flac"), b"fake audio").await.unwrap();
    tokio::fs::write(music_root.path().join("Artist").join("Album").join("front.png"), b"cover").await.unwrap();

    let music = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(music.len(), 1);
    assert_eq!(music[0].artist, "Artist");
    assert_eq!(music[0].album, "Album");
    assert_eq!(music[0].disc, Some(2));
    assert_eq!(music[0].title, "Song");
    assert_eq!(music[0].suffix, "flac");
    assert_eq!(music[0].content_type, "audio/flac");
    assert_eq!(music[0].cover_path.as_deref().map(|path| path.ends_with("front.png")), Some(true));
}

#[tokio::test]
async fn scan_music_finds_lyrics_sidecar_case_insensitively() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.mp3"), b"fake audio").await.unwrap();
    tokio::fs::write(album_dir.join("01 - Song.LRC"), b"[00:01.00] words").await.unwrap();
    tokio::fs::write(album_dir.join("02 - Other.lrc"), b"[00:01.00] other").await.unwrap();

    let music = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(music.len(), 1);
    assert_eq!(
        music[0].lyrics_path.as_deref().map(|path| path.ends_with("01 - Song.LRC")),
        Some(true),
        "lyrics_path: {:?}",
        music[0].lyrics_path
    );
    assert_eq!(music[0].lyrics, None);
}

#[tokio::test]
async fn scan_music_keeps_created_on_update() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();

    let first = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(first.len(), 1);
    let created = first[0].created;
    assert!(created > 0);

    tokio::fs::write(&track_path, b"changed fake audio bytes").await.unwrap();
    let second = scanned_music(storage.path(), music_root.path()).await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].created, created);
}

#[tokio::test]
async fn scan_music_pattern_albumartist_populates_album_artist_when_artist_also_captured() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    tokio::fs::write(album_dir.join("Track Artist - Song.mp3"), b"fake audio").await.unwrap();

    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![LibraryScanDirectoryDto {
            path: music_root.path().to_string_lossy().into_owned(),
            content_type: LibraryContentType::Music,
            name_pattern: "{albumartist}/{album}/{artist} - {title}".to_string(),
            ..LibraryScanDirectoryDto::default()
        }],
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
    let result = processor.scan(false).await.unwrap();
    assert_eq!(result.errors, 0);
    let entries = processor.get_all_entries().await.unwrap();
    let music: Vec<MusicMetadata> = entries
        .into_iter()
        .filter_map(|entry| match entry.metadata {
            MediaMetadata::Music(music) => Some(music),
            _ => None,
        })
        .collect();
    assert_eq!(music.len(), 1);
    assert_eq!(music[0].artist, "Track Artist");
    assert_eq!(music[0].album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(music[0].album_artists, vec!["Various Artists".to_string()]);
    assert_eq!(music[0].album, "Soundtrack");
    assert_eq!(music[0].title, "Song");
}

#[tokio::test]
async fn build_music_metadata_uses_pattern_albumartist_when_tag_album_artist_is_inferred() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Track Artist - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = ScannedMediaFile {
        relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
        name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
        ..track_file(track_path, 10, 42)
    };
    let group = MediaGroup::Track {
        file,
        artist: "Track Artist".to_string(),
        album_artist: Some("Various Artists".to_string()),
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: None,
        disc: None,
        year: None,
    };
    let mut state = music_state(false);

    // Tagged file with artist only (parse_music_probe sets album_artist = artist).
    let inferred_probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {"title": "Song", "artist": "Track Artist", "album": "Soundtrack"}},
        "streams": []
    }));
    let (MediaMetadata::Music(built), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&inferred_probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(built.artist, "Track Artist");
    assert_eq!(built.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(built.album_artists, vec!["Various Artists".to_string()]);

    // Explicit album_artist tag (or mb_album_artist_id) must still win over pattern.
    let explicit_probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {
            "title": "Song",
            "artist": "Track Artist",
            "album_artist": "Explicit Album Artist",
            "album": "Soundtrack"
        }},
        "streams": []
    }));
    let (MediaMetadata::Music(explicit), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&explicit_probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(explicit.album_artist.as_deref(), Some("Explicit Album Artist"));
    assert_eq!(explicit.album_artists, vec!["Explicit Album Artist".to_string()]);

    // Same-name album_artist backed by mb_album_artist_id is explicit, not inferred.
    let mb_probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {
            "title": "Song",
            "artist": "Track Artist",
            "album_artist": "Track Artist",
            "musicbrainz_albumartistid": "mb-aa-1",
            "album": "Soundtrack"
        }},
        "streams": []
    }));
    let (MediaMetadata::Music(with_mb), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&mb_probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(with_mb.album_artist.as_deref(), Some("Track Artist"));
    assert_eq!(with_mb.album_artists, vec!["Track Artist".to_string()]);
}

#[tokio::test]
async fn pattern_albumartist_does_not_override_explicit_multi_value_albumartists_tag() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Track Artist - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = ScannedMediaFile {
        relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
        name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
        ..track_file(track_path, 10, 42)
    };
    let group = MediaGroup::Track {
        file,
        artist: "Track Artist".to_string(),
        album_artist: Some("Various Artists".to_string()),
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: None,
        disc: None,
        year: None,
    };
    let mut state = music_state(false);

    // Only a multi-valued ALBUMARTISTS tag: no singular album
    // artist tag and no artist tag. The pattern must not replace
    // the explicit list.
    let probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {"title": "Song", "albumartists": "Album Artist One; Album Artist Two"}},
        "streams": []
    }));
    let (MediaMetadata::Music(built), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(built.album_artists, vec!["Album Artist One".to_string(), "Album Artist Two".to_string()]);
    assert_eq!(built.album_artist.as_deref(), Some("Album Artist One"));

    // A MusicBrainz album artist id with no album artist tags
    // also blocks the pattern shortcut.
    let mb_probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {"title": "Song", "musicbrainz_albumartistid": "mb-aa-1"}},
        "streams": []
    }));
    let (MediaMetadata::Music(with_mb), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&mb_probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(with_mb.album_artist.as_deref(), Some("Track Artist"));
    assert_eq!(with_mb.album_artists, vec!["Track Artist".to_string()]);
    assert_eq!(with_mb.mb_album_artist_id.as_deref(), Some("mb-aa-1"));
}

#[tokio::test]
async fn explicit_same_name_album_artist_tag_wins_over_the_pattern() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Track Artist - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = ScannedMediaFile {
        relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
        name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
        ..track_file(track_path, 10, 42)
    };
    let group = MediaGroup::Track {
        file,
        artist: "Track Artist".to_string(),
        album_artist: Some("Various Artists".to_string()),
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: None,
        disc: None,
        year: None,
    };
    let mut state = music_state(false);
    let probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {
            "title": "Song",
            "artist": "Track Artist",
            "album_artist": "Track Artist",
            "album": "Soundtrack"
        }},
        "streams": []
    }));
    let (MediaMetadata::Music(built), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(
        built.album_artist.as_deref(),
        Some("Track Artist"),
        "an explicit same-name album artist tag must win over the pattern"
    );
    assert_eq!(built.album_artists, vec!["Track Artist".to_string()]);
}

#[tokio::test]
async fn list_only_album_artists_supply_the_primary_scalar() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Track Artist - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = ScannedMediaFile {
        relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
        name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
        ..track_file(track_path, 10, 42)
    };
    let group = MediaGroup::Track {
        file,
        artist: "Track Artist".to_string(),
        album_artist: Some("Various Artists".to_string()),
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: None,
        disc: None,
        year: None,
    };
    let mut state = music_state(false);
    let probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {"title": "Song", "albumartists": "Album Artist One; Album Artist Two"}},
        "streams": []
    }));
    let (MediaMetadata::Music(built), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(built.album_artists, vec!["Album Artist One".to_string(), "Album Artist Two".to_string()]);
    assert_eq!(built.album_artist.as_deref(), Some("Album Artist One"), "the list primary is the scalar album artist");
}

#[tokio::test]
async fn tagged_values_equal_to_derived_report_the_tag_source() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Various Artists").join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Track Artist - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = ScannedMediaFile {
        relative_folders: vec!["Various Artists".to_string(), "Soundtrack".to_string()],
        name_pattern: Some("{albumartist}/{album}/{artist} - {title}".to_string()),
        ..track_file(track_path, 10, 42)
    };
    let group = MediaGroup::Track {
        file,
        artist: "Track Artist".to_string(),
        album_artist: Some("Various Artists".to_string()),
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: Some(7),
        disc: None,
        year: None,
    };
    let mut state = music_state(false);
    let probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {"title": "Song", "album": "Soundtrack", "track": "7"}},
        "streams": []
    }));
    let (MediaMetadata::Music(built), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
    else {
        panic!("expected music metadata");
    };
    let derived = DerivedMusicNames {
        artist: "Track Artist".to_string(),
        album_artist: Some("Various Artists".to_string()),
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: Some(7),
        disc: None,
        year: None,
    };
    let effective = crate::library::effective_metadata(&built, &derived, None);
    assert_eq!(effective.title_source, "tag");
    assert_eq!(effective.album_source, "tag");
    assert_eq!(effective.track_source, "tag");
}

#[tokio::test]
async fn folder_decision_preserves_an_explicit_album_equal_to_the_folder_name() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Soundtrack");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    let file = ScannedMediaFile {
        relative_folders: vec!["Soundtrack".to_string()],
        name_pattern: None,
        ..track_file(track_path, 10, 42)
    };
    let group = MediaGroup::Track {
        file,
        artist: crate::library::UNKNOWN_ARTIST.to_string(),
        album_artist: None,
        album: "Soundtrack".to_string(),
        title: "Song".to_string(),
        track: None,
        disc: None,
        year: None,
    };
    let mut state = music_state(false);
    let probe = parse_music_probe(&serde_json::json!({
        "format": {"tags": {"title": "Song", "album": "Soundtrack"}},
        "streams": []
    }));
    let (MediaMetadata::Music(mut built), _) =
        processor.build_music_metadata_with_probe(&group, &mut state, None, None, Some(&probe)).await
    else {
        panic!("expected music metadata");
    };
    assert_eq!(built.album, "Soundtrack");
    let decision = crate::library::FolderDecision {
        role: crate::library::FolderRole::Artist,
        artist: Some("Dario Moreno".to_string()),
        track_albums: std::collections::BTreeMap::new(),
        fingerprint: "fp".to_string(),
        updated_at: 1,
    };
    crate::library::apply_folder_decision(&mut built, &["Soundtrack".to_string()], "Song.mp3", &decision);
    assert_eq!(
        built.album, "Soundtrack",
        "an explicit album tag must survive a folder decision even when it equals the folder name"
    );
    assert_eq!(built.artist, "Dario Moreno");
}

#[tokio::test]
async fn incomplete_probe_entry_is_rebuilt_when_probing_available() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let mut state = music_state(false);
    let first = processor
        .process_track(
            &track_group(file.clone()),
            &HashMap::new(),
            false,
            &mut state,
            &[],
            &mut ScanUuidClaims::default(),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(first, ProcessAction::Added);
    let loaded = processor.get_all_entries().await.unwrap();
    assert_eq!(loaded.len(), 1);
    match &loaded[0].metadata {
        MediaMetadata::Music(music) => assert!(music.probe_incomplete),
        _ => panic!("expected music entry"),
    }
    let mut existing_map: HashMap<String, Vec<MetadataCacheEntry>> = HashMap::new();
    for entry in &loaded {
        existing_map.entry(entry.file_path.clone()).or_default().push(entry.clone());
    }
    let mut probing_state = music_state(true);
    let second = processor
        .process_track(
            &track_group(file),
            &existing_map,
            false,
            &mut probing_state,
            &[],
            &mut ScanUuidClaims::default(),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(second, ProcessAction::Updated);
    let reloaded = processor.get_all_entries().await.unwrap();
    match &reloaded[0].metadata {
        // The probe of the fake audio file fails, so the entry
        // stays incomplete and the next scan retries the probe.
        MediaMetadata::Music(music) => assert!(music.probe_incomplete),
        _ => panic!("expected music entry"),
    }
}

#[tokio::test]
async fn probed_entry_without_tags_is_not_reprobed() {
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
        source: MetadataSource::FilenameParsed,
        derivation_root: processor.derivation_context(&file.file_path),
        ..MusicMetadata::default()
    };
    let existing = MetadataCacheEntry::new(file.file_path.clone(), 10, 42, MediaMetadata::Music(stored));
    processor.storage.store(&existing).await.unwrap();
    let existing_map: HashMap<String, Vec<MetadataCacheEntry>> =
        HashMap::from([(file.file_path.clone(), vec![existing])]);
    let mut state = music_state(true);
    let action = processor
        .process_track(&track_group(file), &existing_map, false, &mut state, &[], &mut ScanUuidClaims::default(), &[])
        .await
        .unwrap();
    assert_eq!(action, ProcessAction::Unchanged);
}

#[test]
fn old_entry_without_probe_field_reads_as_probed() {
    let mut value = serde_json::to_value(MusicMetadata::default()).unwrap();
    if let serde_json::Value::Object(map) = &mut value {
        map.remove("probe_incomplete");
    }
    let parsed: MusicMetadata = serde_json::from_value(value).unwrap();
    assert!(!parsed.probe_incomplete);
    let incomplete = MusicMetadata { probe_incomplete: true, ..MusicMetadata::default() };
    let roundtrip: MusicMetadata = serde_json::from_value(serde_json::to_value(&incomplete).unwrap()).unwrap();
    assert!(roundtrip.probe_incomplete);
}

#[tokio::test]
async fn failed_probe_is_recorded_incomplete_for_retry() {
    let storage = tempfile::tempdir().unwrap();
    let music_root = tempfile::tempdir().unwrap();
    let album_dir = music_root.path().join("Artist").join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("01 - Song.mp3");
    tokio::fs::write(&track_path, b"fake audio").await.unwrap();
    let processor = music_scan_processor(storage.path(), music_root.path());
    processor.storage.initialize().await.unwrap();
    let file = track_file(track_path, 10, 42);
    let mut state = music_state(true);
    processor
        .process_track(&track_group(file), &HashMap::new(), false, &mut state, &[], &mut ScanUuidClaims::default(), &[])
        .await
        .unwrap();
    let loaded = processor.get_all_entries().await.unwrap();
    assert_eq!(loaded.len(), 1);
    match &loaded[0].metadata {
        MediaMetadata::Music(music) => {
            assert!(music.probe_incomplete, "a failed probe reads as incomplete for the next scan");
        }
        _ => panic!("expected music entry"),
    }
}

#[test]
fn explicit_album_artist_list_wins_over_scalar_for_the_primary_credit() {
    let tags = MusicTags {
        artist: Some("Track Artist".to_string()),
        album_artist: Some("Scalar Album Artist".to_string()),
        album_artists: vec!["List Album Artist".to_string(), "Second Album Artist".to_string()],
        album_artist_explicit: true,
        album_artists_explicit: true,
        ..MusicTags::default()
    };
    let derived = DerivedMusicNames {
        artist: "Derived Artist".to_string(),
        album_artist: Some("Derived Album Artist".to_string()),
        album: "Derived Album".to_string(),
        title: "Derived Title".to_string(),
        track: None,
        disc: None,
        year: None,
    };
    let (_display_artist, album_artist, _artists, album_artists, _used_derived, _artist_tagged, _album_tagged) =
        LibraryProcessor::resolve_music_artists(Some(&tags), &derived);
    assert_eq!(album_artists, vec!["List Album Artist".to_string(), "Second Album Artist".to_string()]);
    assert_eq!(album_artist, "List Album Artist");
    assert_eq!(album_artist, album_artists[0]);
}
