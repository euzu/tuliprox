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
    #[serde(default = "default_max_radio_transcodes", skip_serializing_if = "is_default_max_radio_transcodes")]
    pub max_radio_transcodes: u16,
    #[serde(default = "default_max_channel_transcodes", skip_serializing_if = "is_default_max_channel_transcodes")]
    pub max_channel_transcodes: u16,
}

pub const fn default_max_radio_transcodes() -> u16 { 4 }

const fn is_default_max_radio_transcodes(value: &u16) -> bool { *value == default_max_radio_transcodes() }

pub const fn default_max_channel_transcodes() -> u16 { 2 }

const fn is_default_max_channel_transcodes(value: &u16) -> bool { *value == default_max_channel_transcodes() }

impl LibraryConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && self.scan_directories.is_empty()
            && is_default_supported_vod_extensions(&self.supported_vod_extensions)
            && is_default_supported_audio_extensions(&self.supported_audio_extensions)
            && self.metadata.is_empty()
            && self.playlist.is_empty()
            && self.thumbnails.is_empty()
            && is_default_max_radio_transcodes(&self.max_radio_transcodes)
            && is_default_max_channel_transcodes(&self.max_channel_transcodes)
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
    /// Optional file name pattern for music tracks in this
    /// directory, for example `{artist}/{album}/{track} - {title}`.
    /// When set it replaces folder and file name heuristics for
    /// this directory. Empty means no pattern.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name_pattern: String,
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
            name_pattern: String::new(),
        }
    }
}

/// Tokens a scan directory `name_pattern` may use.
pub const NAME_PATTERN_TOKENS: [&str; 8] =
    ["artist", "album", "albumartist", "year", "track", "disc", "title", "ignore"];

enum PatternSegment {
    Literal(String),
    Token(String),
}

fn pattern_error(pattern: &str, detail: &str) -> TuliproxError {
    TuliproxError::ConfigLibrary(format!("Invalid name_pattern '{pattern}': {detail}"))
}

fn split_pattern_component(component: &str, pattern: &str) -> Result<Vec<PatternSegment>, TuliproxError> {
    let mut segments: Vec<PatternSegment> = Vec::new();
    let mut literal = String::new();
    let mut chars = component.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let had_literal = !literal.is_empty();
                if had_literal {
                    segments.push(PatternSegment::Literal(std::mem::take(&mut literal)));
                }
                let mut token = String::new();
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                    token.push(inner);
                }
                if !closed {
                    return Err(pattern_error(pattern, "unclosed '{'"));
                }
                if token.is_empty() {
                    return Err(pattern_error(pattern, "empty token"));
                }
                if !NAME_PATTERN_TOKENS.contains(&token.as_str()) {
                    return Err(pattern_error(pattern, &format!("unknown token '{token}'")));
                }
                // Two tokens without a literal between them cannot
                // be split at match time, so the pattern is invalid.
                if !had_literal && matches!(segments.last(), Some(PatternSegment::Token(_))) {
                    return Err(pattern_error(pattern, "adjacent tokens must be separated by a literal"));
                }
                segments.push(PatternSegment::Token(token));
            }
            '}' => return Err(pattern_error(pattern, "unexpected '}'")),
            _ => literal.push(ch),
        }
    }
    if !literal.is_empty() {
        segments.push(PatternSegment::Literal(literal));
    }
    Ok(segments)
}

fn parse_name_pattern(pattern: &str) -> Result<Vec<Vec<PatternSegment>>, TuliproxError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut components = Vec::new();
    for component in trimmed.split('/') {
        if component.is_empty() {
            return Err(pattern_error(pattern, "empty path component"));
        }
        components.push(split_pattern_component(component, pattern)?);
    }
    Ok(components)
}

/// Validates one scan directory `name_pattern`. An empty pattern
/// means unset and always passes. Errors name the pattern and the
/// defect so config load fails with an exact message.
pub fn validate_name_pattern(pattern: &str) -> Result<(), TuliproxError> { parse_name_pattern(pattern).map(|_| ()) }

/// Values captured from one relative path by a `name_pattern`.
/// Captured text is normalized: underscores become spaces, runs of
/// spaces collapse, and trailing separators are stripped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamePatternCaptures {
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub year: Option<u32>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub title: Option<String>,
}

fn normalize_capture(text: &str) -> String {
    let replaced: String = text.chars().map(|ch| if ch == '_' { ' ' } else { ch }).collect();
    let collapsed: Vec<&str> = replaced.split_whitespace().collect();
    let mut joined = collapsed.join(" ");
    while joined.ends_with('-') || joined.ends_with('\u{2013}') {
        joined.pop();
        joined = joined.trim_end().to_string();
    }
    joined
}

fn parse_capture_number(text: &str) -> Option<u32> {
    let head = text.trim().split('/').next()?.trim();
    let parsed = head.parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

fn parse_capture_year(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() != 4 {
        return None;
    }
    let year = digits.parse::<u32>().ok()?;
    (1000..=9999).contains(&year).then_some(year)
}

fn store_capture(captures: &mut NamePatternCaptures, token: &str, raw: &str) {
    let text = normalize_capture(raw);
    match token {
        "artist" => captures.artist = Some(text),
        "album" => captures.album = Some(text),
        "albumartist" => captures.album_artist = Some(text),
        "title" => captures.title = Some(text),
        "year" => captures.year = parse_capture_year(raw),
        "track" => captures.track = parse_capture_number(raw),
        "disc" => captures.disc = parse_capture_number(raw),
        _ => {}
    }
}

fn match_pattern_component(segments: &[PatternSegment], text: &str, captures: &mut NamePatternCaptures) -> bool {
    let mut pos = 0usize;
    for (index, segment) in segments.iter().enumerate() {
        match segment {
            PatternSegment::Literal(literal) => {
                if !text[pos..].starts_with(literal.as_str()) {
                    return false;
                }
                pos += literal.len();
            }
            PatternSegment::Token(token) => {
                let next_literal = match segments.get(index + 1) {
                    Some(PatternSegment::Literal(literal)) => Some(literal.as_str()),
                    _ => None,
                };
                if let Some(literal) = next_literal {
                    let Some(found) = text[pos..].find(literal) else { return false };
                    store_capture(captures, token, &text[pos..pos + found]);
                    pos += found;
                } else {
                    store_capture(captures, token, &text[pos..]);
                    pos = text.len();
                }
            }
        }
    }
    pos == text.len()
}

/// Applies a `name_pattern` to folder names below the scan root
/// plus the file stem. Returns `None` when the pattern is empty,
/// invalid, or its component count differs from the path. Literal
/// text matches exactly; a token captures up to the next literal
/// in its component, and the last token of a component captures
/// the rest. `{ignore}` captures are dropped.
pub fn apply_name_pattern(pattern: &str, folders: &[String], stem: &str) -> Option<NamePatternCaptures> {
    let components = parse_name_pattern(pattern).ok()?;
    if components.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = folders.iter().map(String::as_str).collect();
    parts.push(stem);
    if parts.len() != components.len() {
        return None;
    }
    let mut captures = NamePatternCaptures::default();
    for (segments, text) in components.iter().zip(parts.iter()) {
        if !match_pattern_component(segments, text, &mut captures) {
            return None;
        }
    }
    Some(captures)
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryMetadataConfigDto {
    #[serde(default)]
    pub read_existing: LibraryMetadataReadConfigDto,
    #[serde(default = "default_as_true")]
    pub fallback_to_filename: bool,
    #[serde(default = "default_storage_formats", skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<LibraryMetadataFormat>,
}

impl Default for LibraryMetadataConfigDto {
    fn default() -> Self {
        Self { read_existing: LibraryMetadataReadConfigDto::default(), fallback_to_filename: true, formats: Vec::new() }
    }
}

impl LibraryMetadataConfigDto {
    pub fn is_empty(&self) -> bool {
        self.fallback_to_filename && self.read_existing.is_empty() && self.formats.is_empty()
    }
    pub fn clean(&mut self) {}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LibraryMetadataReadConfigDto {
    #[serde(default = "default_as_true")]
    pub kodi: bool,
    #[serde(default = "default_as_true")]
    pub jellyfin: bool,
    #[serde(default = "default_as_true")]
    pub plex: bool,
}

impl Default for LibraryMetadataReadConfigDto {
    fn default() -> Self { Self { kodi: true, jellyfin: true, plex: true } }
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
            max_radio_transcodes: default_max_radio_transcodes(),
            max_channel_transcodes: default_max_channel_transcodes(),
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
            validate_name_pattern(&dir.name_pattern)?;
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

    #[test]
    fn metadata_defaults_match_the_documented_true_defaults_when_blocks_are_omitted() {
        let parsed: LibraryConfigDto =
            serde_json::from_value(serde_json::json!({ "enabled": true })).expect("parse library");
        assert!(parsed.metadata.fallback_to_filename);
        assert!(parsed.metadata.read_existing.kodi);
        assert!(parsed.metadata.read_existing.plex);
        assert!(parsed.metadata.read_existing.jellyfin);

        let defaulted = LibraryConfigDto::default();
        assert!(defaulted.metadata.fallback_to_filename);
        assert!(defaulted.metadata.read_existing.kodi);
        assert!(defaulted.metadata.read_existing.plex);
        assert!(defaulted.metadata.read_existing.jellyfin);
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
            name_pattern: String::new(),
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
            name_pattern: String::new(),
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
