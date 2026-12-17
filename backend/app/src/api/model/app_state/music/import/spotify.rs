//! Spotify link parsing and embed page parsing. Both functions are
//! pure: they take strings and return parsed values, with no network
//! or file access. Fetch URLs are built from the parsed kind and id
//! only, so a pasted link never controls the request host.

use serde_json::Value;
use std::fmt;

/// The kind of a Spotify collection reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyKind {
    Playlist,
    Album,
}

impl SpotifyKind {
    /// The path segment for this kind.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Playlist => "playlist",
            Self::Album => "album",
        }
    }
}

/// A parsed Spotify playlist or album reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyRef {
    pub kind: SpotifyKind,
    pub id: String,
}

/// Why a Spotify link was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The link shape or host is not accepted.
    InvalidLink,
    /// The id is not exactly 22 base62 characters.
    InvalidId,
    /// The path or URI kind is not playlist or album.
    UnsupportedKind,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::InvalidLink => "invalid Spotify link",
            Self::InvalidId => "invalid Spotify id",
            Self::UnsupportedKind => "unsupported Spotify kind",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ParseError {}

/// One track read from a Spotify embed page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyTrack {
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: Option<u64>,
}

/// A playlist or album read from a Spotify embed page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyCollection {
    pub name: String,
    pub kind: SpotifyKind,
    pub tracks: Vec<SpotifyTrack>,
    /// True when the embed page stopped at the 100 track cap.
    pub truncated: bool,
}

/// Why an embed page was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedError {
    /// The page data does not match the expected schema.
    SchemaChanged,
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("Spotify embed page schema changed") }
}

impl std::error::Error for EmbedError {}

/// Embed pages list at most 100 tracks.
const EMBED_TRACK_CAP: usize = 100;

/// Parses a Spotify playlist or album link. Accepted forms are
/// open.spotify.com URLs (with an optional intl segment, embed
/// segment, query string and fragment) and spotify URIs. Any other
/// host is rejected.
pub fn parse_spotify_link(input: &str) -> Result<SpotifyRef, ParseError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ParseError::InvalidLink);
    }
    if input.get(..8).is_some_and(|head| head.eq_ignore_ascii_case("spotify:")) {
        return parse_spotify_uri(&input[8..]);
    }
    parse_spotify_url(input)
}

/// Builds the embed URL for a parsed reference. The URL is built
/// from the kind and id only.
#[must_use]
pub fn embed_url(reference: &SpotifyRef) -> String {
    format!("https://open.spotify.com/embed/{}/{}", reference.kind.as_str(), reference.id)
}

fn parse_spotify_uri(rest: &str) -> Result<SpotifyRef, ParseError> {
    let mut parts = rest.split(':');
    let kind_text = parts.next().ok_or(ParseError::InvalidLink)?;
    let id_text = parts.next().ok_or(ParseError::InvalidLink)?;
    if parts.next().is_some() {
        return Err(ParseError::InvalidLink);
    }
    let kind = parse_kind(kind_text)?;
    let id = id_text.split(['?', '#']).next().ok_or(ParseError::InvalidLink)?;
    validate_id(id)?;
    Ok(SpotifyRef { kind, id: id.to_string() })
}

fn parse_spotify_url(input: &str) -> Result<SpotifyRef, ParseError> {
    if !input.get(..8).is_some_and(|head| head.eq_ignore_ascii_case("https://")) {
        return Err(ParseError::InvalidLink);
    }
    let rest = &input[8..];
    let host_end = rest.find('/').ok_or(ParseError::InvalidLink)?;
    if !rest[..host_end].eq_ignore_ascii_case("open.spotify.com") {
        return Err(ParseError::InvalidLink);
    }
    let path = &rest[host_end..];
    let path_end = path.find(['?', '#']).unwrap_or(path.len());
    let segments: Vec<&str> = path[..path_end].split('/').filter(|segment| !segment.is_empty()).collect();
    let mut rest_segments = segments.as_slice();
    if rest_segments.first().is_some_and(|segment| is_intl_segment(segment)) {
        rest_segments = &rest_segments[1..];
    }
    if rest_segments.first().is_some_and(|segment| *segment == "embed") {
        rest_segments = &rest_segments[1..];
    }
    let &[kind_text, id] = rest_segments else {
        if segments.iter().any(|segment| *segment == "playlist" || *segment == "album") {
            return Err(ParseError::InvalidLink);
        }
        return Err(ParseError::UnsupportedKind);
    };
    let kind = parse_kind(kind_text)?;
    validate_id(id)?;
    Ok(SpotifyRef { kind, id: id.to_string() })
}

fn parse_kind(text: &str) -> Result<SpotifyKind, ParseError> {
    if text.eq_ignore_ascii_case("playlist") {
        Ok(SpotifyKind::Playlist)
    } else if text.eq_ignore_ascii_case("album") {
        Ok(SpotifyKind::Album)
    } else {
        Err(ParseError::UnsupportedKind)
    }
}

fn is_intl_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    bytes.len() == 7
        && bytes[..4].eq_ignore_ascii_case(b"intl")
        && bytes[4] == b'-'
        && bytes[5].is_ascii_alphabetic()
        && bytes[6].is_ascii_alphabetic()
}

fn validate_id(id: &str) -> Result<(), ParseError> {
    if id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err(ParseError::InvalidId)
    }
}

/// Parses a Spotify embed page. The track data lives in a JSON script
/// block; pieces that are missing skip the affected track. A page
/// without the expected entity is a schema change error.
pub fn parse_embed_page(html: &str) -> Result<SpotifyCollection, EmbedError> {
    let json_text = extract_next_data(html).ok_or(EmbedError::SchemaChanged)?;
    let json: Value = serde_json::from_str(json_text).map_err(|_| EmbedError::SchemaChanged)?;
    let entity = json
        .get("props")
        .and_then(|value| value.get("pageProps"))
        .and_then(|value| value.get("state"))
        .and_then(|value| value.get("data"))
        .and_then(|value| value.get("entity"))
        .ok_or(EmbedError::SchemaChanged)?;
    let name = entity
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| entity.get("title").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let kind = entity_kind(entity);
    let raw_tracks = entity.get("trackList").or_else(|| entity.get("tracks")).ok_or(EmbedError::SchemaChanged)?;
    let raw_list = raw_tracks.as_array().ok_or(EmbedError::SchemaChanged)?;
    let truncated = raw_list.len() >= EMBED_TRACK_CAP;
    let track_list = raw_list.iter().filter_map(parse_track).collect();
    Ok(SpotifyCollection { name, kind, tracks: track_list, truncated })
}

fn extract_next_data(html: &str) -> Option<&str> {
    let marked = html.find("__NEXT_DATA__")?;
    let rest = &html[marked..];
    let start = rest.find('>')? + 1;
    let content = &rest[start..];
    let end = content.find("</script>")?;
    Some(&content[..end])
}

fn entity_kind(entity: &Value) -> SpotifyKind {
    let text =
        entity.get("type").and_then(Value::as_str).or_else(|| entity.get("kind").and_then(Value::as_str)).unwrap_or("");
    if text.eq_ignore_ascii_case("album") {
        SpotifyKind::Album
    } else {
        SpotifyKind::Playlist
    }
}

fn parse_track(item: &Value) -> Option<SpotifyTrack> {
    let title = item.get("title")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    Some(SpotifyTrack { title: title.to_string(), artists: track_artists(item), duration_ms: track_duration_ms(item) })
}

fn track_artists(item: &Value) -> Vec<String> {
    if let Some(subtitle) = item.get("subtitle").and_then(Value::as_str) {
        return split_artists(subtitle);
    }
    let Some(list) = item.get("artists").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|value| {
            value
                .as_str()
                .map(ToString::to_string)
                .or_else(|| value.get("name").and_then(Value::as_str).map(ToString::to_string))
        })
        .filter(|name| !name.trim().is_empty())
        .collect()
}

fn split_artists(subtitle: &str) -> Vec<String> {
    subtitle
        .replace(" & ", ", ")
        .split(", ")
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn track_duration_ms(item: &Value) -> Option<u64> {
    for key in ["duration", "durationMs", "duration_ms"] {
        if let Some(value) = item.get(key).and_then(Value::as_u64) {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{embed_url, parse_embed_page, parse_spotify_link, EmbedError, ParseError, SpotifyKind, SpotifyRef};
    use std::fmt::Write as _;

    const PLAYLIST_ID: &str = "0123456789ABCDEFGHIJKL";
    const ALBUM_ID: &str = "ZYXWVUTSRQPONMLKJIHGFE";

    fn accepted(input: &str, kind: SpotifyKind, id: &str) {
        assert_eq!(parse_spotify_link(input).unwrap(), SpotifyRef { kind, id: id.to_string() });
    }

    #[test]
    fn link_accepts_documented_forms() {
        accepted(&format!("https://open.spotify.com/playlist/{PLAYLIST_ID}"), SpotifyKind::Playlist, PLAYLIST_ID);
        accepted(&format!("https://open.spotify.com/album/{ALBUM_ID}"), SpotifyKind::Album, ALBUM_ID);
        accepted(
            &format!("https://open.spotify.com/intl-de/playlist/{PLAYLIST_ID}?si=abc123"),
            SpotifyKind::Playlist,
            PLAYLIST_ID,
        );
        accepted(&format!("https://open.spotify.com/intl-en/album/{ALBUM_ID}?si=x#top"), SpotifyKind::Album, ALBUM_ID);
        accepted(&format!("https://open.spotify.com/embed/playlist/{PLAYLIST_ID}"), SpotifyKind::Playlist, PLAYLIST_ID);
        accepted(&format!("https://open.spotify.com/embed/album/{ALBUM_ID}"), SpotifyKind::Album, ALBUM_ID);
        accepted(&format!("https://open.spotify.com/playlist/{PLAYLIST_ID}/"), SpotifyKind::Playlist, PLAYLIST_ID);
        accepted(&format!("HTTPS://OPEN.SPOTIFY.COM/playlist/{PLAYLIST_ID}"), SpotifyKind::Playlist, PLAYLIST_ID);
        accepted(&format!("spotify:playlist:{PLAYLIST_ID}"), SpotifyKind::Playlist, PLAYLIST_ID);
        accepted(&format!("spotify:album:{ALBUM_ID}"), SpotifyKind::Album, ALBUM_ID);
        accepted(&format!("  spotify:playlist:{PLAYLIST_ID}  "), SpotifyKind::Playlist, PLAYLIST_ID);
    }

    #[test]
    fn link_rejects_invalid_forms() {
        let cases: Vec<(String, ParseError)> = vec![
            (format!("https://example.com/playlist/{PLAYLIST_ID}"), ParseError::InvalidLink),
            (format!("https://open.spotify.com.evil.com/playlist/{PLAYLIST_ID}"), ParseError::InvalidLink),
            (format!("http://open.spotify.com/playlist/{PLAYLIST_ID}"), ParseError::InvalidLink),
            (format!("https://open.spotify.com/playlist/{}", &PLAYLIST_ID[..21]), ParseError::InvalidId),
            (format!("https://open.spotify.com/playlist/{PLAYLIST_ID}X"), ParseError::InvalidId),
            ("https://open.spotify.com/playlist/0123456789ABCDEFGHIJK-".to_string(), ParseError::InvalidId),
            ("https://open.spotify.com/playlist/".to_string(), ParseError::InvalidLink),
            ("https://open.spotify.com/playlist".to_string(), ParseError::InvalidLink),
            (format!("https://open.spotify.com/track/{PLAYLIST_ID}"), ParseError::UnsupportedKind),
            (format!("https://open.spotify.com/artist/{PLAYLIST_ID}"), ParseError::UnsupportedKind),
            (format!("spotify:track:{PLAYLIST_ID}"), ParseError::UnsupportedKind),
            ("spotify:playlist:0123456789ABCDEFGHIJK".to_string(), ParseError::InvalidId),
            (format!("https://open.spotify.com/playlist/{PLAYLIST_ID}/extra"), ParseError::InvalidLink),
            (String::new(), ParseError::InvalidLink),
            (format!("spotify:playlist:{PLAYLIST_ID}:extra"), ParseError::InvalidLink),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_spotify_link(&input), Err(expected), "input: {input}");
        }
    }

    #[test]
    fn embed_url_uses_parsed_kind_and_id() {
        assert_eq!(
            embed_url(&SpotifyRef { kind: SpotifyKind::Playlist, id: PLAYLIST_ID.to_string() }),
            format!("https://open.spotify.com/embed/playlist/{PLAYLIST_ID}")
        );
        assert_eq!(
            embed_url(&SpotifyRef { kind: SpotifyKind::Album, id: ALBUM_ID.to_string() }),
            format!("https://open.spotify.com/embed/album/{ALBUM_ID}")
        );
    }

    #[test]
    fn playlist_fixture_parses_exactly() {
        let html = include_str!("../../../../../../tests/fixtures/spotify/playlist.html");
        let collection = parse_embed_page(html).unwrap();
        assert_eq!(collection.name, "Morning Focus");
        assert_eq!(collection.kind, SpotifyKind::Playlist);
        assert!(!collection.truncated);
        assert_eq!(collection.tracks.len(), 3);
        assert_eq!(collection.tracks[0].title, "Golden Hour");
        assert_eq!(collection.tracks[0].artists, ["JVKE"]);
        assert_eq!(collection.tracks[0].duration_ms, Some(189_000));
        assert_eq!(collection.tracks[1].title, "Midnight City (feat. Someone)");
        assert_eq!(collection.tracks[1].artists, ["Artist One", "Artist Two", "Artist Three"]);
        assert_eq!(collection.tracks[1].duration_ms, Some(243_000));
        assert_eq!(collection.tracks[2].title, "Clair de Lune");
        assert_eq!(collection.tracks[2].artists, ["Claude Debussy"]);
        assert_eq!(collection.tracks[2].duration_ms, Some(300_000));
    }

    #[test]
    fn album_fixture_parses_exactly() {
        let html = include_str!("../../../../../../tests/fixtures/spotify/album.html");
        let collection = parse_embed_page(html).unwrap();
        assert_eq!(collection.name, "Blue in Green");
        assert_eq!(collection.kind, SpotifyKind::Album);
        assert!(!collection.truncated);
        assert_eq!(collection.tracks.len(), 2);
        assert_eq!(collection.tracks[0].title, "So What");
        assert_eq!(collection.tracks[0].artists, ["Miles Davis"]);
        assert_eq!(collection.tracks[0].duration_ms, Some(545_000));
        assert_eq!(collection.tracks[1].title, "Freddie Freeloader");
        assert_eq!(collection.tracks[1].artists, ["Miles Davis"]);
        assert_eq!(collection.tracks[1].duration_ms, Some(586_000));
    }

    #[test]
    fn broken_page_is_schema_changed() {
        let html = include_str!("../../../../../../tests/fixtures/spotify/broken.html");
        assert_eq!(parse_embed_page(html), Err(EmbedError::SchemaChanged));
        assert_eq!(parse_embed_page(""), Err(EmbedError::SchemaChanged));
        assert_eq!(
            parse_embed_page(r#"<script id="__NEXT_DATA__" type="application/json">{"props":{}}</script>"#),
            Err(EmbedError::SchemaChanged)
        );
        assert_eq!(
            parse_embed_page(r#"<script id="__NEXT_DATA__" type="application/json">not json</script>"#),
            Err(EmbedError::SchemaChanged)
        );
    }

    fn synthetic_page(count: usize) -> String {
        let mut tracks = String::new();
        for index in 0..count {
            if index > 0 {
                tracks.push(',');
            }
            let _ = write!(tracks, r#"{{"title":"Track {index}","subtitle":"Synthetic Artist","duration":200000}}"#);
        }
        format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"state":{{"data":{{"entity":{{"name":"Synthetic","type":"playlist","trackList":[{tracks}]}}}}}}}}}}}}</script>"#
        )
    }

    #[test]
    fn truncation_flag_at_cap() {
        let full = parse_embed_page(&synthetic_page(100)).unwrap();
        assert_eq!(full.tracks.len(), 100);
        assert!(full.truncated);
        assert_eq!(full.tracks[99].title, "Track 99");
        let under = parse_embed_page(&synthetic_page(99)).unwrap();
        assert_eq!(under.tracks.len(), 99);
        assert!(!under.truncated);
    }

    #[test]
    fn missing_or_mistyped_track_array_is_schema_changed() {
        let missing = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"No Tracks","type":"playlist"}}}}}}</script>"#;
        assert_eq!(parse_embed_page(missing), Err(EmbedError::SchemaChanged));
        let mistyped = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Bad","type":"playlist","trackList":"nope"}}}}}}</script>"#;
        assert_eq!(parse_embed_page(mistyped), Err(EmbedError::SchemaChanged));
        let mistyped_tracks = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Bad","type":"album","tracks":42}}}}}}</script>"#;
        assert_eq!(parse_embed_page(mistyped_tracks), Err(EmbedError::SchemaChanged));
        let empty = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Empty","type":"playlist","trackList":[]}}}}}}</script>"#;
        let collection = parse_embed_page(empty).unwrap();
        assert_eq!(collection.name, "Empty");
        assert_eq!(collection.tracks.len(), 0);
        assert!(!collection.truncated);
    }

    #[test]
    fn truncation_counts_raw_rows_before_filtering() {
        let mut tracks = String::new();
        for index in 0..100 {
            if index > 0 {
                tracks.push(',');
            }
            if index == 99 {
                let _ = write!(tracks, r#"{{"subtitle":"No Title","duration":200000}}"#);
            } else {
                let _ =
                    write!(tracks, r#"{{"title":"Track {index}","subtitle":"Synthetic Artist","duration":200000}}"#);
            }
        }
        let page = format!(
            r#"<script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"state":{{"data":{{"entity":{{"name":"Synthetic","type":"playlist","trackList":[{tracks}]}}}}}}}}}}}}</script>"#
        );
        let collection = parse_embed_page(&page).unwrap();
        assert_eq!(collection.tracks.len(), 99);
        assert!(collection.truncated);
    }

    #[test]
    fn missing_track_pieces_skip_track() {
        let html = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Partial","type":"playlist","trackList":[{"title":"Kept","subtitle":"Artist","duration":1000},{"subtitle":"No Title","duration":2000},{"title":"No Duration"}]}}}}}}</script>"#;
        let collection = parse_embed_page(html).unwrap();
        assert_eq!(collection.name, "Partial");
        assert_eq!(collection.tracks.len(), 2);
        assert_eq!(collection.tracks[0].title, "Kept");
        assert_eq!(collection.tracks[0].duration_ms, Some(1000));
        assert_eq!(collection.tracks[1].title, "No Duration");
        assert_eq!(collection.tracks[1].artists.len(), 0);
        assert_eq!(collection.tracks[1].duration_ms, None);
    }
}
