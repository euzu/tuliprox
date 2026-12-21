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
    /// Unique (case-sensitive) name inputs select this directory by.
    /// Conversion from the DTO always fills it (derived where unset).
    pub name: String,
    pub content_type: LibraryContentType,
    pub recursive: bool,
    pub follow_symlinks: bool,
    /// Optional music file name pattern; empty means unset.
    /// Conversion from the DTO copies it unchanged.
    pub name_pattern: String,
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
    pub music_category: Arc<str>,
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
    pub supported_vod_extensions: Vec<String>,
    pub supported_audio_extensions: Vec<String>,
    pub metadata: LibraryMetadataConfig,
    pub playlist: LibraryPlaylistConfig,
    pub thumbnails: ThumbnailConfig,
    pub max_radio_transcodes: u16,
    pub max_channel_transcodes: u16,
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
/// Normalizes a configured VOD list and takes known audio extensions out
/// of it, as the DTO prepare does with a warning.
fn normalize_vod_extensions(raw: &[String]) -> Vec<String> { shared::defaults::take_known_audio_extensions(raw).0 }

impl From<&LibraryConfigDto> for LibraryConfig {
    fn from(dto: &LibraryConfigDto) -> Self {
        let names = shared::model::resolve_scan_directory_names_lenient(&dto.scan_directories);
        Self {
            enabled: dto.enabled,
            scan_directories: dto
                .scan_directories
                .iter()
                .zip(names)
                .map(|(d, name)| LibraryScanDirectory {
                    enabled: d.enabled,
                    path: d.path.clone(),
                    name,
                    content_type: d.content_type,
                    recursive: d.recursive,
                    follow_symlinks: d.follow_symlinks,
                    name_pattern: d.name_pattern.clone(),
                })
                .collect(),
            supported_vod_extensions: normalize_vod_extensions(&dto.supported_vod_extensions),
            supported_audio_extensions: shared::defaults::normalize_supported_extensions(
                &dto.supported_audio_extensions,
            ),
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
                music_category: dto.playlist.music_category.as_str().intern(),
            },
            thumbnails: ThumbnailConfig {
                enabled: dto.thumbnails.enabled,
                width: dto.thumbnails.width,
                height: dto.thumbnails.height,
            },
            max_radio_transcodes: dto.max_radio_transcodes,
            max_channel_transcodes: dto.max_channel_transcodes,
        }
    }
}

/// Every directory an input selects must exist, and only the `library`,
/// `music_library` and `tv_channel` inputs may select directories. The
/// error names the input and the directory.
pub fn validate_input_directories(
    inputs: &[std::sync::Arc<crate::model::ConfigInput>],
    scan_directories: &[LibraryScanDirectory],
) -> Result<(), TuliproxError> {
    for input in inputs {
        if input.directories.is_empty() {
            continue;
        }
        if !input.input_type.is_library() && !input.input_type.is_tv_channel() {
            return Err(TuliproxError::Config(format!(
                "Input '{}' uses directories, but only library, music_library and tv_channel inputs do",
                input.name
            )));
        }
        for name in &input.directories {
            if !scan_directories.iter().any(|dir| dir.name == name.as_ref()) {
                return Err(TuliproxError::Config(format!(
                    "Input '{}' references unknown library directory '{name}'",
                    input.name
                )));
            }
        }
    }
    Ok(())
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
    use super::{validate_input_directories, validate_library_paths_from_dto, LibraryScanDirectory};
    use crate::model::ConfigInput;
    use shared::model::{ConfigDto, InputType, LibraryConfigDto, LibraryScanDirectoryDto};
    use std::{
        sync::Arc,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn unique_missing_path() -> String {
        let nonce =
            SystemTime::now().duration_since(UNIX_EPOCH).expect("system time must be after unix epoch").as_nanos();
        std::env::temp_dir().join(format!("tuliprox-library-missing-{nonce}")).to_string_lossy().to_string()
    }

    /// Configured extensions lose dot, spaces and case but keep every scanner-matchable character.
    /// Known audio extensions leave the VOD list here too.
    #[test]
    fn supported_extensions_are_normalized_to_bare_lowercase() {
        let dto = LibraryConfigDto {
            supported_vod_extensions: [".MP3", "mkv", ".", "MPEG-2", "longextension"].map(str::to_string).to_vec(),
            supported_audio_extensions: [".MP3", " flac "].map(str::to_string).to_vec(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_vod_extensions, vec!["mkv", "mpeg-2", "longextension"]);
        assert_eq!(config.supported_audio_extensions, vec!["mp3", "flac"]);
    }

    #[test]
    fn vod_default_list_stays_the_vod_default() {
        let dto = LibraryConfigDto {
            supported_vod_extensions: shared::defaults::default_supported_vod_extensions(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_vod_extensions, shared::defaults::default_supported_vod_extensions());
        assert_eq!(config.supported_audio_extensions, shared::defaults::default_supported_audio_extensions());
    }

    #[test]
    fn uppercase_vod_default_list_is_normalized() {
        let dto = LibraryConfigDto {
            supported_vod_extensions: ["MP4", "MKV", "AVI", "MOV", "TS", "M4V", "WEBM"].map(str::to_string).to_vec(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_vod_extensions, shared::defaults::default_supported_vod_extensions());
        let decorated = LibraryConfigDto {
            supported_vod_extensions: [".MP4", " mkv ", "AVI", "MOV", "TS", "M4V", "WEBM"].map(str::to_string).to_vec(),
            ..Default::default()
        };
        let config = super::LibraryConfig::from(&decorated);
        assert_eq!(config.supported_vod_extensions, shared::defaults::default_supported_vod_extensions());
    }

    #[test]
    fn merged_old_list_in_vod_loses_its_audio_extensions() {
        let mut merged = shared::defaults::default_supported_vod_extensions();
        merged.extend(shared::defaults::AUDIO_EXTENSIONS.iter().map(|ext| (*ext).to_string()));
        let dto = LibraryConfigDto { supported_vod_extensions: merged, ..Default::default() };
        let config = super::LibraryConfig::from(&dto);
        assert_eq!(config.supported_vod_extensions, shared::defaults::default_supported_vod_extensions());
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

    fn scan_directories() -> Vec<LibraryScanDirectory> {
        vec![
            LibraryScanDirectory {
                enabled: true,
                path: "/media/movies".to_string(),
                name: "movies".to_string(),
                ..Default::default()
            },
            LibraryScanDirectory {
                enabled: true,
                path: "/media/music".to_string(),
                name: "music".to_string(),
                ..Default::default()
            },
        ]
    }

    fn input(name: &str, input_type: InputType, directories: &[&str]) -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            name: Arc::from(name),
            input_type,
            directories: directories.iter().map(|dir| Arc::from(*dir)).collect(),
            radio: None,
            ..ConfigInput::default()
        })
    }

    #[test]
    fn input_directories_accept_known_names_for_library_inputs() {
        let inputs = vec![
            input("video", InputType::Library, &["movies"]),
            input("music", InputType::MusicLibrary, &["music", "movies"]),
            input("all", InputType::Library, &[]),
        ];
        validate_input_directories(&inputs, &scan_directories()).expect("known names pass");
    }

    #[test]
    fn input_directories_accept_known_names_for_tv_channel_inputs() {
        let inputs = vec![input("tv", InputType::TvChannel, &["movies"])];
        validate_input_directories(&inputs, &scan_directories()).expect("known names pass for tv_channel");
    }

    #[test]
    fn input_directories_reject_unknown_names_naming_input_and_directory() {
        let inputs = vec![input("music", InputType::MusicLibrary, &["jazz"])];
        let err = validate_input_directories(&inputs, &scan_directories()).expect_err("unknown name must fail");
        assert!(err.to_string().contains("'music'"), "{err}");
        assert!(err.to_string().contains("'jazz'"), "{err}");
    }

    #[test]
    fn input_directories_reject_non_library_inputs() {
        let inputs = vec![input("list", InputType::M3u, &["movies"])];
        let err = validate_input_directories(&inputs, &scan_directories()).expect_err("wrong type must fail");
        assert!(err.to_string().contains("'list'"), "{err}");
    }

    #[test]
    fn core_config_names_scan_directories_from_the_dto() {
        let config = super::LibraryConfig::from(&LibraryConfigDto {
            scan_directories: vec![
                LibraryScanDirectoryDto { path: "/media/movies".to_string(), ..Default::default() },
                LibraryScanDirectoryDto { path: "/other/movies".to_string(), ..Default::default() },
            ],
            ..LibraryConfigDto::default()
        });
        let names: Vec<&str> = config.scan_directories.iter().map(|dir| dir.name.as_str()).collect();
        assert_eq!(names, vec!["movies", "movies-2"]);
    }
}
