//! Library defaults: extensions, categories, thumbnails, processing-order
//! predicate, video-DTO empty predicate, config-target-options predicate.

use crate::model::{LibraryMetadataFormat, ProcessingOrder};

/// Video extensions the library scanner catalogs by default.
pub const DEFAULT_SUPPORTED_VOD_EXTENSIONS: &[&str] = &["mp4", "mkv", "avi", "mov", "ts", "m4v", "webm"];

/// Audio extensions the library scanner catalogs as music tracks by default.
/// This built-in list also names the known audio extensions that older
/// configs may carry in the VOD list.
pub const AUDIO_EXTENSIONS: &[&str] =
    &["mp3", "flac", "m4a", "aac", "ogg", "oga", "opus", "wav", "wma", "aiff", "ape", "wv"];

/// The default value of the configured audio extension list.
pub const DEFAULT_SUPPORTED_AUDIO_EXTENSIONS: &[&str] = AUDIO_EXTENSIONS;

pub fn default_supported_vod_extensions() -> Vec<String> {
    DEFAULT_SUPPORTED_VOD_EXTENSIONS.iter().map(|s| (*s).to_owned()).collect()
}

pub fn default_supported_audio_extensions() -> Vec<String> {
    DEFAULT_SUPPORTED_AUDIO_EXTENSIONS.iter().map(|s| (*s).to_owned()).collect()
}

fn normalize_library_extension(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let extension = trimmed.strip_prefix('.').unwrap_or(trimmed);
    (!extension.is_empty()).then(|| extension.to_lowercase())
}

/// Normalizes extension spellings: trimmed, no leading dot, lowercase.
/// Empty entries drop out.
pub fn normalize_supported_extensions(raw: &[String]) -> Vec<String> {
    raw.iter().filter_map(|ext| normalize_library_extension(ext)).collect()
}

fn extensions_match(v: &[String], expected: &[&str]) -> bool {
    let normalized = normalize_supported_extensions(v);
    normalized.len() == expected.len() && normalized.iter().zip(expected).all(|(a, b)| a == b)
}

pub fn is_default_supported_vod_extensions(v: &[String]) -> bool {
    extensions_match(v, DEFAULT_SUPPORTED_VOD_EXTENSIONS)
}

pub fn is_default_supported_audio_extensions(v: &[String]) -> bool {
    extensions_match(v, DEFAULT_SUPPORTED_AUDIO_EXTENSIONS)
}

/// Splits known built-in audio extensions out of a VOD extension list.
/// The input is normalized first. Returns the kept VOD entries and the
/// removed audio entries, each in config order.
pub fn take_known_audio_extensions(raw: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for extension in normalize_supported_extensions(raw) {
        if is_audio_extension(&extension) {
            removed.push(extension);
        } else {
            kept.push(extension);
        }
    }
    (kept, removed)
}

/// Returns true when `ext` names a known built-in audio extension. Case and
/// a leading dot are ignored.
pub fn is_audio_extension(ext: &str) -> bool {
    let trimmed = ext.trim();
    let normalized = trimmed.strip_prefix('.').unwrap_or(trimmed);
    AUDIO_EXTENSIONS.iter().any(|audio| normalized.eq_ignore_ascii_case(audio))
}

pub const DEFAULT_VIDEO_EXTENSIONS: &[&str] = &["mkv", "avi", "mp4", "mpeg", "divx", "mov"];

pub fn default_supported_video_extensions() -> Vec<String> {
    DEFAULT_VIDEO_EXTENSIONS.iter().map(|s| (*s).to_owned()).collect()
}

pub fn is_default_supported_video_extensions(v: &[String]) -> bool {
    v.len() == DEFAULT_VIDEO_EXTENSIONS.len() && v.iter().zip(DEFAULT_VIDEO_EXTENSIONS).all(|(a, b)| a == b)
}

pub fn default_storage_formats() -> Vec<LibraryMetadataFormat> { vec![] }
pub fn default_movie_category() -> String { String::from("Local Movies") }
pub fn default_series_category() -> String { String::from("Local TV Shows") }
pub fn default_music_category() -> String { String::from("Music") }

pub fn default_ignored_articles() -> String { String::from("The El La Los Las Le Les Die Der Das") }
pub fn is_default_ignored_articles(v: &String) -> bool { v == &default_ignored_articles() }

pub fn default_thumbnail_width() -> u32 { 320 }
pub fn default_thumbnail_height() -> u32 { 180 }
pub fn default_thumbnail_quality() -> u8 { 75 }

pub fn is_default_processing_order(p: &ProcessingOrder) -> bool { *p == ProcessingOrder::default() }

pub const fn default_probe_live_interval() -> u32 { 120 }
pub const fn is_default_probe_live_interval(v: &u32) -> bool { *v == default_probe_live_interval() }

// Clippy's method-path suggestion here names a private module and does not
// compile; the closure is kept deliberately.
#[allow(clippy::redundant_closure_for_method_calls)]
pub fn is_config_target_options_empty(v: &Option<crate::model::ConfigTargetOptions>) -> bool {
    v.as_ref().is_none_or(|c| c.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{
        default_supported_audio_extensions, default_supported_vod_extensions, is_audio_extension,
        is_default_supported_audio_extensions, is_default_supported_vod_extensions, take_known_audio_extensions,
    };

    fn strings(values: &[&str]) -> Vec<String> { values.iter().map(|s| (*s).to_string()).collect() }

    #[test]
    fn vod_and_audio_defaults_are_separate_lists() {
        assert_eq!(default_supported_vod_extensions(), strings(&["mp4", "mkv", "avi", "mov", "ts", "m4v", "webm"]));
        assert_eq!(
            default_supported_audio_extensions(),
            strings(&["mp3", "flac", "m4a", "aac", "ogg", "oga", "opus", "wav", "wma", "aiff", "ape", "wv"])
        );
        assert!(is_default_supported_vod_extensions(&default_supported_vod_extensions()));
        assert!(is_default_supported_audio_extensions(&default_supported_audio_extensions()));
        assert!(!is_default_supported_vod_extensions(&default_supported_audio_extensions()));
        assert!(!is_default_supported_audio_extensions(&default_supported_vod_extensions()));
    }

    #[test]
    fn default_match_ignores_case_dot_and_space() {
        let upper = strings(&["MP4", "MKV", "AVI", "MOV", "TS", "M4V", "WEBM"]);
        assert!(is_default_supported_vod_extensions(&upper));
        let decorated = strings(&[".MP4", " mkv ", "AVI", "MOV", "TS", "M4V", "WEBM"]);
        assert!(is_default_supported_vod_extensions(&decorated));
    }

    #[test]
    fn custom_extension_list_is_not_default() {
        assert!(!is_default_supported_vod_extensions(&strings(&["mp4"])));
        assert!(!is_default_supported_vod_extensions(&strings(&["mp4", "mkv"])));
        assert!(!is_default_supported_audio_extensions(&strings(&["mp3"])));
    }

    #[test]
    fn known_audio_extensions_come_out_of_the_vod_list() {
        let (kept, removed) = take_known_audio_extensions(&strings(&[".MP3", "mkv", " FLAC ", "mp4"]));
        assert_eq!(kept, strings(&["mkv", "mp4"]));
        assert_eq!(removed, strings(&["mp3", "flac"]));
        let (kept, removed) = take_known_audio_extensions(&strings(&["mkv"]));
        assert_eq!(kept, strings(&["mkv"]));
        assert_eq!(removed, Vec::<String>::new());
    }

    #[test]
    fn audio_extension_check_ignores_case_and_dot() {
        assert!(is_audio_extension("mp3"));
        assert!(is_audio_extension("FLAC"));
        assert!(is_audio_extension(".Opus"));
        assert!(!is_audio_extension("mkv"));
        assert!(!is_audio_extension(""));
    }
}
