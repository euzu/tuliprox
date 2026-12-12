use crate::model::macros;
use shared::{
    defaults::DEFAULT_STORAGE_DIR,
    error::TuliproxError,
    model::{ConfigDto, LibraryConfigDto, LibraryContentType, LibraryMetadataFormat},
    utils::Internable,
};
use std::{path::PathBuf, sync::Arc};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryScanDirectory {
    pub enabled: bool,
    pub path: String,
    pub content_type: LibraryContentType,
    pub recursive: bool,
    pub follow_symlinks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryMetadataConfig {
    pub read_existing: LibraryMetadataReadConfig,
    pub fallback_to_filename: bool,
    pub formats: Vec<LibraryMetadataFormat>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryMetadataReadConfig {
    pub kodi: bool,
    pub jellyfin: bool,
    pub plex: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryPlaylistConfig {
    pub movie_category: Arc<str>,
    pub series_category: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailConfig {
    pub enabled: bool,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryConfig {
    pub enabled: bool,
    pub scan_directories: Vec<LibraryScanDirectory>,
    pub supported_extensions: Vec<String>,
    pub metadata: LibraryMetadataConfig,
    pub playlist: LibraryPlaylistConfig,
    pub thumbnails: ThumbnailConfig,
}

impl LibraryConfig {
    fn canonicalize_scan_directory_path(path: &str, storage_dir: &str) -> Result<String, TuliproxError> {
        let path = path.trim();
        if path.is_empty() {
            return Err(TuliproxError::Config("Library scan directory path cannot be empty".to_string()));
        }

        let scan_path = PathBuf::from(path);
        let scan_path = if scan_path.is_relative() { PathBuf::from(storage_dir).join(scan_path) } else { scan_path };

        match scan_path.canonicalize() {
            Ok(path_buf) => Ok(path_buf.to_string_lossy().to_string()),
            Err(err) => Err(TuliproxError::Config(format!("Failed to canonicalize directory path {path}: {err}"))),
        }
    }

    fn canonicalize_scan_directories(&mut self, storage_dir: &str) -> Result<(), TuliproxError> {
        for dir in &mut self.scan_directories {
            dir.path = Self::canonicalize_scan_directory_path(&dir.path, storage_dir)?;
        }
        Ok(())
    }

    pub fn prepare(&mut self, storage_dir: &str) -> Result<(), TuliproxError> {
        if self.enabled {
            self.canonicalize_scan_directories(storage_dir)?;
        }
        Ok(())
    }
}

// impl Default for LibraryConfig {
//     fn default() -> Self {
//         Self::from(&LibraryConfigDto::default())
//     }
// }

macros::from_impl!(LibraryConfig);

/// Normalizes a configured library extension to the form the scanner compares against.
///
/// The scanner matches the lowercased `Path::extension` of each file, so only surrounding
/// whitespace, one leading dot and case are dropped. Other characters (`mpeg-2`) and long
/// extensions are kept. Returns `None` for an entry that names no extension.
/// Normalizes configured extensions and upgrades a stored legacy default
/// list to the current default so audio files scan in music directories.
fn normalize_supported_extensions(raw: &[String]) -> Vec<String> {
    shared::defaults::upgrade_legacy_supported_extensions(raw)
}

impl From<&LibraryConfigDto> for LibraryConfig {
    fn from(dto: &LibraryConfigDto) -> Self {
        Self {
            enabled: dto.enabled,
            scan_directories: dto
                .scan_directories
                .iter()
                .map(|d| LibraryScanDirectory {
                    enabled: d.enabled,
                    path: d.path.clone(),
                    content_type: d.content_type,
                    recursive: d.recursive,
                    follow_symlinks: d.follow_symlinks,
                })
                .collect(),
            supported_extensions: normalize_supported_extensions(&dto.supported_extensions),
            metadata: LibraryMetadataConfig {
                read_existing: LibraryMetadataReadConfig {
                    kodi: dto.metadata.read_existing.kodi,
                    jellyfin: dto.metadata.read_existing.jellyfin,
                    plex: dto.metadata.read_existing.plex,
                },
                fallback_to_filename: dto.metadata.fallback_to_filename,
                formats: dto.metadata.formats.clone(),
            },
            playlist: LibraryPlaylistConfig {
                movie_category: dto.playlist.movie_category.as_str().intern(),
                series_category: dto.playlist.series_category.as_str().intern(),
            },
            thumbnails: ThumbnailConfig {
                enabled: dto.thumbnails.enabled,
                width: dto.thumbnails.width,
                height: dto.thumbnails.height,
            },
        }
    }
}

pub fn validate_library_paths_from_dto(cfg: &ConfigDto) -> Result<(), TuliproxError> {
    let Some(library_dto) = cfg.library.as_ref() else {
        return Ok(());
    };

    let mut library_cfg = LibraryConfig::from(library_dto);
    let storage_dir =
        cfg.storage_dir.as_deref().map(str::trim).filter(|dir| !dir.is_empty()).unwrap_or(DEFAULT_STORAGE_DIR);
    // Always validate configured scan directories, even when library is disabled.
    // This prevents persisting invalid paths that would later break startup when enabled.
    if library_cfg.enabled {
        library_cfg.prepare(storage_dir)?;
    } else {
        library_cfg.canonicalize_scan_directories(storage_dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_library_paths_from_dto;
    use shared::model::{ConfigDto, LibraryConfigDto, LibraryScanDirectoryDto};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_missing_path() -> String {
        let nonce =
            SystemTime::now().duration_since(UNIX_EPOCH).expect("system time must be after unix epoch").as_nanos();
        std::env::temp_dir().join(format!("tuliprox-library-missing-{nonce}")).to_string_lossy().to_string()
    }

    /// Configured extensions lose dot, spaces and case but keep every scanner-matchable character.
    #[test]
    fn supported_extensions_are_normalized_to_bare_lowercase() {
        let dto = LibraryConfigDto {
            supported_extensions: [".MP3", " flac ", "mkv", ".", "MPEG-2", "longextension"]
                .map(str::to_string)
                .to_vec(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_extensions, vec!["mp3", "flac", "mkv", "mpeg-2", "longextension"]);
    }

    #[test]
    fn legacy_default_extensions_upgrade_to_current_default() {
        let dto = LibraryConfigDto {
            supported_extensions: shared::defaults::LEGACY_DEFAULT_SUPPORTED_LIBRARY_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_extensions, shared::defaults::default_supported_library_extensions());
    }

    #[test]
    fn uppercase_legacy_default_extensions_upgrade_to_current_default() {
        let dto = LibraryConfigDto {
            supported_extensions: ["MP4", "MKV", "AVI", "MOV", "TS", "M4V", "WEBM"].map(str::to_string).to_vec(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_extensions, shared::defaults::default_supported_library_extensions());
        let decorated = LibraryConfigDto {
            supported_extensions: [".MP4", " mkv ", "AVI", "MOV", "TS", "M4V", "WEBM"].map(str::to_string).to_vec(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&decorated);
        assert_eq!(config.supported_extensions, shared::defaults::default_supported_library_extensions());
    }

    #[test]
    fn validate_library_paths_rejects_missing_scan_directory() {
        let cfg = ConfigDto {
            storage_dir: Some(
                std::env::current_dir().expect("current_dir should be available").to_string_lossy().to_string(),
            ),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![LibraryScanDirectoryDto { path: unique_missing_path(), ..Default::default() }],
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = validate_library_paths_from_dto(&cfg).expect_err("missing scan directory must be rejected");
        assert!(err.to_string().contains("Failed to canonicalize directory path"));
    }

    #[test]
    fn validate_library_paths_rejects_missing_scan_directory_even_when_disabled() {
        let cfg = ConfigDto {
            storage_dir: Some(
                std::env::current_dir().expect("current_dir should be available").to_string_lossy().to_string(),
            ),
            library: Some(LibraryConfigDto {
                enabled: false,
                scan_directories: vec![LibraryScanDirectoryDto { path: unique_missing_path(), ..Default::default() }],
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = validate_library_paths_from_dto(&cfg)
            .expect_err("missing scan directory must be rejected even when disabled");
        assert!(err.to_string().contains("Failed to canonicalize directory path"));
    }

    #[test]
    fn validate_library_paths_accepts_existing_scan_directory() {
        let cfg = ConfigDto {
            storage_dir: Some(
                std::env::current_dir().expect("current_dir should be available").to_string_lossy().to_string(),
            ),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: tempfile::env::temp_dir().to_string_lossy().to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };

        validate_library_paths_from_dto(&cfg).expect("existing scan directory should pass validation");
    }
}
