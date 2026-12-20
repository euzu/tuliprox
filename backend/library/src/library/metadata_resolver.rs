use crate::{
    library::{
        metadata::{MediaMetadata, MetadataSource, MovieMetadata, SeriesMetadata},
        scanner::ScannedMediaFile,
        tmdb_client::TmdbClient,
        MediaGroup, MetadataStorage,
    },
    ptt::{ptt_parse_title, PttMetadata},
};
use log::{debug, error, warn};
use shared::{defaults::TMDB_API_KEY, utils::clean_playlist_title};
use tuliprox_core::model::{LibraryConfig, MetadataUpdateConfig};

// Metadata resolver that tries multiple sources to get video metadata
pub struct MetadataResolver {
    tmdb_client: Option<TmdbClient>,
    fallback_to_filename: bool,
}

impl MetadataResolver {
    // Creates a new metadata resolver from configuration
    pub fn new(
        library_config: Option<&LibraryConfig>,
        metadata_update_config: Option<&MetadataUpdateConfig>,
        client: reqwest::Client,
    ) -> Self {
        let storage = metadata_update_config.map(|c| MetadataStorage::new(std::path::PathBuf::from(&c.cache_path)));
        Self::from_config(library_config, metadata_update_config, client, storage)
    }

    pub fn from_config(
        library_config: Option<&LibraryConfig>,
        metadata_update_config: Option<&MetadataUpdateConfig>,
        client: reqwest::Client,
        storage: Option<MetadataStorage>,
    ) -> Self {
        let tmdb_client = match metadata_update_config.filter(|config| config.tmdb.enabled) {
            Some(config) => {
                if let Some(tmdb_storage) = storage {
                    let api_key =
                        config.tmdb.api_key.as_ref().map_or_else(|| TMDB_API_KEY.to_string(), ToString::to_string);
                    Some(TmdbClient::new(api_key, &config.tmdb, client, tmdb_storage))
                } else {
                    warn!("TMDB is enabled but metadata storage is unavailable; TMDB resolver is disabled.");
                    None
                }
            }
            None => None,
        };

        Self { tmdb_client, fallback_to_filename: library_config.is_some_and(|c| c.metadata.fallback_to_filename) }
    }

    /// Resolves metadata for a video file using the available sources.
    pub async fn resolve(&self, group: &MediaGroup) -> Option<MediaMetadata> {
        debug!("Resolving metadata for: {group}");

        // Select the representative file and any metadata already attached to it.
        // Music tracks never resolve here: processing builds them from
        // embedded tags and folder names without any network lookup.
        let (is_movie, Some(file), metadata) = (match group {
            MediaGroup::Movie { file, metadata } => (true, Some(file), metadata.as_ref()),
            MediaGroup::Series { show_key: _, episodes } => {
                let episode = episodes.first()?;
                (false, Some(&episode.file), episode.metadata.as_ref())
            }
            MediaGroup::Track { .. } => return None,
        }) else {
            return None;
        };

        self.resolve_internal(is_movie, metadata, Some(file), true).await
    }

    /// Public helper to resolve metadata purely from a title string (Main entry point for Xtream Processors)
    pub async fn resolve_from_title(
        &self,
        title: &str,
        known_tmdb_id: Option<u32>,
        is_movie: bool,
        resolve_from_tmdb: bool,
    ) -> Option<MediaMetadata> {
        // If the title is empty or just whitespace, we can't search.
        if title.trim().is_empty() {
            return None;
        }

        // Clean common IPTV prefixes before parsing
        let cleaned_title = clean_playlist_title(title);

        let mut metadata = ptt_parse_title(&cleaned_title);

        // Fallback: If PTT parser stripped everything (e.g. unusual formatting), use original title
        if metadata.title.is_empty() {
            metadata.title = if cleaned_title.trim().is_empty() { title.to_string() } else { cleaned_title };
        }

        // Inject the known ID if available to prevent unnecessary name search
        if known_tmdb_id.is_some() {
            metadata.tmdb = known_tmdb_id;
        }
        self.resolve_internal(is_movie, &metadata, None, resolve_from_tmdb).await
    }

    // Internal logic shared by both resolve methods
    async fn resolve_internal(
        &self,
        is_movie: bool,
        metadata: &PttMetadata,
        file: Option<&ScannedMediaFile>,
        resolve_from_tmdb: bool,
    ) -> Option<MediaMetadata> {
        if resolve_from_tmdb {
            // Try TMDB if enabled
            if let Some(ref tmdb) = self.tmdb_client {
                // Determine if we should use file-based logic or pure title/stream logic
                let result = if let Some(f) = file {
                    self.resolve_from_tmdb_file(is_movie, metadata, tmdb, f).await
                } else {
                    self.resolve_from_tmdb_title(is_movie, metadata, tmdb).await
                };

                match result {
                    Ok(Some(metadata)) => {
                        if let Some(f) = file {
                            debug!("Found TMDB metadata for: {}", f.file_path);
                        } else {
                            debug!("Found TMDB metadata for title: {}", metadata.title());
                        }
                        return Some(metadata);
                    }
                    Ok(None) => {
                        // continue to fallback
                    }
                    Err(err) => error!("Error resolving TMDB metadata: {err}"),
                }
            }
        }

        // TODO: Add NFO support for series.
        // if classification == MediaClassification::Movie {
        //     // Prefer metadata from an existing NFO file.
        //     if let Some(metadata) = NfoReader::read_metadata(&file.path).await {
        //         info!("Found NFO metadata for: {}", file.file_path);
        //         return Some(metadata);
        //     }
        // }

        // Fall back to filename parsing when configured.
        if self.fallback_to_filename {
            if let Some(f) = file {
                debug!("Using filename-based metadata for: {}", f.file_path);
            }
            Some(Self::resolve_from_filename(is_movie, metadata, file))
        } else {
            if let Some(f) = file {
                warn!("No metadata found for: {}", f.file_path);
            }
            None
        }
    }

    // Attempts to resolve metadata from TMDB using a local file context (allowing parent directory fallback)
    async fn resolve_from_tmdb_file(
        &self,
        movie: bool,
        metadata: &PttMetadata,
        tmdb: &TmdbClient,
        file: &ScannedMediaFile,
    ) -> Result<Option<MediaMetadata>, String> {
        if movie {
            tmdb.search_movie(metadata.tmdb, metadata.title.as_str(), metadata.year).await
        } else {
            let (series_year, tmdb_id) = if metadata.year.is_some() {
                (metadata.year, metadata.tmdb)
            } else {
                // Try to extract year from parent directory if available
                file.path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).map_or((None, None), |s| {
                    let ptt = ptt_parse_title(s);
                    (ptt.year, ptt.tmdb)
                })
            };
            tmdb.search_series(tmdb_id, metadata.title.as_str(), series_year).await
        }
    }

    // Attempts to resolve metadata from TMDB using only the parsed title/metadata (for streams)
    async fn resolve_from_tmdb_title(
        &self,
        movie: bool,
        metadata: &PttMetadata,
        tmdb: &TmdbClient,
    ) -> Result<Option<MediaMetadata>, String> {
        if movie {
            tmdb.search_movie(metadata.tmdb, metadata.title.as_str(), metadata.year).await
        } else {
            tmdb.search_series(metadata.tmdb, metadata.title.as_str(), metadata.year).await
        }
    }

    // Creates basic metadata from filename parsing.
    // Falls back to the file stem when the parsed title is empty or purely numeric
    // (e.g. date-based filenames like "2026-02-15 10-21-20.mkv" where PTT extracts "15").
    fn resolve_from_filename(movie: bool, metadata: &PttMetadata, file: Option<&ScannedMediaFile>) -> MediaMetadata {
        let timestamp = chrono::Utc::now().timestamp();

        let title = if metadata.title.is_empty() || metadata.title.chars().all(|c| c.is_ascii_digit()) {
            file.map_or_else(
                || metadata.title.clone(),
                |f| f.path.file_stem().and_then(|s| s.to_str()).unwrap_or(&f.file_name).to_string(),
            )
        } else {
            metadata.title.clone()
        };

        if movie {
            MediaMetadata::Movie(MovieMetadata {
                title,
                year: metadata.year,
                tmdb_id: metadata.tmdb,
                tvdb_id: metadata.tvdb,
                source: MetadataSource::FilenameParsed,
                last_updated: timestamp,
                ..MovieMetadata::default()
            })
        } else {
            MediaMetadata::Series(SeriesMetadata {
                title,
                year: metadata.year,
                tmdb_id: metadata.tmdb,
                tvdb_id: metadata.tvdb,
                source: MetadataSource::FilenameParsed,
                last_updated: timestamp,
                ..SeriesMetadata::default()
            })
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{MediaClassification, MediaClassifier};
    use shared::utils::Internable;
    use std::{path::PathBuf, time::Duration};
    use tuliprox_core::model::{
        LibraryMetadataConfig, LibraryMetadataReadConfig, LibraryPlaylistConfig, MetadataUpdateConfig, TmdbConfig,
    };

    fn create_test_library_config(fallback_filename: bool) -> LibraryConfig {
        LibraryConfig {
            enabled: true,
            scan_directories: vec![],
            supported_vod_extensions: vec![],
            supported_audio_extensions: vec![],
            metadata: LibraryMetadataConfig {
                read_existing: LibraryMetadataReadConfig { kodi: true, jellyfin: true, plex: true },
                fallback_to_filename: fallback_filename,
                formats: vec![],
            },
            playlist: LibraryPlaylistConfig {
                movie_category: "Movies".intern(),
                series_category: "Series".intern(),
                music_category: "Music".intern(),
            },
            thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            max_radio_transcodes: 4,
            max_channel_transcodes: 2,
        }
    }

    fn create_test_metadata_update_config(tmdb_enabled: bool) -> MetadataUpdateConfig {
        MetadataUpdateConfig {
            tmdb: TmdbConfig {
                enabled: tmdb_enabled,
                api_key: if tmdb_enabled { Some("test_key".to_string()) } else { None },
                rate_limit_ms: 250,
                cache_duration_days: 0,
                language: "en-US".to_string(),
                ..TmdbConfig::default()
            },
            ..MetadataUpdateConfig::default()
        }
    }

    fn create_test_file(name: &str) -> ScannedMediaFile {
        ScannedMediaFile {
            path: PathBuf::from(format!("/test/{name}")),
            file_path: format!("/test/{name}"),
            file_name: name.to_string(),
            extension: "mkv".to_string(),
            is_audio: false,
            size_bytes: 1024,
            modified_timestamp: 0,
            content_type: shared::model::LibraryContentType::Auto,
            relative_folders: Vec::new(),
            name_pattern: None,
        }
    }

    #[tokio::test]
    async fn test_resolve_from_filename_movie() {
        let library_config = create_test_library_config(true);
        let metadata_update_config = create_test_metadata_update_config(false);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let resolver = MetadataResolver::from_config(
            Some(&library_config),
            Some(&metadata_update_config),
            client,
            Some(MetadataStorage::new(PathBuf::from("/tmp"))),
        );
        let file = create_test_file("The.Matrix.1999.1080p.mkv");
        let metadata = match MediaClassifier::classify(&file, &mut std::collections::HashMap::new()) {
            MediaClassification::Movie { metadata, .. } | MediaClassification::Series { metadata, .. } => metadata,
            MediaClassification::Music { .. } => panic!("Did not expect Music classification"),
            MediaClassification::Recording { .. } => panic!("Did not expect Recording classification"),
        };
        let group = MediaGroup::Movie { file, metadata: Box::new(metadata) };

        let metadata = resolver.resolve(&group).await;
        assert!(metadata.is_some());

        if let Some(MediaMetadata::Movie(movie)) = metadata {
            assert_eq!(movie.title, "The Matrix");
            assert_eq!(movie.year, Some(1999));
            assert_eq!(movie.source, MetadataSource::FilenameParsed);
        } else {
            panic!("Expected movie metadata");
        }
    }

    #[tokio::test]
    async fn test_resolve_from_title_stream() {
        let library_config = create_test_library_config(true);
        let metadata_update_config = create_test_metadata_update_config(false);
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let resolver = MetadataResolver::from_config(
            Some(&library_config),
            Some(&metadata_update_config),
            client,
            Some(MetadataStorage::new(PathBuf::from("/tmp"))),
        );

        let metadata = resolver.resolve_from_title("Inception.2010", None, true, true).await;
        assert!(metadata.is_some());

        if let Some(MediaMetadata::Movie(movie)) = metadata {
            assert_eq!(movie.title, "Inception");
            assert_eq!(movie.year, Some(2010));
            assert_eq!(movie.source, MetadataSource::FilenameParsed);
        } else {
            panic!("Expected movie metadata");
        }
    }

    #[tokio::test]
    async fn test_fallback_disabled() {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let library_config = create_test_library_config(false);
        let metadata_update_config = create_test_metadata_update_config(false);
        let resolver = MetadataResolver::from_config(
            Some(&library_config),
            Some(&metadata_update_config),
            client,
            Some(MetadataStorage::new(PathBuf::from("/tmp"))),
        );
        let file = create_test_file("343jfkjh4789dkjfh934z3.Movie.mkv");
        let metadata = match MediaClassifier::classify(&file, &mut std::collections::HashMap::new()) {
            MediaClassification::Movie { metadata, .. } | MediaClassification::Series { metadata, .. } => metadata,
            MediaClassification::Music { .. } => panic!("Did not expect Music classification"),
            MediaClassification::Recording { .. } => panic!("Did not expect Recording classification"),
        };
        let group = MediaGroup::Movie { file, metadata: Box::new(metadata) };

        let metadata = resolver.resolve(&group).await;
        assert!(metadata.is_none());
    }
}
