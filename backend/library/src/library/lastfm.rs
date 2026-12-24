//! Artist biography and similar artists from Last.fm.
//!
//! The records live in a B+Tree file next to the Deezer relations and are
//! read per request, so nothing of them stays in memory. Only the
//! background job writes them. The API key comes from the scrobbling
//! settings and never enters a record, an error text or a log line.

use super::{
    deezer::{is_unknown_artist, json_text, read_json, DeezerError, DAY_SECS},
    lookup_store::{blocking, flush, read_record, take_stale, LookupRecord, MAX_FAILURES_IN_A_ROW, WRITE_INTERVAL},
};
use crate::library::{artists_match, normalize_match_text};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path, time::Duration};
use tokio::{
    sync::Mutex,
    time::{sleep, Instant},
};
use tuliprox_core::model::LastFmInfoConfig;

/// File name of the records inside the Last.fm directory. Each language has its own file, so a new language is asked
/// for at once.
#[must_use]
pub fn lastfm_file(language: &str) -> String { format!("info-{language}.db") }

const SIMILAR_LIMIT: usize = 50;
const BIO_MAX_BYTES: usize = 8 * 1024;
const REQUEST_INTERVAL: Duration = Duration::from_millis(500);
const API_BASE_URL: &str = "https://ws.audioscrobbler.com/2.0";
const READ_MORE: &str = "read more on last.fm";
const VARIOUS_ARTISTS: &str = "various artists";

/// What Last.fm knows about one artist. Empty fields record a miss.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistInfoRecord {
    pub updated_at: i64,
    pub biography: Option<String>,
    pub url: Option<String>,
    /// Artist names, most similar first.
    pub similar: Vec<String>,
}

impl LookupRecord for ArtistInfoRecord {
    fn updated_at(&self) -> i64 { self.updated_at }
}

/// Reads the stored info of one artist. Blocking.
#[must_use]
pub fn read_artist_info(dir: &Path, language: &str, artist: &str) -> Option<ArtistInfoRecord> {
    read_record(&dir.join(lastfm_file(language)), &normalize_match_text(artist))
}

/// The Last.fm order first, then the Deezer names that are missing.
/// Names compare after folding; the first spelling wins.
#[must_use]
pub fn merged_similar_names(lastfm: &[String], deezer: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut merged = Vec::new();
    for name in lastfm.iter().chain(deezer.iter()) {
        let key = normalize_match_text(name);
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        merged.push(name.clone());
    }
    merged
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum LastfmError {
    #[error("rate limited (429)")]
    RateLimited,
    #[error("server error ({0})")]
    Server(u16),
    #[error("unexpected status ({0})")]
    Status(u16),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("request timed out")]
    Timeout,
    #[error("api error ({0})")]
    Api(i64),
}

impl LastfmError {
    /// Limits, outages and a refused key stop the whole run. Last.fm answers some single artists with other error
    /// numbers again and again, those only skip the artist.
    #[must_use]
    pub fn stops_run(&self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Server(_) | Self::Status(401 | 403) | Self::Api(10 | 11 | 16 | 26 | 29)
        )
    }
}

impl From<DeezerError> for LastfmError {
    fn from(err: DeezerError) -> Self {
        match err {
            DeezerError::RateLimited => Self::RateLimited,
            DeezerError::Server(status) => Self::Server(status),
            DeezerError::Status(status) => Self::Status(status),
            DeezerError::Timeout => Self::Timeout,
            DeezerError::Transport(message) => Self::Transport(message),
            DeezerError::TooLarge
            | DeezerError::BadContentType(_)
            | DeezerError::InvalidImageUrl(_)
            | DeezerError::InvalidImage => Self::Transport("request failed".to_string()),
        }
    }
}

/// Rate-limited Last.fm API client. The base URL and the key are fields
/// so tests can point it at a local mock server. The key stays out of
/// every error text: request errors go through `without_url()` in
/// `read_json`.
pub struct LastfmClient {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    next_slot: Mutex<Instant>,
}

impl LastfmClient {
    #[must_use]
    pub fn new(http: reqwest::Client, api_key: Option<String>) -> Self {
        Self { http, base_url: API_BASE_URL.to_string(), api_key, next_slot: Mutex::new(Instant::now()) }
    }

    #[must_use]
    pub fn with_base_url(http: reqwest::Client, api_key: Option<String>, base_url: &str) -> Self {
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            next_slot: Mutex::new(Instant::now()),
        }
    }

    fn has_api_key(&self) -> bool { self.api_key.as_deref().is_some_and(|key| !key.trim().is_empty()) }

    async fn reserve_slot(&self) {
        // At most two requests per second.
        let scheduled_at = {
            let mut next_slot = self.next_slot.lock().await;
            let slot = (*next_slot).max(Instant::now());
            *next_slot = slot + REQUEST_INTERVAL;
            slot
        };
        let now = Instant::now();
        if scheduled_at > now {
            sleep(scheduled_at - now).await;
        }
    }

    /// One API call. `Ok(None)` is error 6 or its HTTP status, the
    /// artist is not known.
    async fn get_json(&self, query: &[(&str, &str)]) -> Result<Option<serde_json::Value>, LastfmError> {
        self.reserve_slot().await;
        let Some(api_key) = self.api_key.as_deref().filter(|key| !key.trim().is_empty()) else {
            return Err(LastfmError::Transport("missing api key".to_string()));
        };
        let request = self.http.get(&self.base_url).query(query).query(&[("api_key", api_key), ("format", "json")]);
        let json = match read_json(request).await {
            Err(DeezerError::Status(400 | 404)) => return Ok(None),
            answer => answer?,
        };
        match json.get("error").and_then(serde_json::Value::as_i64) {
            None => Ok(Some(json)),
            Some(6) => Ok(None),
            Some(code) => Err(LastfmError::Api(code)),
        }
    }

    /// Biography, URL and similar artists of the artist with exactly
    /// this name. Without such an artist the record is a miss.
    async fn artist_info(&self, artist: &str, language: &str, now_secs: i64) -> Result<ArtistInfoRecord, LastfmError> {
        let miss = ArtistInfoRecord { updated_at: now_secs, ..ArtistInfoRecord::default() };
        let Some(info) = self
            .get_json(&[("method", "artist.getInfo"), ("artist", artist), ("autocorrect", "0"), ("lang", language)])
            .await?
        else {
            return Ok(miss);
        };
        let Some(found) = info.get("artist") else { return Ok(miss) };
        if !artists_match(&json_text(found, "name"), artist) {
            return Ok(miss);
        }
        let similar = match self
            .get_json(&[("method", "artist.getSimilar"), ("artist", artist), ("autocorrect", "0"), ("limit", "50")])
            .await?
        {
            Some(json) => similar_names(&json, artist),
            None => Vec::new(),
        };
        Ok(ArtistInfoRecord {
            updated_at: now_secs,
            biography: biography_of(found),
            url: lastfm_url(&json_text(found, "url")),
            similar,
        })
    }
}

fn similar_names(json: &serde_json::Value, artist: &str) -> Vec<String> {
    let Some(root) = json.get("similarartists") else { return Vec::new() };
    // An answer for another artist counts as a miss.
    if let Some(name) = root.pointer("/@attr/artist").and_then(serde_json::Value::as_str) {
        if !artists_match(name, artist) {
            return Vec::new();
        }
    }
    root.get("artist")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| json_text(item, "name"))
                .filter(|name| !name.is_empty())
                .take(SIMILAR_LIMIT)
                .collect()
        })
        .unwrap_or_default()
}

/// The biography of one `artist.getInfo` answer: `bio.content`, then
/// `bio.summary`, as plain text.
fn biography_of(found: &serde_json::Value) -> Option<String> {
    let bio = found.get("bio")?;
    clean_biography(&json_text(bio, "content")).or_else(|| clean_biography(&json_text(bio, "summary")))
}

/// Keeps only https addresses of last.fm itself.
fn lastfm_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?;
    if parsed.scheme() == "https" && (host == "last.fm" || host == "www.last.fm") {
        Some(url.trim().to_string())
    } else {
        None
    }
}

/// One biography as plain text: the trailing Last.fm link and licence
/// sentence are dropped, tags are removed, entities decoded and
/// paragraphs kept. Empty results are `None`.
fn clean_biography(raw: &str) -> Option<String> {
    let text = strip_tags(&raw[..read_more_cut(raw)]);
    // Anyone can edit the text and some players show it as HTML, so no decoded tag may stay.
    let text =
        decode_entities(&text).replace(|ch: char| matches!(ch, '<' | '>') || (ch.is_control() && ch != '\n'), " ");
    let plain = plain_paragraphs(&text);
    let plain = truncate_bytes(&plain, BIO_MAX_BYTES).trim_end();
    (!plain.is_empty()).then(|| plain.to_string())
}

/// End of the biography proper: the `Read more on Last.fm` link text
/// and everything after it (the licence sentence) go away.
fn read_more_cut(raw: &str) -> usize {
    let Some(pos) = raw.to_ascii_lowercase().find(READ_MORE) else { return raw.len() };
    let before = raw[..pos].trim_end();
    // The link text sits in an anchor tag; the tag goes with the text.
    if before.ends_with('>') {
        if let Some(lt) = before.rfind('<') {
            return lt;
        }
    }
    pos
}

/// Drops tags and turns paragraph and break tags into line breaks.
fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let Some(lt) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..lt]);
        let Some(gt) = rest[lt..].find('>') else {
            out.push_str(&rest[lt..]);
            break;
        };
        let tag = rest[lt + 1..lt + gt].trim().to_ascii_lowercase();
        let name = tag.trim_start_matches('/').split_whitespace().next().unwrap_or_default();
        match (tag.starts_with('/'), name) {
            (_, "br") | (false, "p") => out.push('\n'),
            (true, "p") => out.push_str("\n\n"),
            _ => {}
        }
        rest = &rest[lt + gt + 1..];
    }
    out
}

const MAX_ENTITY_LEN: usize = 10;

/// Decodes the basic HTML entities; unknown ones stay as written.
fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        // Entities are short, so the search never runs to the end of the text.
        let semi = after.bytes().take(MAX_ENTITY_LEN + 1).position(|byte| byte == b';');
        if let Some((semi, ch)) = semi.and_then(|semi| Some((semi, decode_entity(&after[..semi])?))) {
            out.push(ch);
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
        }
        _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
        _ => None,
    }
}

/// Squashes each line to single spaces and collapses blank lines to one.
fn plain_paragraphs(input: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in input.lines() {
        let squeezed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if squeezed.is_empty() {
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
        } else {
            lines.push(squeezed);
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn truncate_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastfmRunSummary {
    pub looked_up: usize,
    pub stopped: bool,
}

/// Looks up the info of every artist without a fresh record. The caller
/// runs one job at a time. `cancelled` is polled between artists.
/// Finished artists stay stored when the run stops, so the next run
/// continues behind them. `drop_gone` removes the records of artists
/// that are not in `artists`.
pub async fn run_lastfm_lookups(
    client: &LastfmClient,
    dir: &Path,
    config: &LastFmInfoConfig,
    artists: impl IntoIterator<Item = String>,
    now_secs: i64,
    drop_gone: bool,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> LastfmRunSummary {
    let mut summary = LastfmRunSummary::default();
    if !config.enabled {
        return summary;
    }
    if !client.has_api_key() {
        warn!("Last.fm artist info lookup has no API key and is skipped");
        return summary;
    }
    let wanted: BTreeMap<String, Option<String>> = artists
        .into_iter()
        .filter(|name| !is_unknown_artist(name))
        .map(|name| (normalize_match_text(&name), name))
        .filter(|(key, _)| !key.is_empty() && key != VARIOUS_ARTISTS)
        .map(|(key, name)| (key, Some(name)))
        .collect();
    let job = LastfmJob { client, dir, config };
    if let Err(err) = job.run(wanted, now_secs, drop_gone, cancelled, &mut summary).await {
        warn!("Last.fm artist info in {} could not be stored: {err}", dir.display());
        summary.stopped = true;
    }
    if summary.looked_up > 0 {
        info!("Last.fm artist info: {} artists looked up", summary.looked_up);
    }
    summary
}

struct LastfmJob<'a> {
    client: &'a LastfmClient,
    dir: &'a Path,
    config: &'a LastFmInfoConfig,
}

impl LastfmJob<'_> {
    async fn run(
        &self,
        wanted: BTreeMap<String, Option<String>>,
        now_secs: i64,
        drop_gone: bool,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
        summary: &mut LastfmRunSummary,
    ) -> io::Result<()> {
        tokio::fs::create_dir_all(self.dir).await?;
        let max_age = i64::from(self.config.cache_days.max(1)) * DAY_SECS;
        let path = self.dir.join(lastfm_file(&self.config.language));
        let tree_path = path.clone();
        let stale =
            blocking(move || take_stale::<ArtistInfoRecord, _>(&tree_path, wanted, now_secs, max_age, drop_gone))
                .await?
                .lookups;
        let mut pending = Vec::new();
        let mut failures = 0;
        for (key, artist) in stale {
            if cancelled() {
                summary.stopped = true;
                break;
            }
            match self.client.artist_info(&artist, &self.config.language, now_secs).await {
                Ok(record) => {
                    failures = 0;
                    summary.looked_up += 1;
                    pending.push((key, record));
                    if pending.len() >= WRITE_INTERVAL {
                        flush(&path, &mut pending).await?;
                    }
                }
                Err(err) => {
                    failures += 1;
                    if err.stops_run() || failures >= MAX_FAILURES_IN_A_ROW {
                        warn!("Last.fm artist info stopped: {err}");
                        summary.stopped = true;
                        break;
                    }
                }
            }
        }
        flush(&path, &mut pending).await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::deezer::tests::{start_mock, MockServer},
        biography_of, clean_biography, decode_entities, lastfm_file, lastfm_url, merged_similar_names,
        read_artist_info, run_lastfm_lookups, ArtistInfoRecord, LastFmInfoConfig, LastfmClient, DAY_SECS,
    };

    const NOW: i64 = 1_700_000_000;
    const BIO_CONTENT: &str = "<p>First &amp; foremost.</p><p>Second&nbsp;line.<br>Third.</p><a href=\"https://www.last.fm/music/Nilufer\">Read more on Last.fm</a>. User-contributed text is available under the Creative Commons licence.";
    const BIO_PLAIN: &str = "First & foremost.\n\nSecond line.\nThird.";

    fn config() -> LastFmInfoConfig { LastFmInfoConfig { enabled: true, cache_days: 30, language: "en".to_string() } }

    fn names(list: &[&str]) -> Vec<String> { list.iter().map(ToString::to_string).collect() }

    fn test_client(base: &str) -> LastfmClient {
        let http = reqwest::Client::builder().no_proxy().build().expect("test client");
        LastfmClient::with_base_url(http, Some("test-key".to_string()), base)
    }

    async fn hit_server() -> MockServer {
        start_mock(|path: &str, _text: &str| {
            let body = if path.contains("method=artist.getInfo") && path.contains("Nobody") {
                r#"{"error":6,"message":"The artist you supplied could not be found"}"#.to_string()
            } else if path.contains("method=artist.getInfo") {
                format!(
                    r#"{{"artist":{{"name":"Nilüfer","url":"https://www.last.fm/music/Nilufer","bio":{{"content":{content},"summary":"Fallback."}}}}}}"#,
                    content = serde_json::to_string(BIO_CONTENT).expect("bio json")
                )
            } else if path.contains("method=artist.getSimilar") {
                r#"{"similarartists":{"artist":[{"name":"Sezen Aksu"},{"name":""},{"name":"Ajda Pekkan"}],"@attr":{"artist":"Nilüfer"}}}"#.to_string()
            } else {
                return (404, "text/plain", Vec::new());
            };
            (200, "application/json", body.as_bytes().to_vec())
        })
        .await
    }

    fn hit_record() -> ArtistInfoRecord {
        ArtistInfoRecord {
            updated_at: NOW,
            biography: Some(BIO_PLAIN.to_string()),
            url: Some("https://www.last.fm/music/Nilufer".to_string()),
            similar: names(&["Sezen Aksu", "Ajda Pekkan"]),
        }
    }

    #[tokio::test]
    async fn records_are_stored_kept_fresh_and_dropped_with_the_artist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = hit_server().await;
        let client = test_client(&server.base);
        let artists = names(&["Nilufer", "NILUFER", "Unknown Artist", "Various Artists", "Nobody"]);

        let first = run_lastfm_lookups(&client, dir.path(), &config(), artists.clone(), NOW, true, &|| false).await;
        assert_eq!((first.looked_up, first.stopped), (2, false));
        assert_eq!(read_artist_info(dir.path(), "en", "nilüfer"), Some(hit_record()));
        assert_eq!(
            read_artist_info(dir.path(), "en", "Nobody"),
            Some(ArtistInfoRecord { updated_at: NOW, ..ArtistInfoRecord::default() })
        );

        let fresh =
            run_lastfm_lookups(&client, dir.path(), &config(), artists, NOW + 29 * DAY_SECS, true, &|| false).await;
        assert_eq!(fresh.looked_up, 0);

        run_lastfm_lookups(&client, dir.path(), &config(), Vec::new(), NOW, false, &|| false).await;
        assert!(read_artist_info(dir.path(), "en", "Nilufer").is_some(), "drop_gone false keeps the records");
        run_lastfm_lookups(&client, dir.path(), &config(), Vec::new(), NOW, true, &|| false).await;
        assert_eq!(read_artist_info(dir.path(), "en", "Nilufer"), None);
        server.stop();
    }

    #[tokio::test]
    async fn a_wrong_artist_name_is_a_stored_miss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            let body = if path.contains("artist.getInfo") {
                r#"{"artist":{"name":"Other Artist","url":"https://www.last.fm/music/Other","bio":{"content":"<p>Wrong.</p>"}}}"#
            } else {
                r#"{"similarartists":{"artist":[{"name":"Sezen Aksu"}],"@attr":{"artist":"Other Artist"}}}"#
            };
            (200, "application/json", body.as_bytes().to_vec())
        })
        .await;
        let client = test_client(&server.base);
        run_lastfm_lookups(&client, dir.path(), &config(), names(&["Someone"]), NOW, true, &|| false).await;
        assert_eq!(
            read_artist_info(dir.path(), "en", "Someone"),
            Some(ArtistInfoRecord { updated_at: NOW, ..ArtistInfoRecord::default() })
        );
        assert_eq!(server.count("getSimilar"), 0);
        server.stop();
    }

    #[tokio::test]
    async fn each_error_answer_stops_the_run_without_storing() {
        for code in [29_i64, 11, 16, 10, 26] {
            let dir = tempfile::tempdir().expect("tempdir");
            let server = start_mock(move |_path: &str, _text: &str| {
                (200, "application/json", format!(r#"{{"error":{code},"message":"failed"}}"#).into_bytes())
            })
            .await;
            let client = test_client(&server.base);
            let summary =
                run_lastfm_lookups(&client, dir.path(), &config(), names(&["Alpha", "Beta"]), NOW, true, &|| false)
                    .await;
            assert_eq!((summary.looked_up, summary.stopped), (0, true), "api error {code}");
            assert_eq!(read_artist_info(dir.path(), "en", "Alpha"), None, "api error {code} stores nothing");
            assert_eq!(server.count("Beta"), 0, "api error {code} stops before Beta");
            server.stop();
        }
        for status in [429_u16, 500, 503] {
            let dir = tempfile::tempdir().expect("tempdir");
            let server = start_mock(move |_path: &str, _text: &str| (status, "application/json", Vec::new())).await;
            let client = test_client(&server.base);
            let summary =
                run_lastfm_lookups(&client, dir.path(), &config(), names(&["Alpha"]), NOW, true, &|| false).await;
            assert_eq!((summary.looked_up, summary.stopped), (0, true), "http {status}");
            assert_eq!(read_artist_info(dir.path(), "en", "Alpha"), None, "http {status} stores nothing");
            server.stop();
        }
    }

    #[tokio::test]
    async fn an_error_for_one_artist_only_skips_that_artist() {
        for (status, body, stored_miss) in
            [(200, r#"{"error":8,"message":"failed"}"#, false), (404, "", true), (400, "", true)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let server = start_mock(move |path: &str, _text: &str| {
                if path.contains("Alpha") {
                    (status, "application/json", body.as_bytes().to_vec())
                } else {
                    (200, "application/json", br#"{"artist":{"name":"Beta","bio":{"summary":"Text."}}}"#.to_vec())
                }
            })
            .await;
            let client = test_client(&server.base);
            let summary =
                run_lastfm_lookups(&client, dir.path(), &config(), names(&["Alpha", "Beta"]), NOW, true, &|| false)
                    .await;
            assert_eq!((summary.looked_up, summary.stopped), (1 + usize::from(stored_miss), false), "{status}");
            let miss = ArtistInfoRecord { updated_at: NOW, ..ArtistInfoRecord::default() };
            assert_eq!(read_artist_info(dir.path(), "en", "Alpha"), stored_miss.then_some(miss), "{status}");
            let beta = read_artist_info(dir.path(), "en", "Beta").and_then(|record| record.biography);
            assert_eq!(beta.as_deref(), Some("Text."), "{status}");
            assert_eq!(read_artist_info(dir.path(), "de", "Beta"), None, "{status}");
            server.stop();
        }
    }

    #[tokio::test]
    async fn the_key_stays_out_of_error_texts() {
        let http = reqwest::Client::builder().no_proxy().build().expect("test client");
        let client = LastfmClient::with_base_url(http, Some("SECRET-KEY-123".to_string()), "http://127.0.0.1:9");
        let err = client.artist_info("Alpha", "en", NOW).await.expect_err("a closed port fails");
        let text = err.to_string();
        assert!(!text.contains("SECRET-KEY-123"), "key in error text: {text}");
        assert!(!text.contains("api_key"), "parameter name in error text: {text}");
        assert!(!text.contains("127.0.0.1"), "address in error text: {text}");
    }

    #[test]
    fn entities_are_decoded_and_long_ones_stay_as_written() {
        assert_eq!(decode_entities("Tom &amp; Jerry &#39;n&#39; Co"), "Tom & Jerry 'n' Co");
        assert_eq!(decode_entities("a &unknown; b & c;"), "a &unknown; b & c;");
        assert_eq!(
            decode_entities("&averyverylongname; \u{e4}&\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}"),
            "&averyverylongname; \u{e4}&\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}"
        );
        assert_eq!(decode_entities(&"&".repeat(300_000)).len(), 300_000);
    }

    #[test]
    fn biography_cleaning_keeps_paragraphs_and_drops_the_rest() {
        assert_eq!(clean_biography(BIO_CONTENT), Some(BIO_PLAIN.to_string()));
        assert_eq!(clean_biography(""), None);
        assert_eq!(
            clean_biography("<p><a href=\"https://www.last.fm/x\">Read more on Last.fm</a>. Licence.</p>"),
            None
        );
        assert_eq!(
            clean_biography("<p>A &#39;quote&#39; &quot;here&quot; &#x41; &lt;tag&gt; &unknown;</p>"),
            Some("A 'quote' \"here\" A tag &unknown;".to_string())
        );
        assert_eq!(clean_biography("Made with &#0;love, 1 < 2"), Some("Made with love, 1 2".to_string()));
        let long = format!("<p>{}</p>", "a".repeat(9000));
        let cleaned = clean_biography(&long).expect("long biography cleans");
        assert_eq!(cleaned.len(), 8192);
        assert!(cleaned.bytes().all(|byte| byte == b'a'));
    }

    #[test]
    fn biography_falls_back_to_the_summary_and_the_url_is_checked() {
        let found = serde_json::json!({"bio": {"content": "<p></p>", "summary": "<p>Short &amp; sweet.</p>"}});
        assert_eq!(biography_of(&found), Some("Short & sweet.".to_string()));
        assert_eq!(lastfm_url("https://www.last.fm/music/X"), Some("https://www.last.fm/music/X".to_string()));
        assert_eq!(lastfm_url("https://last.fm/music/X"), Some("https://last.fm/music/X".to_string()));
        assert_eq!(lastfm_url("http://www.last.fm/music/X"), None);
        assert_eq!(lastfm_url("https://music.last.fm/music/X"), None);
        assert_eq!(lastfm_url("https://last.fm.evil.example/music/X"), None);
    }

    #[test]
    fn merged_order_is_lastfm_first_then_new_deezer_names() {
        assert_eq!(
            merged_similar_names(&names(&["B", "A"]), &names(&["a", "C", "B", "", "D"])),
            names(&["B", "A", "C", "D"])
        );
    }

    #[tokio::test]
    async fn a_disabled_switch_and_a_missing_key_request_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = hit_server().await;
        let client = test_client(&server.base);
        let mut off = config();
        off.enabled = false;
        let summary = run_lastfm_lookups(&client, dir.path(), &off, names(&["Nilufer"]), NOW, true, &|| false).await;
        assert_eq!((summary.looked_up, summary.stopped), (0, false));
        assert_eq!(server.count("/"), 0);
        assert!(!dir.path().join(lastfm_file("en")).exists());

        let http = reqwest::Client::builder().no_proxy().build().expect("test client");
        let keyless = LastfmClient::with_base_url(http, None, &server.base);
        let summary =
            run_lastfm_lookups(&keyless, dir.path(), &config(), names(&["Nilufer"]), NOW, true, &|| false).await;
        assert_eq!((summary.looked_up, summary.stopped), (0, false));
        assert_eq!(server.count("/"), 0);
        assert!(!dir.path().join(lastfm_file("en")).exists());
        server.stop();
    }

    #[tokio::test]
    async fn a_damaged_file_reads_empty_and_is_rebuilt() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(lastfm_file("en")), b"damaged").expect("write");
        assert_eq!(read_artist_info(dir.path(), "en", "Nilufer"), None);
        let server = hit_server().await;
        let client = test_client(&server.base);
        let summary =
            run_lastfm_lookups(&client, dir.path(), &config(), names(&["Nilufer"]), NOW, true, &|| false).await;
        assert_eq!((summary.looked_up, summary.stopped), (1, false));
        assert_eq!(read_artist_info(dir.path(), "en", "Nilufer"), Some(hit_record()));
        server.stop();
    }
}
