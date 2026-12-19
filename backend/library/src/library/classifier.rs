use crate::{
    library::{music::derive_music_names_with_pattern, scanner::ScannedMediaFile, SeriesKey},
    ptt::{ptt_parse_title, PttMetadata},
};
use shared::model::LibraryContentType;
use std::collections::HashMap;

// Classification result for a library file
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaClassification {
    Movie {
        metadata: PttMetadata,
    },
    /// A music track. Names come from folders and the file name;
    /// embedded tags refine them during processing.
    Music {
        artist: String,
        album_artist: Option<String>,
        album: String,
        title: String,
        track: Option<u32>,
        disc: Option<u32>,
        year: Option<u32>,
    },
    /// DVR recording. Recordings are routed to a dedicated DVR
    /// section rather than the movie/series catalog. The
    /// `file_name` is the canonical file name; the `display_title`
    /// is the parsed title for the catalog UI.
    Recording {
        file_name: String,
        display_title: String,
    },
    Series {
        key: SeriesKey,
        episode: u32,
        season: u32,
        metadata: PttMetadata,
    },
}

impl MediaClassification {
    pub fn is_movie(&self) -> bool { matches!(self, MediaClassification::Movie { .. }) }

    pub fn is_series(&self) -> bool { matches!(self, MediaClassification::Series { .. }) }

    pub fn is_music(&self) -> bool { matches!(self, MediaClassification::Music { .. }) }
}

/// Classifier for determining if a video file is a movie or series
pub struct MediaClassifier {}

impl MediaClassifier {
    /// Classifies a video file as either Movie or Series.
    /// `episode_counters` tracks the next episode number per (`series_title`, `season`)
    /// to scope auto-increment numbering per series and avoid collisions with
    /// explicitly parsed `SxxExx` values.
    pub fn classify(
        file: &ScannedMediaFile,
        episode_counters: &mut HashMap<(String, u32), u32>,
    ) -> MediaClassification {
        // Files from the configured audio list are music tracks. The
        // scanner only catalogs them in music and auto directories, so
        // this branch needs no content-type check of its own.
        if file.is_audio {
            let derived =
                derive_music_names_with_pattern(&file.relative_folders, &file.file_name, file.name_pattern.as_deref());
            return MediaClassification::Music {
                artist: derived.artist,
                album_artist: derived.album_artist,
                album: derived.album,
                title: derived.title,
                track: derived.track,
                disc: derived.disc,
                year: derived.year,
            };
        }

        let file_name = &file.file_name;
        let ptt_metadata = ptt_parse_title(file_name);

        // Exclude recordings from movie/series classifiers and
        // global user-independent target caches. Recordings are
        // not fed through the classifier at all — they have their
        // own catalog projection.
        if file.content_type == LibraryContentType::Recording {
            return Self::classify_as_recording(file, &ptt_metadata);
        }

        match file.content_type {
            LibraryContentType::Recording => {
                // Early-returned above; explicit arm for type-checker
                // exhaustiveness (the if-return is preserved to avoid
                // a second pass through the match).
                Self::classify_as_recording(file, &ptt_metadata)
            }
            LibraryContentType::Auto => {
                // Auto-detection based on filename patterns
                Self::classify_as_series_or_movie(ptt_metadata)
            }
            LibraryContentType::Movie => {
                // Force movie classification regardless of filename
                MediaClassification::Movie { metadata: ptt_metadata }
            }
            LibraryContentType::Music => {
                // The scanner skips video files in music directories.
                // A video file that still arrives here keeps the movie
                // classification as a defensive fallback.
                MediaClassification::Movie { metadata: ptt_metadata }
            }
            LibraryContentType::Series => {
                // Lowercase title for counter and SeriesKey so case variations
                // don't split the same series into separate groups.
                let normalized_title = ptt_metadata.title.to_lowercase();
                if let (Some(episode), Some(season)) = (ptt_metadata.episodes.first(), ptt_metadata.seasons.first()) {
                    // Record the parsed episode so later fallback files in the same
                    // series/season don't collide with it.
                    let key = (normalized_title.clone(), *season);
                    let counter = episode_counters.entry(key).or_insert(1);
                    if *episode >= *counter {
                        *counter = *episode + 1;
                    }
                    // Use normalized key (no year/tmdb) so patterned and fallback
                    // files in the same forced-Series directory group together.
                    Self::make_series_normalized(*episode, *season, &normalized_title, ptt_metadata)
                } else {
                    // No episode/season pattern found — auto-assign sequential episode
                    // scoped to this series title + season 1.
                    let key = (normalized_title.clone(), 1);
                    let counter = episode_counters.entry(key).or_insert(1);
                    let episode = *counter;
                    *counter += 1;
                    log::debug!(
                        "No episode/season pattern in '{}', auto-assigning S01E{:02}.",
                        file.file_name,
                        episode
                    );
                    // Normalize key: strip year/tmdb so files from the same show
                    // with different per-file years group into one series.
                    Self::make_series_normalized(episode, 1, &normalized_title, ptt_metadata)
                }
            }
        }
    }

    fn classify_as_series_or_movie(ptt_metadata: PttMetadata) -> MediaClassification {
        if let (Some(episode), Some(season)) = (ptt_metadata.episodes.first(), ptt_metadata.seasons.first()) {
            Self::make_series(*episode, *season, ptt_metadata)
        } else {
            MediaClassification::Movie { metadata: ptt_metadata }
        }
    }

    /// Classifier for `LibraryContentType::Recording`. Recordings
    /// are not fed through the movie/series classifier and not
    /// registered as global user-independent target caches. The
    /// frontend route instead reads the recording catalog
    /// projection (T19) directly. The minimum here: produce a stable
    /// `Recording` classification that the existing library machinery
    /// can route to a dedicated DVR section.
    fn classify_as_recording(file: &ScannedMediaFile, ptt_metadata: &PttMetadata) -> MediaClassification {
        MediaClassification::Recording { file_name: file.file_name.clone(), display_title: ptt_metadata.title.clone() }
    }

    fn make_series(episode: u32, season: u32, ptt_metadata: PttMetadata) -> MediaClassification {
        MediaClassification::Series {
            key: SeriesKey { title: ptt_metadata.title.clone(), year: ptt_metadata.year, tmdb_id: ptt_metadata.tmdb },
            episode,
            season,
            metadata: ptt_metadata,
        }
    }

    /// Like `make_series` but uses a pre-normalized (lowercased) title and strips
    /// year/tmdb from the key so that files from the same show with different
    /// per-file years or case variations are grouped together.
    fn make_series_normalized(
        episode: u32,
        season: u32,
        normalized_title: &str,
        ptt_metadata: PttMetadata,
    ) -> MediaClassification {
        MediaClassification::Series {
            key: SeriesKey { title: normalized_title.to_string(), year: None, tmdb_id: None },
            episode,
            season,
            metadata: ptt_metadata,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn folder_components(parent_path: &str) -> Vec<String> {
        std::path::Path::new(parent_path)
            .components()
            .filter_map(|component| match component {
                std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect()
    }

    fn create_test_file(file_name: &str, parent_path: &str, content_type: LibraryContentType) -> ScannedMediaFile {
        ScannedMediaFile {
            path: PathBuf::from(parent_path).join(file_name),
            file_path: parent_path.to_string(),
            file_name: file_name.to_string(),
            extension: "mkv".to_string(),
            is_audio: false,
            size_bytes: 1024,
            modified_timestamp: 0,
            content_type,
            relative_folders: folder_components(parent_path),
            name_pattern: None,
        }
    }

    fn create_test_audio_file(
        file_name: &str,
        parent_path: &str,
        content_type: LibraryContentType,
    ) -> ScannedMediaFile {
        let extension = file_name.rsplit('.').next().unwrap_or_default().to_string();
        ScannedMediaFile { extension, is_audio: true, ..create_test_file(file_name, parent_path, content_type) }
    }

    #[test]
    fn test_extract_show_name() {
        let mut counters = HashMap::new();
        let file = create_test_file("Breaking.Bad.S01E01.mkv", "/tv/Breaking.Bad", LibraryContentType::Auto);
        let classification = MediaClassifier::classify(&file, &mut counters);
        match classification {
            MediaClassification::Movie { .. } => {
                panic!("Expected Series classification");
            }
            MediaClassification::Music { .. } | MediaClassification::Recording { .. } => {
                panic!("Expected Series classification")
            }
            MediaClassification::Series { key, episode, season, metadata, .. } => {
                assert_eq!(key.title, "Breaking Bad");
                assert_eq!(episode, 1);
                assert_eq!(season, 1);
                assert_eq!(metadata.extension, Some("mkv".to_string()));
            }
        }
    }

    #[test]
    fn test_extract_movie_title() {
        let mut counters = HashMap::new();
        let file = create_test_file("The.Matrix.1999.1080p.BluRay.mkv", "/movies", LibraryContentType::Auto);
        let classification = MediaClassifier::classify(&file, &mut counters);
        match classification {
            MediaClassification::Movie { metadata } => {
                assert_eq!(metadata.title, "The Matrix");
                assert_eq!(metadata.year, Some(1999));
                assert_eq!(metadata.extension, Some("mkv".to_string()));
            }
            MediaClassification::Music { .. } | MediaClassification::Recording { .. } => {
                panic!("Expected Movie classification")
            }
            MediaClassification::Series { .. } => {
                panic!("Expected Movie classification");
            }
        }
    }

    #[test]
    fn test_extract_movie_title_without_year() {
        let mut counters = HashMap::new();
        let file = create_test_file("Inception.1080p.BluRay.mkv", "/movies", LibraryContentType::Auto);
        let classification = MediaClassifier::classify(&file, &mut counters);
        match classification {
            MediaClassification::Movie { metadata } => {
                assert_eq!(metadata.title, "Inception");
                assert_eq!(metadata.year, None);
                assert_eq!(metadata.extension, Some("mkv".to_string()));
            }
            MediaClassification::Music { .. } | MediaClassification::Recording { .. } => {
                panic!("Expected Movie classification")
            }
            MediaClassification::Series { .. } => {
                panic!("Expected Movie classification");
            }
        }
    }

    #[test]
    fn test_force_movie_classification() {
        let mut counters = HashMap::new();
        let file = create_test_file("Breaking.Bad.S01E01.mkv", "/tv/Breaking.Bad", LibraryContentType::Movie);
        let classification = MediaClassifier::classify(&file, &mut counters);
        assert!(classification.is_movie());
        assert!(!classification.is_series());
    }

    #[test]
    fn test_force_series_with_pattern() {
        let mut counters = HashMap::new();
        let file = create_test_file("Breaking.Bad.S02E05.mkv", "/tv/Breaking.Bad", LibraryContentType::Series);
        let classification = MediaClassifier::classify(&file, &mut counters);
        match classification {
            MediaClassification::Series { episode, season, .. } => {
                assert_eq!(season, 2);
                assert_eq!(episode, 5);
            }
            MediaClassification::Movie { .. }
            | MediaClassification::Music { .. }
            | MediaClassification::Recording { .. } => {
                panic!("Expected Series classification");
            }
        }
        // Counter should record next episode after the parsed one (key is lowercased)
        assert_eq!(counters[&("breaking bad".to_string(), 2)], 6);
    }

    #[test]
    fn test_force_series_without_pattern_auto_increments() {
        let mut counters = HashMap::new();
        let file1 =
            create_test_file("Breaking.Bad.1999.1080p.BluRay.mkv", "/tv/Breaking.Bad", LibraryContentType::Series);
        let file2 = create_test_file("Breaking.Bad.2000.720p.mkv", "/tv/Breaking.Bad", LibraryContentType::Series);

        let c1 = MediaClassifier::classify(&file1, &mut counters);
        let c2 = MediaClassifier::classify(&file2, &mut counters);

        // Both should be series with auto-assigned episodes, scoped per title
        match (&c1, &c2) {
            (
                MediaClassification::Series { key: key1, episode: ep1, season: s1, .. },
                MediaClassification::Series { key: key2, episode: ep2, season: s2, .. },
            ) => {
                assert_eq!(*s1, 1);
                assert_eq!(*ep1, 1);
                assert_eq!(*s2, 1);
                assert_eq!(*ep2, 2);
                // Despite different per-file years, keys must be identical (normalized)
                assert_eq!(key1, key2);
                assert_eq!(key1.year, None);
                assert_eq!(key1.tmdb_id, None);
            }
            _ => panic!("Expected Series classification for both"),
        }
        assert_eq!(counters[&("breaking bad".to_string(), 1)], 3);
    }

    #[test]
    fn test_force_series_counter_scoped_per_title() {
        let mut counters = HashMap::new();
        let a1 = create_test_file("ShowA.1080p.mkv", "/tv/ShowA", LibraryContentType::Series);
        let b1 = create_test_file("ShowB.720p.mkv", "/tv/ShowB", LibraryContentType::Series);
        let a2 = create_test_file("ShowA.720p.mkv", "/tv/ShowA", LibraryContentType::Series);

        let ca1 = MediaClassifier::classify(&a1, &mut counters);
        let cb1 = MediaClassifier::classify(&b1, &mut counters);
        let ca2 = MediaClassifier::classify(&a2, &mut counters);

        // ShowA and ShowB each start at episode 1 independently
        match ca1 {
            MediaClassification::Series { episode, .. } => assert_eq!(episode, 1),
            MediaClassification::Movie { .. }
            | MediaClassification::Music { .. }
            | MediaClassification::Recording { .. } => panic!("Expected Series"),
        }
        match cb1 {
            MediaClassification::Series { episode, .. } => assert_eq!(episode, 1),
            MediaClassification::Movie { .. }
            | MediaClassification::Music { .. }
            | MediaClassification::Recording { .. } => panic!("Expected Series"),
        }
        match ca2 {
            MediaClassification::Series { episode, .. } => assert_eq!(episode, 2),
            MediaClassification::Movie { .. }
            | MediaClassification::Music { .. }
            | MediaClassification::Recording { .. } => panic!("Expected Series"),
        }
    }

    #[test]
    fn test_force_series_mixed_pattern_and_fallback_same_key() {
        let mut counters = HashMap::new();
        // Patterned file with year in filename
        let f1 = create_test_file("MyShow.2020.S01E03.mkv", "/tv/MyShow", LibraryContentType::Series);
        // Fallback file: same title parsed by PTT but no SxxExx pattern
        let f2 = create_test_file("MyShow.2020.1080p.mkv", "/tv/MyShow", LibraryContentType::Series);

        let c1 = MediaClassifier::classify(&f1, &mut counters);
        let c2 = MediaClassifier::classify(&f2, &mut counters);

        match (&c1, &c2) {
            (
                MediaClassification::Series { key: k1, episode: ep1, season: s1, .. },
                MediaClassification::Series { key: k2, episode: ep2, season: s2, .. },
            ) => {
                // Both must share the same normalized key (lowercased, no year/tmdb)
                assert_eq!(k1, k2);
                assert_eq!(k1.title, "myshow");
                assert_eq!(k1.year, None);
                assert_eq!(k1.tmdb_id, None);
                // Patterned file keeps its parsed episode
                assert_eq!(*s1, 1);
                assert_eq!(*ep1, 3);
                // Fallback gets auto-assigned episode 4 (after recorded episode 3)
                assert_eq!(*s2, 1);
                assert_eq!(*ep2, 4);
            }
            _ => panic!("Expected Series for both"),
        }
    }

    #[test]
    fn test_force_series_case_variations_same_group() {
        let mut counters = HashMap::new();
        let f1 = create_test_file("MyShow.1080p.mkv", "/tv", LibraryContentType::Series);
        let f2 = create_test_file("myshow.720p.mkv", "/tv", LibraryContentType::Series);

        let c1 = MediaClassifier::classify(&f1, &mut counters);
        let c2 = MediaClassifier::classify(&f2, &mut counters);

        match (&c1, &c2) {
            (
                MediaClassification::Series { key: k1, episode: ep1, .. },
                MediaClassification::Series { key: k2, episode: ep2, .. },
            ) => {
                assert_eq!(k1, k2, "Case variants must produce the same SeriesKey");
                assert_eq!(*ep1, 1);
                assert_eq!(*ep2, 2);
            }
            _ => panic!("Expected Series for both"),
        }
    }

    #[test]
    fn test_music_track_in_artist_album_folders() {
        let mut counters = HashMap::new();
        let file = create_test_audio_file("03 - Song Name.mp3", "/music/Artist/Album", LibraryContentType::Music);
        let classification = MediaClassifier::classify(&file, &mut counters);
        match classification {
            MediaClassification::Music { artist, album, title, track, disc, year, .. } => {
                assert_eq!(artist, "Artist");
                assert_eq!(album, "Album");
                assert_eq!(title, "Song Name");
                assert_eq!(track, Some(3));
                assert_eq!(disc, None);
                assert_eq!(year, None);
            }
            other => panic!("Expected Music classification, got {other:?}"),
        }
    }

    #[test]
    fn test_music_track_auto_classifies_by_extension() {
        let mut counters = HashMap::new();
        let file = create_test_audio_file("Skip.flac", "/music", LibraryContentType::Auto);
        let classification = MediaClassifier::classify(&file, &mut counters);
        assert!(classification.is_music());
        assert!(!classification.is_movie());
        assert!(!classification.is_series());
    }

    #[test]
    fn custom_audio_list_extension_classifies_as_music() {
        let mut counters = HashMap::new();
        let file = create_test_audio_file("Skip.xyz", "/music", LibraryContentType::Auto);
        let classification = MediaClassifier::classify(&file, &mut counters);
        assert!(classification.is_music());
        assert!(!classification.is_movie());
    }

    #[test]
    fn file_outside_the_audio_list_classifies_as_video() {
        let mut counters = HashMap::new();
        let mut file = create_test_audio_file("Song.mp3", "/music", LibraryContentType::Auto);
        file.is_audio = false;
        let classification = MediaClassifier::classify(&file, &mut counters);
        assert!(classification.is_movie());
        assert!(!classification.is_music());
    }

    #[test]
    fn test_music_track_in_disc_folder_with_album_year() {
        let mut counters = HashMap::new();
        let file = create_test_audio_file("01 - Song.mp3", "/music/Artist/Album (2001)/CD2", LibraryContentType::Music);
        match MediaClassifier::classify(&file, &mut counters) {
            MediaClassification::Music { artist, album, title, track, disc, year, .. } => {
                assert_eq!(artist, "Artist");
                assert_eq!(album, "Album");
                assert_eq!(title, "Song");
                assert_eq!(track, Some(1));
                assert_eq!(disc, Some(2));
                assert_eq!(year, Some(2001));
            }
            other => panic!("Expected Music classification, got {other:?}"),
        }
    }

    #[test]
    fn test_music_track_directly_in_scan_root() {
        let mut counters = HashMap::new();
        let mut file = create_test_audio_file("Song.flac", "/music", LibraryContentType::Music);
        file.relative_folders = Vec::new();
        match MediaClassifier::classify(&file, &mut counters) {
            MediaClassification::Music { artist, album, title, .. } => {
                assert_eq!(artist, "Unknown Artist");
                assert_eq!(album, "Unknown Album");
                assert_eq!(title, "Song");
            }
            other => panic!("Expected Music classification, got {other:?}"),
        }

        let mut file = create_test_audio_file("The Artist - Song.flac", "/music", LibraryContentType::Music);
        file.relative_folders = Vec::new();
        match MediaClassifier::classify(&file, &mut counters) {
            MediaClassification::Music { artist, album, title, .. } => {
                assert_eq!(artist, "The Artist");
                assert_eq!(album, "Unknown Album");
                assert_eq!(title, "Song");
            }
            other => panic!("Expected Music classification, got {other:?}"),
        }
    }

    #[test]
    fn test_video_file_in_music_content_type_falls_back_to_movie() {
        let mut counters = HashMap::new();
        let file = create_test_file("Some Movie.mkv", "/music", LibraryContentType::Music);
        let classification = MediaClassifier::classify(&file, &mut counters);
        assert!(classification.is_movie());
    }
}
