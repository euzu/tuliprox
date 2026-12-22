use crate::library::{
    tmdb::{TmdbCredits, TmdbNetwork, TmdbSeriesInfoEpisodeDetails},
    ScannedMediaFile,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

// Source of metadata information
#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MetadataSource {
    #[default]
    // Metadata from TMDB API
    Tmdb,
    // Metadata from Kodi NFO file
    KodiNfo,
    // Metadata from Jellyfin/Emby metadata files
    JellyfinEmby,
    // Metadata from Plex metadata files
    Plex,
    // Metadata parsed from filename
    FilenameParsed,
    // Manually entered metadata
    Manual,
    // Tags embedded in the media file itself
    EmbeddedTags,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct VideoClipMetadata {
    pub name: String, //"Official Trailer",
    pub key: String,
    pub site: String,       // "YouTube",
    pub video_type: String, // "Trailer", "Teaser"
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TechnicalMetadata {
    #[serde(default)]
    pub video: Option<String>,
    #[serde(default)]
    pub audio: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<u32>,
    #[serde(default)]
    pub bitrate: Option<u32>,
}

// Movie metadata
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct MovieMetadata {
    pub title: String,
    // Original title (if different from title)
    #[serde(default)]
    pub original_title: Option<String>,
    // Release year
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub plot: Option<String>,
    #[serde(default)]
    pub tagline: Option<String>,
    #[serde(default)]
    pub runtime: Option<u32>,
    // MPAA rating (e.g., "PG-13", "R")
    #[serde(default)]
    pub mpaa: Option<String>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub tmdb_id: Option<u32>,
    #[serde(default)]
    pub tvdb_id: Option<u32>,
    // Rating (0.0 - 10.0)
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub genres: Option<Vec<String>>,
    #[serde(default)]
    pub directors: Option<Vec<String>>,
    #[serde(default)]
    pub writers: Option<Vec<String>>,
    #[serde(default)]
    pub actors: Option<Vec<Actor>>,
    #[serde(default)]
    pub studios: Option<Vec<String>>,
    #[serde(default)]
    pub poster: Option<String>,
    #[serde(default)]
    pub fanart: Option<String>,
    pub source: MetadataSource,
    pub last_updated: i64,
    pub videos: Option<Vec<VideoClipMetadata>>,
    #[serde(default)]
    pub technical: Option<TechnicalMetadata>,
}

// Series/TV show metadata
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct SeriesMetadata {
    pub title: String,
    // Original title (if different)
    #[serde(default)]
    pub original_title: Option<String>,
    // First aired year
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub plot: Option<String>,
    #[serde(default)]
    pub mpaa: Option<String>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub tmdb_id: Option<u32>,
    #[serde(default)]
    pub tvdb_id: Option<u32>,
    // Rating (0.0 - 10.0)
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub genres: Option<Vec<String>>,
    #[serde(default)]
    pub directors: Option<Vec<String>>,
    #[serde(default)]
    pub writers: Option<Vec<String>>,
    #[serde(default)]
    pub actors: Option<Vec<Actor>>,
    #[serde(default)]
    pub studios: Option<Vec<String>>,
    #[serde(default)]
    pub poster: Option<String>,
    #[serde(default)]
    pub fanart: Option<String>,
    // Status (e.g., "Continuing", "Ended")
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub seasons: Option<Vec<SeasonMetadata>>,
    #[serde(default)]
    pub episodes: Option<Vec<EpisodeMetadata>>,
    #[serde(default)]
    pub source: MetadataSource,
    #[serde(default)]
    pub number_of_episodes: u32,
    #[serde(default)]
    pub number_of_seasons: u32,
    // Last updated timestamp (Unix epoch)
    #[serde(default)]
    pub last_updated: i64,
    #[serde(default)]
    pub videos: Option<Vec<VideoClipMetadata>>,
}

// Episode metadata for TV series
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodeMetadata {
    #[serde(default)]
    pub id: u32,
    #[serde(default)]
    pub tmdb_id: u32,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub season: u32,
    #[serde(default)]
    pub episode: u32,
    // Aired date (ISO 8601 format)
    #[serde(default)]
    pub aired: Option<String>,
    #[serde(default)]
    pub plot: Option<String>,
    #[serde(default)]
    pub runtime: Option<u32>,
    // Rating (0.0 - 10.0)
    #[serde(default)]
    pub rating: Option<f64>,
    #[serde(default)]
    pub thumb: Option<String>,
    #[serde(default)]
    pub thumbnail_id: Option<String>,
    pub file_path: String,
    pub file_size: u64,
    pub file_modified: i64,
    #[serde(default)]
    pub technical: Option<TechnicalMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonMetadata {
    pub id: u32,
    pub air_date: Option<String>,
    #[serde(default)]
    pub episode_count: u32,
    #[serde(default)]
    pub name: String,
    pub overview: Option<String>,
    pub poster_path: Option<String>,
    #[serde(default)]
    pub season_number: u32,
    #[serde(default)]
    pub vote_average: f64,

    pub episodes: Option<Vec<TmdbSeriesInfoEpisodeDetails>>,
    pub networks: Option<Vec<TmdbNetwork>>,
    pub credits: Option<TmdbCredits>,
}

// Actor information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Actor {
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub thumb: Option<String>,
}

/// `ReplayGain` values in decibels. Peaks are linear, typically up to 1.0.
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayGain {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_gain: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_peak: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_gain: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_peak: Option<f32>,
}

// Music track metadata from embedded tags and folder or file names
#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)] // probe flag plus the per-field tag provenance flags
pub struct MusicMetadata {
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album_artist: Option<String>,
    pub album: String,
    #[serde(default)]
    pub track: Option<u32>,
    #[serde(default)]
    pub disc: Option<u32>,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<u32>,
    #[serde(default)]
    pub bit_rate_kbps: Option<u32>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub bit_depth: Option<u32>,
    #[serde(default)]
    pub channels: Option<u32>,
    pub size_bytes: u64,
    #[serde(default)]
    pub suffix: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub cover_path: Option<String>,
    #[serde(default)]
    pub source: MetadataSource,
    #[serde(default)]
    pub last_updated: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub album_artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compilation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist_sort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_track_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_recording_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_album_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_artist_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_album_artist_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_release_group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain: Option<ReplayGain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bpm: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isrc: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyrics_path: Option<String>,
    #[serde(default)]
    pub created: i64,
    // True when the entry was stored with no probe attempt. Entries
    // stored before this field existed read false and count as probed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe_incomplete: bool,
    // Tag provenance recorded at scan time: true when the stored value
    // came from an embedded tag instead of the file name derivation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_tagged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub artist_tagged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub album_artist_tagged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub album_tagged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub year_tagged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub track_tagged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disc_tagged: bool,
    /// Derivation context of the stored names: the scan root that won
    /// discovery for the file, so a winner change re-derives the track.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub derivation_root: String,
}

/// The primary album artist credit of a track: the first list entry
/// when a list is present, else the scalar, else the track artist.
#[must_use]
pub fn primary_album_artist(metadata: &MusicMetadata) -> &str {
    metadata
        .album_artists
        .iter()
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .or_else(|| metadata.album_artist.as_deref().map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| metadata.artist.trim())
}

// Complete media metadata (movie, series, or music track). The music
// variant is large but stays unboxed: it is built and matched directly.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum MediaMetadata {
    #[serde(rename = "movie")]
    Movie(MovieMetadata),
    #[serde(rename = "series")]
    Series(SeriesMetadata),
    #[serde(rename = "music")]
    Music(MusicMetadata),
}

impl MediaMetadata {
    pub fn title(&self) -> &str {
        match self {
            MediaMetadata::Movie(m) => &m.title,
            MediaMetadata::Series(s) => &s.title,
            MediaMetadata::Music(m) => &m.title,
        }
    }

    pub fn year(&self) -> Option<u32> {
        match self {
            MediaMetadata::Movie(m) => m.year,
            MediaMetadata::Series(s) => s.year,
            MediaMetadata::Music(m) => m.year,
        }
    }

    pub fn imdb_id(&self) -> Option<&str> {
        match self {
            MediaMetadata::Movie(m) => m.imdb_id.as_deref(),
            MediaMetadata::Series(s) => s.imdb_id.as_deref(),
            MediaMetadata::Music(_) => None,
        }
    }

    pub fn tmdb_id(&self) -> Option<u32> {
        match self {
            MediaMetadata::Movie(m) => m.tmdb_id,
            MediaMetadata::Series(s) => s.tmdb_id,
            MediaMetadata::Music(_) => None,
        }
    }

    pub fn rating(&self) -> Option<f64> {
        match self {
            MediaMetadata::Movie(m) => m.rating,
            MediaMetadata::Series(s) => s.rating,
            MediaMetadata::Music(_) => None,
        }
    }

    pub fn genres(&self) -> Option<&Vec<String>> {
        match self {
            MediaMetadata::Movie(m) => m.genres.as_ref(),
            MediaMetadata::Series(s) => s.genres.as_ref(),
            MediaMetadata::Music(_) => None,
        }
    }

    pub fn poster(&self) -> Option<&str> {
        match self {
            MediaMetadata::Movie(m) => m.poster.as_deref().or(m.fanart.as_deref()),
            MediaMetadata::Series(s) => s.poster.as_deref().or(s.fanart.as_deref()),
            MediaMetadata::Music(m) => m.cover_path.as_deref(),
        }
    }

    pub fn source(&self) -> &MetadataSource {
        match self {
            MediaMetadata::Movie(m) => &m.source,
            MediaMetadata::Series(s) => &s.source,
            MediaMetadata::Music(m) => &m.source,
        }
    }

    pub fn last_updated(&self) -> i64 {
        match self {
            MediaMetadata::Movie(m) => m.last_updated,
            MediaMetadata::Series(s) => s.last_updated,
            MediaMetadata::Music(m) => m.last_updated,
        }
    }

    pub fn is_movie(&self) -> bool { matches!(self, MediaMetadata::Movie(_)) }

    pub fn is_series(&self) -> bool { matches!(self, MediaMetadata::Series(_)) }

    pub fn is_music(&self) -> bool { matches!(self, MediaMetadata::Music(_)) }
}

// Metadata cache entry that links a file to its metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataCacheEntry {
    pub uuid: String,
    pub file_path: String,
    pub file_size: u64,
    pub file_modified: i64,
    pub metadata: MediaMetadata,
    #[serde(default)]
    pub thumbnail_hash: Option<String>,
    #[serde(default)]
    pub thumbnail_mtime: Option<i64>,
}

impl MetadataCacheEntry {
    // Creates a new cache entry with a generated UUID
    pub fn new(file_path: String, file_size: u64, file_modified: i64, metadata: MediaMetadata) -> Self {
        Self {
            uuid: Self::generate_uuid(),
            file_path,
            file_size,
            file_modified,
            metadata,
            thumbnail_hash: None,
            thumbnail_mtime: None,
        }
    }

    // Generates a simple UUID-like identifier
    pub(crate) fn generate_uuid() -> String { Uuid::new_v4().to_string() }

    // Checks if the file has been modified since this entry was created
    pub fn is_file_modified(&self, file: &ScannedMediaFile, season_num: u32, episode_num: u32) -> bool {
        match &self.metadata {
            MediaMetadata::Movie(_) | MediaMetadata::Music(_) => {
                self.file_size != file.size_bytes
                    || self.file_modified != file.modified_timestamp
                    || self.file_path != file.file_path
            }

            MediaMetadata::Series(series) => {
                let Some(episodes) = series.episodes.as_ref() else {
                    // no episodes -> update
                    return true;
                };

                for episode in episodes {
                    if episode.season == season_num
                        && episode.episode == episode_num
                        && episode.file_path == file.file_path
                    {
                        return episode.file_size != file.size_bytes
                            || episode.file_modified != file.modified_timestamp;
                    }
                }

                // episode not found -> update
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_movie_metadata_creation() {
        let movie = MovieMetadata {
            title: "The Matrix".to_string(),
            original_title: None,
            year: Some(1999),
            plot: Some("A computer hacker learns about the true nature of reality.".to_string()),
            tagline: Some("Welcome to the Real World".to_string()),
            runtime: Some(136),
            mpaa: Some("R".to_string()),
            imdb_id: Some("tt0133093".to_string()),
            tmdb_id: Some(603),
            rating: Some(8.7),
            genres: Some(vec!["Action".to_string(), "Sci-Fi".to_string()]),
            directors: Some(vec!["Lana Wachowski".to_string(), "Lilly Wachowski".to_string()]),
            studios: Some(vec!["Warner Bros.".to_string()]),
            source: MetadataSource::Tmdb,
            last_updated: 0,
            ..MovieMetadata::default()
        };

        assert_eq!(movie.title, "The Matrix");
        assert_eq!(movie.year, Some(1999));
    }

    #[test]
    fn test_video_metadata_accessors() {
        let movie_meta = MediaMetadata::Movie(MovieMetadata {
            title: "Inception".to_string(),
            year: Some(2010),
            imdb_id: Some("tt1375666".to_string()),
            tmdb_id: Some(27205),
            fanart: None,
            source: MetadataSource::Tmdb,
            last_updated: 0,
            ..MovieMetadata::default()
        });

        assert_eq!(movie_meta.title(), "Inception");
        assert_eq!(movie_meta.year(), Some(2010));
        assert_eq!(movie_meta.imdb_id(), Some("tt1375666"));
        assert_eq!(movie_meta.tmdb_id(), Some(27205));
        assert!(movie_meta.is_movie());
        assert!(!movie_meta.is_series());
        assert!(!movie_meta.is_music());
    }

    #[test]
    fn music_metadata_round_trips_through_cache_entry_json() {
        let entry = MetadataCacheEntry::new(
            "/music/Artist/Album/01 - Song.mp3".to_string(),
            1234,
            99,
            MediaMetadata::Music(MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album_artist: Some("Artist".to_string()),
                album: "Album".to_string(),
                track: Some(1),
                disc: Some(1),
                year: Some(2001),
                genre: Some("Rock".to_string()),
                duration_secs: Some(213),
                bit_rate_kbps: Some(320),
                sample_rate: Some(44100),
                bit_depth: Some(16),
                channels: Some(2),
                size_bytes: 1234,
                suffix: "mp3".to_string(),
                content_type: "audio/mpeg".to_string(),
                cover_path: Some("/music/Artist/Album/cover.jpg".to_string()),
                source: MetadataSource::EmbeddedTags,
                last_updated: 42,
                artists: vec!["Artist".to_string(), "Guest".to_string()],
                album_artists: vec!["Artist".to_string()],
                genres: vec!["Rock".to_string(), "Pop".to_string()],
                compilation: true,
                title_sort: Some("Song".to_string()),
                artist_sort: Some("Artist".to_string()),
                album_sort: Some("Album".to_string()),
                album_artist_sort: Some("Artist".to_string()),
                mb_track_id: Some("track-1".to_string()),
                mb_recording_id: Some("recording-1".to_string()),
                mb_album_id: Some("album-1".to_string()),
                mb_artist_id: Some("artist-1".to_string()),
                mb_album_artist_id: Some("albumartist-1".to_string()),
                mb_release_group_id: Some("group-1".to_string()),
                replay_gain: Some(ReplayGain {
                    track_gain: Some(-6.25),
                    track_peak: Some(1.25),
                    album_gain: Some(2.5),
                    album_peak: Some(0.75),
                }),
                disc_subtitle: Some("Disc Title".to_string()),
                bpm: Some(128),
                isrc: vec!["AAA".to_string()],
                comment: Some("A note".to_string()),
                lyrics: Some("line one".to_string()),
                lyrics_path: Some("/music/Artist/Album/01 - Song.lrc".to_string()),
                created: 123_456,
                probe_incomplete: false,
                title_tagged: true,
                artist_tagged: true,
                album_artist_tagged: true,
                album_tagged: true,
                year_tagged: true,
                track_tagged: true,
                disc_tagged: true,
                derivation_root: "/music".to_string(),
            }),
        );
        let json = serde_json::to_string(&entry).expect("serialize music entry");
        assert!(json.contains("\"type\":\"music\""), "json: {json}");
        let parsed: MetadataCacheEntry = serde_json::from_str(&json).expect("deserialize music entry");
        assert_eq!(parsed.metadata.title(), "Song");
        assert_eq!(parsed.metadata.year(), Some(2001));
        assert!(parsed.metadata.is_music());
        assert_eq!(parsed.metadata.poster(), Some("/music/Artist/Album/cover.jpg"));
        let MediaMetadata::Music(music) = &parsed.metadata else {
            panic!("expected music metadata");
        };
        assert_eq!(music.artist, "Artist");
        assert_eq!(music.album, "Album");
        assert_eq!(music.track, Some(1));
        assert_eq!(music.duration_secs, Some(213));
        assert_eq!(music.bit_rate_kbps, Some(320));
        assert_eq!(music.sample_rate, Some(44100));
        assert_eq!(music.suffix, "mp3");
        assert_eq!(music.content_type, "audio/mpeg");
        assert_eq!(music.artists, vec!["Artist".to_string(), "Guest".to_string()]);
        assert_eq!(music.album_artists, vec!["Artist".to_string()]);
        assert_eq!(music.genres, vec!["Rock".to_string(), "Pop".to_string()]);
        assert!(music.compilation);
        assert_eq!(music.mb_track_id.as_deref(), Some("track-1"));
        assert_eq!(music.mb_recording_id.as_deref(), Some("recording-1"));
        assert_eq!(music.mb_release_group_id.as_deref(), Some("group-1"));
        assert_eq!(
            music.replay_gain,
            Some(ReplayGain {
                track_gain: Some(-6.25),
                track_peak: Some(1.25),
                album_gain: Some(2.5),
                album_peak: Some(0.75),
            })
        );
        assert_eq!(music.bpm, Some(128));
        assert_eq!(music.created, 123_456);
        assert_eq!(music.lyrics.as_deref(), Some("line one"));
        assert_eq!(music.lyrics_path.as_deref(), Some("/music/Artist/Album/01 - Song.lrc"));
    }

    #[test]
    fn music_metadata_without_new_fields_still_loads() {
        let json = r#"{"title":"Song","artist":"Artist","album":"Album","size_bytes":1234}"#;
        let music: MusicMetadata = serde_json::from_str(json).expect("legacy music entry must load");
        assert_eq!(music.artists, Vec::<String>::new());
        assert_eq!(music.album_artists, Vec::<String>::new());
        assert_eq!(music.genres, Vec::<String>::new());
        assert!(!music.compilation);
        assert_eq!(music.title_sort, None);
        assert_eq!(music.mb_track_id, None);
        assert_eq!(music.replay_gain, None);
        assert_eq!(music.bpm, None);
        assert_eq!(music.isrc, Vec::<String>::new());
        assert_eq!(music.lyrics, None);
        assert_eq!(music.lyrics_path, None);
        assert_eq!(music.created, 0);
    }

    #[test]
    fn music_metadata_omits_empty_new_fields_when_serialized() {
        let music = MusicMetadata {
            title: "Song".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            size_bytes: 1,
            ..MusicMetadata::default()
        };
        let json = serde_json::to_string(&music).expect("serialize music metadata");
        assert!(!json.contains("\"artists\""));
        assert!(!json.contains("\"compilation\""));
        assert!(!json.contains("\"replay_gain\""));
        assert!(!json.contains("\"lyrics\""));
        assert!(json.contains("\"created\":0"));
        let parsed: MusicMetadata = serde_json::from_str(&json).expect("deserialize music metadata");
        assert_eq!(parsed, music);
    }

    #[test]
    fn legacy_movie_entry_json_still_loads() {
        let json = r#"{"uuid":"u1","file_path":"/movies/a.mkv","file_size":10,"file_modified":5,"metadata":{"type":"movie","title":"Old Film","source":"FilenameParsed","last_updated":7,"videos":null}}"#;
        let parsed: MetadataCacheEntry = serde_json::from_str(json).expect("legacy movie entry must load");
        assert_eq!(parsed.metadata.title(), "Old Film");
        assert!(parsed.metadata.is_movie());
    }
}
