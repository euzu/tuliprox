//! System-wide constants that aren't config defaults.
//!
//! Config-default constants (paths, sizes, suffixes, fallback filenames) live in
//! `crate::defaults::*` and are re-exported through `crate::utils::*`.

use crate::defaults::DEFAULT_EPG_NORMALIZE_REGEX;
use regex::Regex;
use std::{
    collections::HashSet,
    string::ToString,
    sync::{atomic::AtomicBool, Arc, LazyLock},
};

pub const DEFAULT_HOME_ENV_VAR: &str = "TULIPROX_HOME";
pub const DEFAULT_WEB_ROOT_ENV_VAR: &str = "TULIPROX_WEB_ROOT";
pub const DNS_RESOLVED_FILE: &str = "provider_dns_resolved.json";

pub const FILENAME_TRIM_PATTERNS: &[char] = &['.', '-', '_'];

const SUPPORTED_RESPONSE_HEADERS: &[&str] = &[
    //"accept",
    "accept-ranges",
    "content-type",
    "content-length",
    "content-range",
    "vary",
    //"connection",
    "access-control-allow-origin",
    "access-control-allow-credentials",
    "icy-metadata",
    "icy-metaint",
    "last-modified",
    "cache-control",
    "etag",
    "expires",
];

pub fn filter_response_header(key: &str) -> bool { SUPPORTED_RESPONSE_HEADERS.contains(&key) }

/// Headers the transport owns, which configuration must never supply.
///
/// A configured `Range` or `If-Range` would collide with the offset a
/// resumable transfer asks for, and the bytes that came back would be appended
/// to a partial file they do not belong to. The framing headers are equally
/// the transport's: a stale `Content-Length` desynchronises the body.
const TRANSPORT_OWNED_HEADERS: &[&str] = &[
    "host",
    "connection",
    "range",
    "if-range",
    "if-match",
    "if-none-match",
    "if-modified-since",
    "if-unmodified-since",
    "content-length",
    "transfer-encoding",
];

pub fn filter_request_header(key: &str) -> bool {
    !TRANSPORT_OWNED_HEADERS.iter().any(|owned| key.eq_ignore_ascii_case(owned))
}

/// Configuration for media export naming styles (Kodi, Plex, Emby, Jellyfin)
pub struct ExportStyleConfig {
    pub year: Regex,
    pub season: Regex,
    pub episode: Regex,
    pub whitespace: Regex,
    pub alphanumeric: Regex,
    pub paaren: Regex,
}

pub struct Constants {
    pub re_credentials: Regex,
    pub re_ipv4: Regex,
    pub re_ipv6: Regex,
    pub re_stream_path: Regex,
    pub re_hls_segment_path: Regex,
    pub re_url: Regex,
    pub re_query_values: Regex,
    pub re_password: Regex,
    pub re_base_href_tag: Regex,
    pub re_base_href: Regex,
    pub re_base_href_wasm: Regex,
    pub re_env_var: Regex,
    pub re_memory_usage: Regex,
    pub re_epg_normalize: Arc<Regex>,
    pub re_template_var: Regex,
    pub re_template_tag: Regex,
    pub re_template_attribute: Regex,
    pub re_remove_filename_ending: Regex,
    pub re_whitespace: Regex,
    pub re_hls_uri: Regex,
    pub sanitize: AtomicBool,
    pub export_style_config: ExportStyleConfig,
    pub country_codes: HashSet<&'static str>,
    pub allowed_output_formats: Vec<String>,
    pub re_quality: Regex,
    pub re_classifier_year: Regex,
    pub re_classifier_cleanup: Regex,
    pub re_episode_code: Regex,
    pub re_classifier_episode: Regex,
    pub re_classifier_season: Regex,
    pub re_classifier_moviedb_id: Regex,
    /// `IMDb` ids in stream titles; the numeric part is capture group 1.
    pub re_classifier_imdb_id: Regex,
    pub re_classifier_camel_case: Regex,
    pub re_classifier_brackets_info: Regex,
    pub re_clean_title: Regex,
    pub re_html_tag: Regex,
}

/// Source regex for `re_episode_code`. Single source of truth: the
/// user-facing config default in `crate::defaults::DEFAULT_EPISODE_PATTERN`
/// is just a reference to this constant. Covers the four historical
/// shapes (compact `SxxEyy` / `NxNN`, verbose `Season X Episode Y`,
/// bare `Episode Y`). Rust regex requires unique capture names across
/// the whole pattern, so the season and episode captures are suffixed
/// per branch (`_s`, `_n`, `_v`, `_vo`/`_vf`); `parse_season_episode`
/// recognises all of them.
pub const EPISODE_PATTERN: &str = concat!(
    r"(?i)\b(?:",
    r"[Ss](?P<season_s>\d{1,2})[Ee](?P<episode_s>\d{1,3})",
    r"|(?P<season_n>\d{1,2})x(?P<episode_n>\d{1,3})",
    r"|season[\s._-]*(?P<season_v>\d{1,2})(?:[\s._-]*episode[\s._-]*(?P<episode_vf>\d{1,3}))?",
    r"|episode[\s._-]*(?P<episode_vo>\d{1,3})",
    r")\b",
);

pub static CONSTANTS: LazyLock<Constants> = LazyLock::new(|| {
    Constants {
        re_credentials: Regex::new(r#"(?i)((?:username|password|token|api_key|signature|sig)=)("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s&<>"']*)"#).unwrap(),
        re_ipv4: Regex::new(r"\b((25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\.){3}(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])\b").unwrap(),
        re_ipv6: Regex::new(r"\b([0-9a-fA-F]{1,4}:){7}[0-9a-fA-F]{1,4}\b|\b::([0-9a-fA-F]{1,4}:){0,6}[0-9a-fA-F]{1,4}\b|\b([0-9a-fA-F]{1,4}:){1,6}:[0-9a-fA-F]{1,4}\b|\b::ffff:(25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\.(25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\.(25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\.(25[0-5]|2[0-4][0-9]|[01]?[0-9][0-9]?)\b").unwrap(),
        re_stream_path: Regex::new(
            r"(?i)^/(?P<context>live|video|movie|series|m3u-stream|resource|timeshift|streaming|xtream|timeshift\.php)/[^/]+/[^/]+/"
        ).unwrap(),
        re_hls_segment_path: Regex::new(r"(?i)^(/hls/)[0-9a-f]+(/[0-9]+_[0-9]+\.ts)$").unwrap(),
        re_url: Regex::new(concat!(
            r#"(?i)(?:(?P<absolute>[a-z][a-z0-9+.-]*://(?:[^\s<>"'=]|=(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s<>"']*))*)|"#,
            r#"(?:^|[\s=:\(\[\{"'])(?P<relative>/(?:[^\s<>"'=]|=(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s<>"']*))*))"#,
        )).unwrap(),
        re_query_values: Regex::new(r#"([?&][^=&?#\s<>"']*=)("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s&#<>"']*)"#).unwrap(),
        re_password: Regex::new(r#"(?i)(password:\s*)("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s<>"']*)"#).unwrap(),
        re_base_href_tag: Regex::new(r"(?is)<base\b[^>]*>").unwrap(),
        re_base_href: Regex::new(r#"(href|src)="/([^"]*)""#).unwrap(),
        re_base_href_wasm: Regex::new("'(/frontend\\-)").unwrap(),
        re_env_var: Regex::new(r"\$\{env:(?P<var>[a-zA-Z_][a-zA-Z0-9_]*)}").unwrap(),
        re_memory_usage: Regex::new(r"VmRSS:\s+(\d+) kB").unwrap(),
        re_epg_normalize: Arc::new(Regex::new(DEFAULT_EPG_NORMALIZE_REGEX).unwrap()),
        re_template_var: Regex::new("!(.*?)!").unwrap(),
        re_template_tag: Regex::new("<tag:(.*?)>").unwrap(),
        re_template_attribute: Regex::new("<(.*?)>").unwrap(),
        re_remove_filename_ending: Regex::new(r"[_.\s-]$").unwrap(),
        re_whitespace: Regex::new(r"\s+").unwrap(),
        re_hls_uri: Regex::new(r#"URI=["']([^"']+)["']"#).unwrap(),

        sanitize: AtomicBool::new(true),
        export_style_config: ExportStyleConfig {
            season: Regex::new(r"[Ss]\d{1,2}").unwrap(),
            episode: Regex::new(r"[Ee]\d{1,2}").unwrap(),
            year: Regex::new(r"(\d{4})").unwrap(),
            whitespace: Regex::new(r"\s+").unwrap(),
            alphanumeric: Regex::new(r"[^\w\s]").unwrap(),
            paaren: Regex::new(r"(\(\)|\[\]|\{\})").unwrap(),
        },
        allowed_output_formats: Vec::from(["m3u8".to_string(), "ts".to_string()]),
        country_codes: vec![
            "af", "al", "dz", "ad", "ao", "ag", "ar", "am", "au", "at", "az", "bs", "bh", "bd", "bb", "by",
            "be", "bz", "bj", "bt", "bo", "ba", "bw", "br", "bn", "bg", "bf", "bi", "bu", "cv", "kh", "cm",
            "ca", "cf", "td", "cl", "cn", "co", "km", "cg", "cr", "hr", "cu", "cy", "cz", "cd", "dk", "dj",
            "dm", "do", "tl", "ec", "eg", "sv", "gq", "er", "ee", "sz", "et", "fj", "fi", "fr", "ga", "gm",
            "ge", "de", "gh", "gr", "gd", "gt", "gn", "gw", "gy", "ht", "hn", "hu", "is", "in", "id", "ir",
            "iq", "ie", "il", "it", "ci", "jm", "jp", "jo", "kz", "ke", "ki", "kp", "kr", "kw", "kg", "la",
            "lv", "lb", "ls", "lr", "ly", "li", "lt", "lu", "mg", "mw", "my", "mv", "ml", "mt", "mh", "mr",
            "mu", "mx", "fm", "md", "mc", "mn", "me", "ma", "mz", "mm", "na", "nr", "np", "nl", "nz", "ni",
            "ne", "ng", "mk", "no", "om", "pk", "pw", "pa", "pg", "py", "pe", "ph", "pl", "pt", "qa", "ro",
            "ru", "rw", "kn", "lc", "vc", "ws", "sm", "st", "sa", "sn", "rs", "sc", "sl", "sg", "sk", "si",
            "sb", "so", "za", "ss", "es", "lk", "sd", "sr", "se", "ch", "sy", "tw", "tj", "tz", "th", "tg",
            "to", "tt", "tn", "tr", "tm", "tv", "ug", "ua", "ae", "gb", "us", "uy", "uz", "vu", "va", "ve",
            "vn", "ye", "zm", "zw", "sat", "4k",
        ].into_iter().collect::<HashSet<&str>>(),
        re_quality: Regex::new(r"(?i)\b(x265|4K|UHD|8K|2160p?|1080p?|720p?|480p?|BLURAY|HDTV|DVDRIP|BRRIP|CAM|TS|HDR|DV|SDR)\b").unwrap(),
        re_classifier_year: Regex::new(r"[\(\[]?(\d{4})[\)\]]?").unwrap(),
        re_classifier_cleanup: Regex::new(r"(?i)[\s\._-]*(?:s\d+e\d+|\d+x\d+|season[\s\._-]*\d+|episode[\s\._-]*\d+).*$").unwrap(),
        // Single source of truth: `EPISODE_PATTERN` (above) is reused
        // as the user-facing config default by
        // `crate::defaults::DEFAULT_EPISODE_PATTERN`.
        re_episode_code: Regex::new(EPISODE_PATTERN).expect("episode pattern must compile"),
        re_classifier_episode: Regex::new(r"(?i)(?:e|episode|x)[\s\._-]*(\d+)").unwrap(),
        re_classifier_season: Regex::new(r"(?i)(?:s|season)[\s\._-]*(\d+)").unwrap(),
        // `tt…` forms (`imdbid-tt6549510`, `[tt6549510]`, `imdb=tt6549510`, `{imdb-tt6549510}`) are
        // matched as well; at least 7 digits are required for them.
        re_classifier_moviedb_id: Regex::new(
            r"(?i)\b(tmdb|tvdb|imdb)[\s._=-]?(\d+)\b|\bimdb(?:id)?[\s._=-]*(?:tt)?(\d{7,})\b|\btt(\d{7,})\b"
        ).unwrap(),
        re_classifier_imdb_id: Regex::new(r"(?i)\b(?:imdb(?:id)?[\s._=-]*(?:tt)?|tt)(\d{7,})\b").unwrap(),
        re_classifier_camel_case: Regex::new(r"([a-z])([A-Z])").unwrap(),
        re_classifier_brackets_info: Regex::new(r"[\[\{\(].*?[\]\}\)]").unwrap(),

        re_clean_title: Regex::new(r"^(?:\s*[\[\(┃|].*?[\]\)┃|]\s*)+").unwrap(),      // Matches patterns like "┃DE┃", "[US]", "(FR)", "|EN|" at the start of the string
        re_html_tag: Regex::new(r"</?([a-zA-Z0-9]+)[^>]*>").unwrap()
    }
});

#[cfg(test)]
mod transport_header_tests {
    use super::filter_request_header;

    #[test]
    fn transport_owned_headers_are_never_taken_from_configuration() {
        // A configured Range would collide with the offset a resumable
        // transfer asks for, and the response would be appended to a partial
        // it does not belong to.
        for owned in [
            "host",
            "connection",
            "range",
            "if-range",
            "if-match",
            "if-none-match",
            "if-modified-since",
            "if-unmodified-since",
            "content-length",
            "transfer-encoding",
        ] {
            assert!(!filter_request_header(owned), "{owned} must be rejected");
            assert!(!filter_request_header(&owned.to_uppercase()), "{owned} must be rejected case-insensitively");
        }
    }

    #[test]
    fn ordinary_provider_headers_are_still_accepted() {
        for allowed in ["user-agent", "referer", "authorization", "cookie", "accept"] {
            assert!(filter_request_header(allowed), "{allowed} must be accepted");
        }
    }
}
