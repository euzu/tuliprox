use super::*;

#[tokio::test]
async fn extension_reclassification_rebuilds_an_unchanged_movie_entry() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    // mp4 starts in the audio list: the file catalogs as music.
    let audio_first = make(&["mkv"], &["mp4"]);
    audio_first.scan(false).await.expect("audio-first scan");
    let initial = audio_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let music_uuid = initial[0].uuid.clone();

    // mp4 moves to the VOD list. The fingerprint change marks
    // the root for reclassification: the unchanged file skips
    // the shortcut and its music row re-derives in place as a
    // movie under the same uuid, with no leftover row.
    let video_now = make(&["mp4", "mkv"], &["mp3"]);
    let result = video_now.scan(false).await.expect("reclassified scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
    let entries = video_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, music_uuid);
    let MediaMetadata::Movie(movie) = &entries[0].metadata else { panic!("expected movie entry") };
    assert_eq!(movie.title, "Clip");
    let movie_uuid = entries[0].uuid.clone();
    let root_key = media_root.path().to_string_lossy().into_owned();
    assert_eq!(
        video_now.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&video_now.config, &video_now.config.scan_directories[0])),
        "a complete reclassification scan stores the new fingerprint"
    );

    // A second scan with unchanged config takes the fast path: no
    // rebuild, no rewrite, same uuid.
    let again = make(&["mp4", "mkv"], &["mp3"]);
    let result = again.scan(false).await.expect("unchanged-config scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
    let entries = again.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, movie_uuid);
}

#[tokio::test]
async fn extension_reclassification_rebuilds_an_unchanged_series_entry() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let episode_path = media_root.path().join("Show.S01E01.mkv");
    tokio::fs::write(&episode_path, b"fake episode").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let audio_first = make(&["mp4"], &["mkv"]);
    audio_first.scan(false).await.expect("audio-first scan");
    assert_eq!(catalog_kinds_of(&audio_first.get_all_entries().await.unwrap()), vec!["music"]);

    let video_now = make(&["mkv"], &["mp3"]);
    let result = video_now.scan(false).await.expect("reclassified scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
    let entries = video_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
    let episodes = series.episodes.as_ref().expect("series episodes");
    assert_eq!(episodes.len(), 1);
    assert_eq!(episodes[0].file_path, episode_path.to_string_lossy().into_owned());

    // Unchanged config again: the fast path, no rebuild.
    let again = make(&["mkv"], &["mp3"]);
    let result = again.scan(false).await.expect("unchanged-config scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
    assert_eq!(catalog_kinds_of(&again.get_all_entries().await.unwrap()), vec!["series"]);
}

#[tokio::test]
async fn extension_reclassification_of_two_episodes_removes_both_music_rows() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let first_path = media_root.path().join("Show.S01E01.mkv");
    let second_path = media_root.path().join("Show.S01E02.mkv");
    tokio::fs::write(&first_path, b"fake episode one").await.unwrap();
    tokio::fs::write(&second_path, b"fake episode two").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    // Both episodes catalog as per-file music rows first.
    let audio_first = make(&["mp4"], &["mkv"]);
    audio_first.scan(false).await.expect("audio-first scan");
    assert_eq!(catalog_kinds_of(&audio_first.get_all_entries().await.unwrap()), vec!["music", "music"]);

    // The reclassification catalogs the episodes as one series
    // row; the reconcile step removes both per-file music rows
    // after the series row stands written.
    let video_now = make(&["mkv"], &["mp3"]);
    let result = video_now.scan(false).await.expect("reclassified scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
    let entries = video_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    let MediaMetadata::Series(series) = &entries[0].metadata else { panic!("expected series entry") };
    let episodes = series.episodes.as_ref().expect("series episodes");
    assert_eq!(episodes.len(), 2);
    let mut episode_paths: Vec<String> = episodes.iter().map(|episode| episode.file_path.clone()).collect();
    episode_paths.sort();
    let mut expected = vec![first_path.to_string_lossy().into_owned(), second_path.to_string_lossy().into_owned()];
    expected.sort();
    assert_eq!(episode_paths, expected);
}

#[tokio::test]
async fn extension_reclassification_rebuilds_an_unchanged_music_entry() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    let video_first = make(&["mkv"], &["mp3"]);
    video_first.scan(false).await.expect("video-first scan");
    assert_eq!(catalog_kinds_of(&video_first.get_all_entries().await.unwrap()), vec!["movie"]);

    let audio_now = make(&["mp4"], &["mkv"]);
    let result = audio_now.scan(false).await.expect("reclassified scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
    assert_eq!(catalog_kinds_of(&audio_now.get_all_entries().await.unwrap()), vec!["music"]);

    // Unchanged config again: no rebuild. The fake track only
    // rebuilds when its probe stays incomplete (ffprobe present).
    let can_probe = FfmpegExecutor::new().check_ffprobe_availability().await;
    let again = make(&["mp4"], &["mkv"]);
    let result = again.scan(false).await.expect("unchanged-config scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, usize::from(can_probe), 0));
    assert_eq!(catalog_kinds_of(&again.get_all_entries().await.unwrap()), vec!["music"]);
}

#[tokio::test]
async fn music_naming_pattern_edit_does_not_reclassify_video_on_a_video_only_scan() {
    use shared::model::InputType;
    use std::sync::Arc;
    use tuliprox_core::model::ConfigInput;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
    let root_path = media_root.path().to_string_lossy().into_owned();
    let make = |pattern: &str, video_only: bool| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![LibraryScanDirectoryDto {
                path: root_path.clone(),
                name: "media".to_string(),
                content_type: LibraryContentType::Auto,
                name_pattern: pattern.to_string(),
                ..LibraryScanDirectoryDto::default()
            }],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        let mut processor =
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap());
        if video_only {
            let input = Arc::new(ConfigInput {
                name: Arc::from("video"),
                input_type: InputType::Library,
                enabled: true,
                ..ConfigInput::default()
            });
            processor = processor.with_scan_inputs(&[input]);
        }
        processor
    };

    // A both-kinds scan stores the classification fingerprint.
    let first = make("", false);
    let result = first.scan(false).await.expect("first scan");
    assert_eq!((result.files_added, result.files_updated, result.errors), (1, 0, 0));

    // A music naming pattern edit must not reprocess the movie on
    // video-only scans, however often they repeat while the music
    // side stays unconsumed and the fingerprint cannot advance.
    for _ in 0..2 {
        let renamed = make("{artist}/{title}", true);
        let result = renamed.scan(false).await.expect("pattern-only edit video-only scan");
        assert_eq!(
            (result.files_added, result.files_updated, result.files_removed, result.errors),
            (0, 0, 0, 0),
            "a music naming pattern edit must not reprocess unchanged movies on a video-only scan"
        );
    }
    assert_eq!(catalog_kinds_of(&make("{artist}/{title}", true).get_all_entries().await.unwrap()), vec!["movie"]);
}

#[tokio::test]
async fn disabling_the_winning_root_rederives_unchanged_tracks() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let album_dir = media_root.path().join("Album");
    tokio::fs::create_dir_all(&album_dir).await.unwrap();
    let track_path = album_dir.join("Song.wav");
    let rendered = std::process::Command::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1", "-c:a", "pcm_s16le"])
        .arg(&track_path)
        .output();
    let rendered = match rendered {
        Ok(output) if output.status.success() && track_path.exists() => output,
        _ => return,
    };
    let _ = rendered;
    let root_path = media_root.path().to_string_lossy().into_owned();
    let album_root = album_dir.to_string_lossy().into_owned();
    let make = |deep_enabled: bool| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["wav".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: root_path.clone(),
                    name: "shallow".to_string(),
                    content_type: LibraryContentType::Music,
                    enabled: true,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: album_root.clone(),
                    name: "deep".to_string(),
                    content_type: LibraryContentType::Music,
                    enabled: deep_enabled,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };
    let music_album = |entries: &[MetadataCacheEntry]| -> String {
        entries
            .iter()
            .find_map(|entry| match &entry.metadata {
                MediaMetadata::Music(music) => Some(music.album.clone()),
                _ => None,
            })
            .expect("music entry")
    };

    let both = make(true);
    let result = both.scan(false).await.expect("both roots scan");
    assert_eq!((result.files_added, result.errors), (1, 0));
    assert_eq!(music_album(&both.get_all_entries().await.unwrap()), crate::library::UNKNOWN_ALBUM);

    let shallow_only = make(false);
    let result = shallow_only.scan(false).await.expect("deep root disabled scan");
    assert_eq!(result.errors, 0);
    assert_eq!(
        music_album(&shallow_only.get_all_entries().await.unwrap()),
        "Album",
        "the track must re-derive from the root that now wins"
    );
}

#[tokio::test]
async fn movie_failure_keeps_only_the_movie_root_fingerprint() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Song.mp3"), b"fake audio").await.unwrap();
    tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
    let root_path = media_root.path().to_string_lossy().into_owned();
    let make = |audio: &[&str], fallback: bool| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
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

    let first = make(&["mp3"], true);
    let initial_result = first.scan(false).await.expect("first scan");
    assert_eq!(initial_result.errors, 0);
    assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie", "music"]);
    let before = first.storage.load_scan_fingerprints().await;
    let music_key = fingerprint_key(&root_path, "music");
    let movie_key = fingerprint_key(&root_path, "movie");
    assert!(before.contains_key(&music_key), "music fingerprint stored: {before:?}");
    assert!(before.contains_key(&movie_key), "movie fingerprint stored: {before:?}");

    // The audio list changes, and a new video cannot resolve its
    // metadata without the filename fallback. The scanner never
    // offers the video to the music directory, so only the movie
    // root stays incomplete.
    tokio::fs::write(media_root.path().join("New Clip.mkv"), b"fake new clip").await.unwrap();
    let second = make(&["mp3", "flac"], false);
    let result = second.scan(false).await.expect("second scan");
    assert!(result.errors >= 1, "the new video fails metadata resolution: {result:?}");
    assert_eq!(catalog_kinds_of(&second.get_all_entries().await.unwrap()), vec!["movie", "music"]);
    let after = second.storage.load_scan_fingerprints().await;
    assert_eq!(
        after.get(&music_key),
        Some(&classification_fingerprint(&second.config, &second.config.scan_directories[0])),
        "the music root fingerprint advances despite the movie failure"
    );
    assert_ne!(after.get(&music_key), before.get(&music_key));
    assert_eq!(after.get(&movie_key), before.get(&movie_key), "the movie root fingerprint stays");
}

#[tokio::test]
async fn failed_movie_over_series_keeps_every_series_root_fingerprint() {
    let storage = tempfile::tempdir().unwrap();
    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let episode_a = root_a.path().join("Show.S01E01.mkv");
    let episode_b = root_b.path().join("Show.S01E02.mkv");
    tokio::fs::write(&episode_a, b"fake episode one").await.unwrap();
    tokio::fs::write(&episode_b, b"fake episode two").await.unwrap();
    let key_a = root_a.path().to_string_lossy().into_owned();
    let key_b = root_b.path().to_string_lossy().into_owned();
    let make = |audio: &[&str], a_type: LibraryContentType, fallback: bool| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: key_a.clone(),
                    name: "a".to_string(),
                    content_type: a_type,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: key_b.clone(),
                    name: "b".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: fallback, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let first = make(&["mp3"], LibraryContentType::Auto, true);
    assert_eq!(first.scan(false).await.expect("initial scan").errors, 0);
    let initial = first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["series"]);
    let mut both = vec![episode_a.to_string_lossy().into_owned(), episode_b.to_string_lossy().into_owned()];
    both.sort();
    assert_eq!(series_episode_paths(&initial[0]), both);
    let before_a = classification_fingerprint(&first.config, &first.config.scan_directories[0]);
    let before_b = classification_fingerprint(&first.config, &first.config.scan_directories[1]);
    let before = first.storage.load_scan_fingerprints().await;
    assert_eq!(before.get(&key_a), Some(&before_a));
    assert_eq!(before.get(&key_b), Some(&before_b));

    // Episode B leaves the disk and root A becomes a movie root.
    // The audio list change moves every fingerprint, and movie
    // resolution fails without the filename fallback, so the
    // series row stays unresolved in both roots.
    tokio::fs::remove_file(&episode_b).await.unwrap();
    let second = make(&["mp3", "flac"], LibraryContentType::Movie, false);
    let result = second.scan(false).await.expect("failed movie scan");
    assert!(result.errors >= 1, "movie resolution fails: {result:?}");
    let entries = second.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(series_episode_paths(&entries[0]), both);
    let after = second.storage.load_scan_fingerprints().await;
    assert_eq!(after.get(&key_a), Some(&before_a), "root A keeps its old fingerprint");
    assert_eq!(after.get(&key_b), Some(&before_b), "root B keeps its old fingerprint");
    assert_ne!(
        after.get(&key_b),
        Some(&classification_fingerprint(&second.config, &second.config.scan_directories[1])),
        "root B does not advance to the new fingerprint"
    );
}

#[test]
fn classification_fingerprint_includes_name_pattern() {
    let make_config = |pattern: &str| {
        LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![LibraryScanDirectoryDto {
                path: "/music".to_string(),
                name: "music".to_string(),
                name_pattern: pattern.to_string(),
                ..LibraryScanDirectoryDto::default()
            }],
            ..LibraryConfigDto::default()
        })
    };
    let empty_config = make_config("");
    let empty = classification_fingerprint(&empty_config, &empty_config.scan_directories[0]);
    let patterned_config = make_config("{artist}/{title}");
    let patterned = classification_fingerprint(&patterned_config, &patterned_config.scan_directories[0]);
    assert_ne!(patterned, empty, "a name_pattern change must change the classification fingerprint");
    let padded_config = make_config("  {artist}/{title}  ");
    assert_eq!(
        classification_fingerprint(&padded_config, &padded_config.scan_directories[0]),
        patterned,
        "surrounding whitespace in name_pattern does not change the fingerprint"
    );
}

#[tokio::test]
async fn failed_new_movie_lets_unrelated_root_advance() {
    let storage = tempfile::tempdir().unwrap();
    let movie_root = tempfile::tempdir().unwrap();
    let other_root = tempfile::tempdir().unwrap();
    tokio::fs::write(movie_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
    tokio::fs::write(other_root.path().join("Song.mp3"), b"fake audio").await.unwrap();
    let movie_key = movie_root.path().to_string_lossy().into_owned();
    let other_key = other_root.path().to_string_lossy().into_owned();
    let make = |audio: &[&str], fallback: bool| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: movie_key.clone(),
                    name: "movie".to_string(),
                    content_type: LibraryContentType::Movie,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: other_key.clone(),
                    name: "other".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: fallback, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let first = make(&["mp3"], true);
    assert_eq!(first.scan(false).await.expect("initial scan").errors, 0);
    assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie", "music"]);
    let before_movie = classification_fingerprint(&first.config, &first.config.scan_directories[0]);
    let before_other = classification_fingerprint(&first.config, &first.config.scan_directories[1]);
    let before = first.storage.load_scan_fingerprints().await;
    assert_eq!(before.get(&movie_key), Some(&before_movie));
    assert_eq!(before.get(&other_key), Some(&before_other));

    // The audio list changes and a new video with no stored
    // owner fails resolution. Only the movie root stays
    // incomplete, so the unrelated root advances.
    tokio::fs::write(movie_root.path().join("New Clip.mkv"), b"fake new clip").await.unwrap();
    let second = make(&["mp3", "flac"], false);
    let result = second.scan(false).await.expect("failed movie scan");
    assert!(result.errors >= 1, "movie resolution fails: {result:?}");
    assert_eq!(catalog_kinds_of(&second.get_all_entries().await.unwrap()), vec!["movie", "music"]);
    let after = second.storage.load_scan_fingerprints().await;
    assert_eq!(after.get(&movie_key), Some(&before_movie), "the movie root fingerprint stays");
    assert_eq!(
        after.get(&other_key),
        Some(&classification_fingerprint(&second.config, &second.config.scan_directories[1])),
        "the unrelated root fingerprint advances"
    );
    assert_ne!(after.get(&other_key), Some(&before_other));
}

#[tokio::test]
async fn kind_change_to_music_with_video_unconsumed_keeps_movie_row() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Song.mkv"), b"fake song").await.unwrap();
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

    // mkv starts in the video list: the file catalogs as a movie.
    let video_first = make(&["mkv"], &["mp3"], None);
    video_first.scan(false).await.expect("video-first scan");
    let initial = video_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
    let movie_uuid = initial[0].uuid.clone();
    let old_fingerprints = video_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&root_key));

    // mkv moves to the audio list, but only music is consumed in
    // this scan: the replacement track writes under a new uuid
    // and the movie row and the old fingerprint stay intact.
    let music_only = make(&["mp4"], &["mkv"], Some(DirectoryConsumption { video: false, music: true }));
    let result = music_only.scan(false).await.expect("music-only scan");
    assert_eq!(result.errors, 0);
    let entries = music_only.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
    let movie = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Movie(_))).expect("movie row");
    assert_eq!(movie.uuid, movie_uuid);
    let track_uuid =
        entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("track row").uuid.clone();
    assert_ne!(track_uuid, movie_uuid);
    assert_eq!(music_only.storage.load_scan_fingerprints().await, old_fingerprints);

    // With both kinds consumed the stale movie row leaves, the
    // track row continues under its uuid, and the new
    // fingerprint is stored.
    let both = make(&["mp4"], &["mkv"], None);
    let result = both.scan(false).await.expect("both-kinds scan");
    assert_eq!(result.errors, 0);
    let entries = both.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    assert_eq!(entries[0].uuid, track_uuid);
    assert_eq!(
        both.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&both.config, &both.config.scan_directories[0]))
    );
}

#[tokio::test]
async fn kind_change_to_movie_with_music_unconsumed_keeps_music_row() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mp4"), b"fake clip").await.unwrap();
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

    // mp4 starts in the audio list: the file catalogs as music.
    let audio_first = make(&["mkv"], &["mp4"], None);
    audio_first.scan(false).await.expect("audio-first scan");
    let initial = audio_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["music"]);
    let music_uuid = initial[0].uuid.clone();
    let old_fingerprints = audio_first.storage.load_scan_fingerprints().await;
    assert!(old_fingerprints.contains_key(&root_key));

    // mp4 moves to the video list, but only video is consumed in
    // this scan: the replacement movie writes under a new uuid
    // and the music row and the old fingerprint stay intact.
    let video_only = make(&["mp4", "mkv"], &["mp3"], Some(DirectoryConsumption { video: true, music: false }));
    let result = video_only.scan(false).await.expect("video-only scan");
    assert_eq!(result.errors, 0);
    let entries = video_only.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie", "music"]);
    let music = entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Music(_))).expect("music row");
    assert_eq!(music.uuid, music_uuid);
    let movie_uuid =
        entries.iter().find(|entry| matches!(entry.metadata, MediaMetadata::Movie(_))).expect("movie row").uuid.clone();
    assert_ne!(movie_uuid, music_uuid);
    // The combined fingerprint stays pending for the unconsumed
    // music side; the video fingerprint advances with the
    // completed video side.
    let after_video_only = video_only.storage.load_scan_fingerprints().await;
    assert_eq!(after_video_only.get(&root_key), old_fingerprints.get(&root_key));
    assert_eq!(
        after_video_only.get(&fingerprint_video_key(&root_key, "media")),
        Some(&video_classification_fingerprint(&video_only.config, &video_only.config.scan_directories[0]))
    );

    // With both kinds consumed the stale music row leaves, the
    // movie row continues under its uuid, and the new
    // fingerprint is stored.
    let both = make(&["mp4", "mkv"], &["mp3"], None);
    let result = both.scan(false).await.expect("both-kinds scan");
    assert_eq!(result.errors, 0);
    let entries = both.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, movie_uuid);
    assert_eq!(
        both.storage.load_scan_fingerprints().await.get(&root_key),
        Some(&classification_fingerprint(&both.config, &both.config.scan_directories[0]))
    );
}

#[tokio::test]
async fn video_fingerprint_advances_when_only_video_is_consumed() {
    use super::super::super::scanner::DirectoryConsumption;

    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Clip.mkv"), b"fake clip").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let video_key = fingerprint_video_key(&root_key, "media");
    let make = |vod: &[&str], consumption: Option<DirectoryConsumption>| {
        let processor = LibraryProcessor::new(
            extension_config(media_root.path(), vod, &["mp3"]),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        );
        match consumption {
            Some(plan) => processor.with_directory_consumption(vec![plan]),
            None => processor,
        }
    };

    let first = make(&["mkv"], None);
    let result = first.scan(false).await.expect("initial scan");
    assert_eq!(result.errors, 0);
    assert_eq!(catalog_kinds_of(&first.get_all_entries().await.unwrap()), vec!["movie"]);
    let old_video = video_classification_fingerprint(&first.config, &first.config.scan_directories[0]);
    assert_eq!(first.storage.load_scan_fingerprints().await.get(&video_key), Some(&old_video));

    // A video-affecting change reclassifies once under video-only
    // consumption. The video fingerprint must advance with that
    // scan even though no music input consumes the directory.
    let video_only = make(&["mkv", "avi"], Some(DirectoryConsumption { video: true, music: false }));
    let new_video = video_classification_fingerprint(&video_only.config, &video_only.config.scan_directories[0]);
    assert_ne!(new_video, old_video);
    let result = video_only.scan(false).await.expect("video-only scan");
    assert_eq!(result.errors, 0);
    assert_eq!(catalog_kinds_of(&video_only.get_all_entries().await.unwrap()), vec!["movie"]);
    assert_eq!(
        video_only.storage.load_scan_fingerprints().await.get(&video_key),
        Some(&new_video),
        "the video fingerprint advances on video completion without music consumption"
    );
}

#[tokio::test]
async fn same_path_directories_keep_separate_classification_fingerprints() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    tokio::fs::write(media_root.path().join("Show.S01E01.mkv"), b"fake episode one").await.unwrap();
    tokio::fs::write(media_root.path().join("Show.S01E02.mkv"), b"fake episode two").await.unwrap();
    let root_key = media_root.path().to_string_lossy().into_owned();
    let make = |first_type: LibraryContentType| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "movies".to_string(),
                    content_type: first_type,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: root_key.clone(),
                    name: "music".to_string(),
                    content_type: LibraryContentType::Music,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    let movie_first = make(LibraryContentType::Movie);
    movie_first.scan(false).await.expect("movie-first scan");
    let initial = movie_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie", "movie"]);
    let first_fingerprint =
        movie_first.storage.load_scan_fingerprints().await.get(&root_key).cloned().expect("stored fingerprint");

    let series_now = make(LibraryContentType::Series);
    let result = series_now.scan(false).await.expect("series-root scan");
    assert_eq!(result.errors, 0);
    let entries = series_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    let second_fingerprint = series_now.storage.load_scan_fingerprints().await.get(&root_key).cloned();
    assert_ne!(second_fingerprint, Some(first_fingerprint));
}

#[tokio::test]
async fn content_type_change_rebuilds_the_root_once() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let episode_path = media_root.path().join("Show.S01E01.mkv");
    tokio::fs::write(&episode_path, b"fake episode").await.unwrap();
    let make = |content_type: LibraryContentType| {
        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![LibraryScanDirectoryDto {
                path: media_root.path().to_string_lossy().into_owned(),
                name: "media".to_string(),
                content_type,
                ..LibraryScanDirectoryDto::default()
            }],
            metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
            ..LibraryConfigDto::default()
        });
        LibraryProcessor::new(config, None, reqwest::Client::new(), storage.path().to_str().unwrap())
    };

    // A movie directory forces the episode-named file to a movie.
    let movie_first = make(LibraryContentType::Movie);
    movie_first.scan(false).await.expect("movie-first scan");
    let initial = movie_first.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&initial), vec!["movie"]);
    let movie_uuid = initial[0].uuid.clone();

    // The content_type change alters the fingerprint: the root
    // reclassifies once and the file catalogs as a series
    // episode; the reconcile step removes the movie row after
    // the series row stands written.
    let auto_now = make(LibraryContentType::Auto);
    let result = auto_now.scan(false).await.expect("content-type scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
    let entries = auto_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_ne!(entries[0].uuid, movie_uuid);
    let series_uuid = entries[0].uuid.clone();

    // Unchanged config again: the fast path, no rebuild.
    let again = make(LibraryContentType::Auto);
    let result = again.scan(false).await.expect("unchanged-config scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed), (0, 0, 0));
    let entries = again.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["series"]);
    assert_eq!(entries[0].uuid, series_uuid);
}

#[tokio::test]
async fn first_fingerprint_on_existing_catalog_stores_without_rebuild() {
    let storage = tempfile::tempdir().unwrap();
    let media_root = tempfile::tempdir().unwrap();
    let clip_path = media_root.path().join("Clip.mkv");
    tokio::fs::write(&clip_path, b"fake clip!").await.unwrap();
    let make = |vod: &[&str], audio: &[&str]| {
        LibraryProcessor::new(
            extension_config(media_root.path(), vod, audio),
            None,
            reqwest::Client::new(),
            storage.path().to_str().unwrap(),
        )
    };

    // Seed a catalog row directly, as a catalog from before
    // stored fingerprints looks: no fingerprint file exists.
    let processor = make(&["mkv"], &["mp3"]);
    processor.storage.initialize().await.unwrap();
    assert!(processor.storage.load_scan_fingerprints().await.is_empty());
    let metadata = tokio::fs::metadata(&clip_path).await.unwrap();
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| i64::try_from(duration.as_secs()).unwrap_or(0));
    let seeded = MetadataCacheEntry::new(
        clip_path.to_string_lossy().into_owned(),
        metadata.len(),
        modified,
        MediaMetadata::Movie(crate::library::MovieMetadata::default()),
    );
    let seeded_uuid = seeded.uuid.clone();
    processor.storage.store(&seeded).await.unwrap();

    // The first scan only stores the fingerprint: the row stays
    // untouched (no rebuild, same uuid, no rewrite).
    let result = processor.scan(false).await.expect("first fingerprint scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 0, 0, 0));
    let entries = processor.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["movie"]);
    assert_eq!(entries[0].uuid, seeded_uuid);
    let stored = processor.storage.load_scan_fingerprints().await;
    assert_eq!(stored.len(), 2, "the path key plus its video fingerprint key: {stored:?}");
    assert!(stored.contains_key(&media_root.path().to_string_lossy().into_owned()));

    // From now on a list change reclassifies the root in place.
    let audio_now = make(&["mp4"], &["mkv"]);
    let result = audio_now.scan(false).await.expect("reclassified scan");
    assert_eq!((result.files_added, result.files_updated, result.files_removed, result.errors), (0, 1, 0, 0));
    let entries = audio_now.get_all_entries().await.unwrap();
    assert_eq!(catalog_kinds_of(&entries), vec!["music"]);
    assert_eq!(entries[0].uuid, seeded_uuid);
}

#[test]
fn classification_fingerprint_distinguishes_list_boundaries() {
    let root = Path::new("/media");
    let merged = extension_config(root, &["avi", "mkv,mp4"], &["mp3"]);
    let split = extension_config(root, &["avi", "mkv", "mp4"], &["mp3"]);
    assert_ne!(
        classification_fingerprint(&merged, &merged.scan_directories[0]),
        classification_fingerprint(&split, &split.scan_directories[0]),
        "one extension holding a comma must not fingerprint like two extensions"
    );
    let reordered = extension_config(root, &["MP4", "mkv", "avi"], &["mp3"]);
    assert_eq!(
        classification_fingerprint(&reordered, &reordered.scan_directories[0]),
        classification_fingerprint(&split, &split.scan_directories[0]),
        "order, case and dots do not change the fingerprint"
    );
}
