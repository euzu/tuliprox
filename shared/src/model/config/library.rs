use crate::{
    defaults::{
        default_as_true, default_movie_category, default_music_category, default_series_category,
        default_storage_formats, default_supported_audio_extensions, default_supported_vod_extensions,
        default_thumbnail_height, default_thumbnail_width, is_default_supported_audio_extensions,
        is_default_supported_vod_extensions, is_true, normalize_supported_extensions, take_known_audio_extensions,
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
        default = "default_supported_vod_extensions",
        skip_serializing_if = "is_default_supported_vod_extensions",
        alias = "supported_extensions"
    )]
    pub supported_vod_extensions: Vec<String>,
    #[serde(
        default = "default_supported_audio_extensions",
        skip_serializing_if = "is_default_supported_audio_extensions"
    )]
    pub supported_audio_extensions: Vec<String>,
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
            && is_default_supported_vod_extensions(&self.supported_vod_extensions)
            && is_default_supported_audio_extensions(&self.supported_audio_extensions)
            && self.metadata.is_empty()
            && self.playlist.is_empty()
            && self.thumbnails.is_empty()
    }

    /// Normalizes both extension lists, drops known audio extensions from
    /// the VOD list with one warning, restores an empty list to its
    /// default, and rejects an extension that is in both lists.
    pub fn prepare_extensions(&mut self) -> Result<(), TuliproxError> {
        let audio = normalize_supported_extensions(&self.supported_audio_extensions);
        self.supported_audio_extensions = if audio.is_empty() { default_supported_audio_extensions() } else { audio };

        let (kept, removed) = take_known_audio_extensions(&self.supported_vod_extensions);
        if !removed.is_empty() {
            log::warn!(
                "Library VOD extensions {} belong to supported_audio_extensions and were removed from supported_vod_extensions",
                removed.join(", ")
            );
        }
        let vod = if kept.is_empty() { default_supported_vod_extensions() } else { kept };

        let overlap: Vec<&String> = vod.iter().filter(|ext| self.supported_audio_extensions.contains(ext)).collect();
        if !overlap.is_empty() {
            let names: Vec<&str> = overlap.iter().map(|ext| ext.as_str()).collect();
            return Err(TuliproxError::ConfigLibrary(format!(
                "Library extension '{}' is in both supported_vod_extensions and supported_audio_extensions",
                names.join("', '")
            )));
        }
        self.supported_vod_extensions = vod;
        Ok(())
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
    /// Name inputs select this directory by. Optional in the file;
    /// `prepare` fills in the derived name (see
    /// [`resolve_scan_directory_names`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default)]
    pub content_type: LibraryContentType,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub recursive: bool,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub follow_symlinks: bool,
}
/// The name and content type of one scan directory. This is the
/// part of the library config a user with `SourceRead` needs to
/// select directories on an input; paths stay behind `ConfigRead`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LibraryDirectoryInfoDto {
    pub name: String,
    #[serde(default)]
    pub content_type: LibraryContentType,
}

impl Default for LibraryScanDirectoryDto {
    fn default() -> Self {
        Self {
            enabled: true,
            path: String::new(),
            name: String::new(),
            content_type: LibraryContentType::default(),
            recursive: true,
            follow_symlinks: true,
        }
    }
}

/// The default name of a scan directory without one: the last path
/// component, or `root` for a path that has none (a filesystem root).
pub fn derived_scan_directory_name(path: &str) -> String {
    let trimmed = path.trim();
    std::path::Path::new(trimmed)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| "root".to_string(), ToString::to_string)
}

fn resolve_names(dirs: &[LibraryScanDirectoryDto], strict: bool) -> Result<Vec<String>, TuliproxError> {
    let mut used = std::collections::HashSet::new();
    let mut names = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let explicit = dir.name.trim();
        let base = if explicit.is_empty() { derived_scan_directory_name(&dir.path) } else { explicit.to_string() };
        if used.contains(&base) {
            if strict && !explicit.is_empty() {
                return Err(TuliproxError::ConfigLibrary(format!(
                    "Library scan directory name '{base}' is used more than once"
                )));
            }
            let mut suffix = 2u32;
            loop {
                let candidate = format!("{base}-{suffix}");
                if !used.contains(&candidate) {
                    used.insert(candidate.clone());
                    names.push(candidate);
                    break;
                }
                suffix = suffix.saturating_add(1);
            }
        } else {
            used.insert(base.clone());
            names.push(base);
        }
    }
    Ok(names)
}

/// Final scan directory names in config order. An explicit name must be
/// unique (case-sensitive); a derived name gains a numeric suffix
/// (`-2`, `-3`, ...) until it is free.
pub fn resolve_scan_directory_names(dirs: &[LibraryScanDirectoryDto]) -> Result<Vec<String>, TuliproxError> {
    resolve_names(dirs, true)
}

/// Non-failing variant for runtime conversion, where the strict
/// duplicate check already ran at `prepare` time: every collision
/// gains a numeric suffix instead.
pub fn resolve_scan_directory_names_lenient(dirs: &[LibraryScanDirectoryDto]) -> Vec<String> {
    resolve_names(dirs, false).unwrap_or_default()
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
    #[serde(default = "default_music_category")]
    pub music_category: String,
}

impl LibraryPlaylistConfigDto {
    pub fn is_empty(&self) -> bool {
        self.movie_category == default_movie_category()
            && self.series_category == default_series_category()
            && self.music_category == default_music_category()
    }
    pub fn prepare(&mut self) {
        if self.movie_category.trim().is_empty() {
            self.movie_category = default_movie_category();
        }
        if self.series_category.trim().is_empty() {
            self.series_category = default_series_category();
        }
        if self.music_category.trim().is_empty() {
            self.music_category = default_music_category();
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
        Self {
            movie_category: default_movie_category(),
            series_category: default_series_category(),
            music_category: default_music_category(),
        }
    }
}

impl Default for LibraryConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            scan_directories: Vec::new(),
            supported_vod_extensions: default_supported_vod_extensions(),
            supported_audio_extensions: default_supported_audio_extensions(),
            metadata: LibraryMetadataConfigDto::default(),
            playlist: LibraryPlaylistConfigDto::default(),
            thumbnails: ThumbnailConfigDto::default(),
        }
    }
}

impl LibraryConfigDto {
    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.playlist.prepare();

        self.prepare_extensions()?;

        // Fill in scan directory names (derived where unset) and reject
        // duplicate explicit names.
        let names = resolve_scan_directory_names(&self.scan_directories)?;
        for (dir, name) in self.scan_directories.iter_mut().zip(names) {
            dir.name = name;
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
        default_movie_category, default_music_category, default_series_category, derived_scan_directory_name,
        resolve_scan_directory_names, LibraryConfigDto, LibraryContentType, LibraryPlaylistConfigDto,
        LibraryScanDirectoryDto,
    };
    use crate::defaults::{default_supported_audio_extensions, default_supported_vod_extensions, AUDIO_EXTENSIONS};

    #[test]
    fn playlist_default_uses_default_categories() {
        let playlist = LibraryPlaylistConfigDto::default();
        assert_eq!(playlist.movie_category, default_movie_category());
        assert_eq!(playlist.series_category, default_series_category());
        assert_eq!(playlist.music_category, default_music_category());
        assert_eq!(playlist.music_category, "Music");
    }

    #[test]
    fn playlist_prepare_sets_default_categories_when_empty() {
        let mut playlist = LibraryPlaylistConfigDto {
            movie_category: String::new(),
            series_category: "   ".to_string(),
            music_category: String::new(),
        };
        playlist.prepare();
        assert_eq!(playlist.movie_category, default_movie_category());
        assert_eq!(playlist.series_category, default_series_category());
        assert_eq!(playlist.music_category, default_music_category());
    }

    #[test]
    fn playlist_without_music_category_parses_to_default() {
        let parsed: LibraryPlaylistConfigDto =
            serde_json::from_value(serde_json::json!({ "movie_category": "Films" })).expect("parse playlist");
        assert_eq!(parsed.movie_category, "Films");
        assert_eq!(parsed.music_category, "Music");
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
            name: String::new(),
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
            name: String::new(),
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
    fn prepare_keeps_the_video_default_list() {
        let mut dto = LibraryConfigDto {
            supported_vod_extensions: default_supported_vod_extensions(),
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_vod_extensions, default_supported_vod_extensions());
        assert_eq!(dto.supported_audio_extensions, default_supported_audio_extensions());
    }

    #[test]
    fn prepare_dot_only_extensions_become_defaults() {
        let mut dto = LibraryConfigDto {
            supported_vod_extensions: vec![".".to_string()],
            supported_audio_extensions: vec![".".to_string()],
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_vod_extensions, default_supported_vod_extensions());
        assert_eq!(dto.supported_audio_extensions, default_supported_audio_extensions());
    }

    #[test]
    fn old_supported_extensions_key_loads_as_vod_list() {
        let dto: LibraryConfigDto =
            serde_json::from_value(serde_json::json!({ "supported_extensions": ["mp4", "mkv"] })).expect("alias loads");
        assert_eq!(dto.supported_vod_extensions, vec!["mp4".to_string(), "mkv".to_string()]);
        assert_eq!(dto.supported_audio_extensions, default_supported_audio_extensions());
    }

    #[test]
    fn serialization_writes_the_new_vod_key_only() {
        let dto = LibraryConfigDto {
            supported_vod_extensions: vec!["mp4".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            ..LibraryConfigDto::default()
        };
        let value = serde_json::to_value(&dto).expect("serialize");
        assert_eq!(value["supported_vod_extensions"], serde_json::json!(["mp4"]));
        assert_eq!(value["supported_audio_extensions"], serde_json::json!(["mp3"]));
        assert!(value.get("supported_extensions").is_none(), "alias must not be written: {value}");
        let round_tripped: LibraryConfigDto = serde_json::from_value(value).expect("round trip");
        assert_eq!(round_tripped.supported_vod_extensions, vec!["mp4".to_string()]);
        assert_eq!(round_tripped.supported_audio_extensions, vec!["mp3".to_string()]);
    }

    #[test]
    fn audio_extension_in_vod_list_is_removed_not_added_to_audio() {
        let mut dto = LibraryConfigDto {
            supported_vod_extensions: vec!["mkv".to_string(), "mp3".to_string(), "flac".to_string()],
            supported_audio_extensions: vec!["opus".to_string()],
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_vod_extensions, vec!["mkv".to_string()]);
        assert_eq!(dto.supported_audio_extensions, vec!["opus".to_string()]);
    }

    #[test]
    fn merged_old_default_list_in_vod_becomes_vod_default() {
        let mut merged = default_supported_vod_extensions();
        merged.extend(AUDIO_EXTENSIONS.iter().map(|ext| (*ext).to_string()));
        let mut dto = LibraryConfigDto { supported_vod_extensions: merged, ..LibraryConfigDto::default() };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_vod_extensions, default_supported_vod_extensions());
        assert_eq!(dto.supported_audio_extensions, default_supported_audio_extensions());
    }

    #[test]
    fn extension_in_both_lists_fails_prepare_naming_it() {
        let mut dto = LibraryConfigDto {
            supported_vod_extensions: vec!["mkv".to_string(), "xyz".to_string()],
            supported_audio_extensions: vec!["xyz".to_string()],
            ..LibraryConfigDto::default()
        };
        let err = dto.prepare().expect_err("overlap must fail");
        assert!(err.to_string().contains("'xyz'"), "{err}");
        assert!(err.to_string().contains("supported_vod_extensions"), "{err}");
        assert!(err.to_string().contains("supported_audio_extensions"), "{err}");
    }

    fn scan_dir(path: &str, name: &str) -> LibraryScanDirectoryDto {
        LibraryScanDirectoryDto { path: path.to_string(), name: name.to_string(), ..Default::default() }
    }

    #[test]
    fn derived_name_uses_last_path_component() {
        assert_eq!(derived_scan_directory_name("/media/movies"), "movies");
        assert_eq!(derived_scan_directory_name("/media/movies/"), "movies");
        assert_eq!(derived_scan_directory_name("movies"), "movies");
        assert_eq!(derived_scan_directory_name("/"), "root");
        assert_eq!(derived_scan_directory_name(""), "root");
    }

    #[test]
    fn resolve_names_derives_and_deduplicates_in_config_order() {
        let dirs = vec![
            scan_dir("/media/movies", ""),
            scan_dir("/other/movies", ""),
            scan_dir("/media/movies", "  "),
            scan_dir("/music", "Movies"),
            scan_dir("/music2", ""),
        ];
        assert_eq!(
            resolve_scan_directory_names(&dirs).expect("names resolve"),
            vec!["movies", "movies-2", "movies-3", "Movies", "music2"]
        );
    }

    #[test]
    fn resolve_names_rejects_duplicate_explicit_names() {
        let dirs = vec![scan_dir("/a", "same"), scan_dir("/b", "same")];
        let err = resolve_scan_directory_names(&dirs).expect_err("duplicate explicit name must fail");
        assert!(err.to_string().contains("'same'"), "{err}");
        // Case-sensitive: different case is a different name.
        let dirs = vec![scan_dir("/a", "Same"), scan_dir("/b", "same")];
        assert_eq!(resolve_scan_directory_names(&dirs).expect("case differs"), vec!["Same", "same"]);
    }

    #[test]
    fn prepare_fills_derived_scan_directory_names() {
        let mut dto = LibraryConfigDto {
            scan_directories: vec![scan_dir("/media/movies", ""), scan_dir("/media/music", " tunes ")],
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.scan_directories[0].name, "movies");
        assert_eq!(dto.scan_directories[1].name, "tunes");
    }

    #[test]
    fn prepare_keeps_custom_extensions() {
        let mut dto = LibraryConfigDto {
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            ..LibraryConfigDto::default()
        };
        dto.prepare().expect("prepare");
        assert_eq!(dto.supported_vod_extensions, vec!["mkv".to_string()]);
        assert_eq!(dto.supported_audio_extensions, vec!["mp3".to_string()]);
    }
}
