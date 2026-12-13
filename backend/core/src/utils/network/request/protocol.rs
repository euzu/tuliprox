use super::MimeCategory;
use reqwest::StatusCode;
use shared::utils::{sanitize_sensitive_info, CONTENT_TYPE_JSON};
use url::Url;

pub fn classify_content_type(headers: &[(String, String)]) -> MimeCategory {
    headers.iter().find_map(|(k, v)| (k == axum::http::header::CONTENT_TYPE.as_str()).then_some(v)).map_or(
        MimeCategory::Unknown,
        |v| match v.to_lowercase().as_str() {
            v if v.starts_with("video/") || v == "application/octet-stream" => MimeCategory::Video,
            v if v.contains("mpegurl") => MimeCategory::M3U8,
            v if v.starts_with("image/") => MimeCategory::Image,
            v if v.starts_with(CONTENT_TYPE_JSON) || v.ends_with("+json") => MimeCategory::Json,
            v if v.starts_with("application/xml") || v.ends_with("+xml") || v == "text/xml" => MimeCategory::Xml,
            v if v.starts_with("text/") => MimeCategory::Text,
            _ => MimeCategory::Unclassified,
        },
    )
}

pub fn format_http_status(status: StatusCode) -> String {
    let code = status.as_u16();
    match status.canonical_reason() {
        Some(reason) => format!("{code} {reason}"),
        None => code.to_string(),
    }
}

pub fn request_failed_message(status: StatusCode, url: &str) -> String {
    format!("Request failed ({}): {}", format_http_status(status), sanitize_sensitive_info(url))
}

pub fn request_failed_status(message: &str) -> Option<StatusCode> {
    let marker = "Request failed (";
    let status_start = message.find(marker)?.checked_add(marker.len())?;
    let status_text = message.get(status_start..)?.split(')').next()?;
    let status_code = status_text.split_whitespace().next()?.parse::<u16>().ok()?;
    StatusCode::from_u16(status_code).ok()
}

pub fn content_type_from_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "mp4" | "fmp4" | "m4s" | "m4v" | "cmfv" => "video/mp4",
        "m4a" | "cmfa" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        // Ogg Opus files carry the container type (RFC 7845).
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "wma" => "audio/x-ms-wma",
        "aiff" => "audio/aiff",
        "ape" => "audio/x-ape",
        "wv" => "audio/x-wavpack",
        "aac" => "audio/aac",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "ts" => "video/mp2t",
        _ => "application/octet-stream",
    }
}

/// Parses one `bytes=` range against the file size. Returns the start
/// and the inclusive end; a missing end means to the end of the file.
/// A suffix range (`bytes=-N`) resolves to the last N bytes.
pub fn parse_range(range: &str, total: u64) -> Option<(u64, Option<u64>)> {
    let rest = range.strip_prefix("bytes=")?;
    let (start_text, end_text) = rest.split_once('-')?;
    let start_text = start_text.trim();
    let end_text = end_text.trim();
    if start_text.is_empty() {
        let suffix: u64 = end_text.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        if total == 0 {
            // A positive suffix on an empty file is unsatisfiable;
            // callers answer 416 for any range on an empty file.
            return Some((0, None));
        }
        return Some((total - suffix.min(total), Some(total - 1)));
    }
    let start: u64 = start_text.parse().ok()?;
    let end = if end_text.is_empty() { None } else { Some(end_text.parse().ok()?) };
    Some((start, end))
}

pub fn is_file_url(url: &str) -> bool { Url::parse(url).is_ok_and(|u| u.scheme().eq_ignore_ascii_case("file")) }

pub fn is_uri(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| {
        u.scheme().eq_ignore_ascii_case("file")
            || u.scheme().eq_ignore_ascii_case("http")
            || u.scheme().eq_ignore_ascii_case("https")
    })
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn closed_and_open_ranges_parse() {
        assert_eq!(parse_range("bytes=16-19", 10_000), Some((16, Some(19))));
        assert_eq!(parse_range("bytes=16-", 10_000), Some((16, None)));
    }

    #[test]
    fn suffix_range_is_supported() {
        assert_eq!(parse_range("bytes=-500", 10_000), Some((9500, Some(9999))));
        assert_eq!(parse_range("bytes=-20000", 10_000), Some((0, Some(9999))));
        assert_eq!(parse_range("bytes=-0", 10_000), None);
        assert_eq!(parse_range("bytes=-", 10_000), None);
        assert_eq!(parse_range("bytes=-500", 0), Some((0, None)));
    }

    #[test]
    fn malformed_ranges_are_rejected() {
        assert_eq!(parse_range("items=0-9", 10_000), None);
        assert_eq!(parse_range("bytes=abc-def", 10_000), None);
        assert_eq!(parse_range("bytes=", 10_000), None);
        assert_eq!(parse_range("bytes=16", 10_000), None);
    }
}
