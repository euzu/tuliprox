use crate::{
    defaults::{
        default_as_true, default_movie_category, default_series_category, default_storage_formats,
        default_supported_library_extensions, default_thumbnail_height, default_thumbnail_width,
        is_default_supported_library_extensions, is_legacy_default_supported_library_extensions, is_true,
        normalize_supported_extensions,
    },
    error::TuliproxError,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub scan_directories: Vec<LibraryScanDirectoryDto>,
    #[serde(
        default = "default_supported_library_extensions",
        skip_serializing_if = "is_default_supported_library_extensions"
    )]
    pub supported_extensions: Vec<String>,
    #[serde(default)]
    pub metadata: LibraryMetadataConfigDto,
    #[serde(default)]
    pub playlist: LibraryPlaylistConfigDto,
    #[serde(default, skip_serializing_if = "ThumbnailConfigDto::is_empty")]
    pub thumbnails: ThumbnailConfigDto,
}

impl LibraryConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && self.scan_directories.is_empty()
            && is_default_supported_library_extensions(&self.supported_extensions)
            && self.metadata.is_empty()
            && self.playlist.is_empty()
            && self.thumbnails.is_empty()
    }
    pub fn clean(&mut self) {
        self.scan_directories.retain(|d| !d.path.trim().is_empty());
        self.metadata.clean();
        self.playlist.clean();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryScanDirectoryDto {
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    pub path: String,
    #[serde(default)]
    pub content_type: LibraryContentType,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub recursive: bool,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub follow_symlinks: bool,
}
impl Default for LibraryScanDirectoryDto {
    fn default() -> Self {
        Self {
            enabled: true,
            path: String::new(),
            content_type: LibraryContentType::default(),
            recursive: true,
            follow_symlinks: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LibraryContentType {
    #[default]
    Auto,
    Movie,
    Series,
    /// DVR recordings form a distinct content category. The
    /// catalog projection wires the rendering; later releases
    /// attach the actual projection. The variant is added here so
    /// the configuration schema can carry the new category today.
    Recording,
    /// Audio tracks. The scanner catalogs only audio files in
    /// music directories; `auto` directories classify by extension.
    Music,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct LibraryMetadataConfigDto {
    #[serde(default)]
    pub read_existing: LibraryMetadataReadConfigDto,
    #[serde(default = "default_as_true")]
    pub fallback_to_filename: bool,
    #[serde(default = "default_storage_formats", skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<LibraryMetadataFormat>,
}

impl LibraryMetadataConfigDto {
    pub fn is_empty(&self) -> bool {
        self.fallback_to_filename && self.read_existing.is_empty() && self.formats.is_empty()
    }
    pub fn clean(&mut self) {}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryMetadataReadConfigDto {
    #[serde(default = "default_as_true")]
    pub kodi: bool,
    #[serde(default = "default_as_true")]
    pub jellyfin: bool,
    #[serde(default = "default_as_true")]
    pub plex: bool,
}

impl LibraryMetadataReadConfigDto {
    pub fn is_empty(&self) -> bool { self.kodi && self.jellyfin && self.plex }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LibraryMetadataFormat {
    Nfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryPlaylistConfigDto {
    #[serde(default = "default_movie_category")]
    pub movie_category: String,
    #[serde(default = "default_series_category")]
    pub series_category: String,
}

impl LibraryPlaylistConfigDto {
    pub fn is_empty(&self) -> bool {
        self.movie_category == default_movie_category() && self.series_category == default_series_category()
    }
    pub fn prepare(&mut self) {
        if self.movie_category.trim().is_empty() {
            self.movie_category = default_movie_category();
        }
        if self.series_category.trim().is_empty() {
            self.series_category = default_series_category();
        }
    }
    pub fn clean(&mut self) { self.prepare(); }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ThumbnailConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_thumbnail_width")]
    pub width: u32,
    #[serde(default = "default_thumbnail_height")]
    pub height: u32,
}

impl Default for ThumbnailConfigDto {
    fn default() -> Self {
        Self { enabled: false, width: default_thumbnail_width(), height: default_thumbnail_height() }
    }
}

impl ThumbnailConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled && self.width == default_thumbnail_width() && self.height == default_thumbnail_height()
    }
}

impl Default for LibraryPlaylistConfigDto {
    fn default() -> Self {
        Self { movie_category: default_movie_category(), series_category: default_series_category() }
    }
}

impl Default for LibraryConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            scan_directories: Vec::new(),
            supported_extensions: default_supported_library_extensions(),
            metadata: LibraryMetadataConfigDto::default(),
            playlist: LibraryPlaylistConfigDto::default(),
            thumbnails: ThumbnailConfigDto::default(),
        }
    }
}

impl LibraryConfigDto {
    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.playlist.prepare();

        // Normalize first. An empty result or a stored legacy default
        // list upgrades to the current default so audio files scan.
        let normalized = normalize_supported_extensions(&self.supported_extensions);
        if normalized.is_empty() || is_legacy_default_supported_library_extensions(&normalized) {
            self.supported_extensions = default_supported_library_extensions();
        } else {
            self.supported_extensions = normalized;
        }

        // Validate enabled state
        if self.enabled && self.scan_directories.is_empty() {
            return Err(TuliproxError::ConfigLibrary("Library enabled but no scan_directories configured".to_string()));
        }

        // Validate scan directories
        for dir in &self.scan_directories {
            if dir.path.is_empty() {
                return Err(TuliproxError::ConfigLibrary("Library scan directory path cannot be empty".to_string()));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        default_movie_category, default_series_category, LibraryConfigDto, LibraryContentType,
        LibraryPlaylistConfigDto, LibraryScanDirectoryDto,
    };
    use crate::defaults::{default_supported_library_extensions, LEGACY_DEFAULT_SUPPORTED_LIBRARY_EXTENSIONS};

    #[test]
    fn playlist_default_uses_default_categories() {
        let playlist = LibraryPlaylistConfigDto::default();
        assert_eq!(playlist.movie_category, default_movie_category());
        assert_eq!(playlist.series_category, default_series_category());
    }

    #[test]
    fn playlist_prepare_sets_default_categories_when_empty() {
        let mut playlist =
            LibraryPlaylistConfigDto { movie_category: String::new(), series_category: "   ".to_string() };
        playlist.prepare();
        assert_eq!(playlist.movie_category, default_movie_category());
        assert_eq!(playlist.series_category, default_series_category());
    }

    /// The DTO default follows symlinks.
    #[test]
    fn scan_directory_default_has_follow_symlinks_true() {
        let dir = LibraryScanDirectoryDto::default();
        assert!(dir.follow_symlinks);
    }

    /// The default `true` is omitted when serializing and restored when parsing.
    #[test]
    fn scan_directory_serialization_omits_follow_symlinks_when_true() {
        let dir = LibraryScanDirectoryDto {
            enabled: true,
            path: "/media".to_string(),
            content_type: LibraryContentType::Movie,
            recursive: true,
            follow_symlinks: true,
        };
        let yaml = serde_saphyr::to_string(&dir).expect("serialize");
        assert!(!yaml.contains("follow_symlinks"));

        let deserialized: LibraryScanDirectoryDto = serde_saphyr::from_str(&yaml).expect("deserialize");
        assert!(deserialized.follow_symlinks);
    }

    /// `false` is serialized explicitly and parsed back.
    #[test]
    fn scan_directory_serialization_includes_follow_symlinks_when_false() {
        let dir = LibraryScanDirectoryDto {
            enabled: true,
            path: "/media".to_string(),
            content_type: LibraryContentType::Movie,
            recursive: true,
            follow_symlinks: false,
        };
        let yaml = serde_saphyr::to_string(&dir).expect("serialize");
        assert!(yaml.contains("follow_symlinks: false"));

        let deserialized: LibraryScanDirectoryDto = serde_saphyr::from_str(&yaml).expect("deserialize");
        assert!(!deserialized.follow_symlinks);
    }

    #[test]
    fn music_content_type_uses_lowercase_music_name() {
        let parsed: LibraryContentType = serde_json::from_value(serde_json::json!("music")).expect("parse music");
        assert_eq!(parsed, LibraryContentType::Music);
        assert_eq!(
            serde_json::to_value(LibraryContentType::Music).expect("serialize music"),
            serde_json::json!("music")
        );
    }

    #[test]
    fn prepare_upgrades_legacy_default_extensions_to_current_default() {
        let mut dto = LibraryConfigDto {
            supported_extensions: LEGACY_DEFAULT_SUPPORTED_LIBRARY_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_extensions, default_supported_library_extensions());
    }

    #[test]
    fn prepare_dot_only_extensions_become_defaults() {
        let mut dto = LibraryConfigDto { supported_extensions: vec![".".to_string()], ..LibraryConfigDto::default() };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_extensions, default_supported_library_extensions());
    }

    #[test]
    fn prepare_keeps_custom_extensions() {
        let mut dto = LibraryConfigDto {
            supported_extensions: vec!["mkv".to_string(), "mp3".to_string()],
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_extensions, vec!["mkv".to_string(), "mp3".to_string()]);
    }
}
