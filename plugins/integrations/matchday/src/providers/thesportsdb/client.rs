//! The TheSportsDB HTTP client: URL building, credential redaction, shared
//! backoff gate, and raw JSON.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::{DEFAULT_THESPORTSDB_API_KEY, DEFAULT_THESPORTSDB_BASE_URL},
};
use chrono::NaiveDate;
use serde_json::Value;

/// Longest TheSportsDB API key accepted as a URL path segment.
const MAX_API_KEY_BYTES: usize = 128;

/// Why a TheSportsDB request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// TheSportsDB asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A league id that is not a valid provider id, so it cannot go in a query.
    InvalidId(String),
    /// A season that is empty, too long, or contains non-digit characters.
    InvalidSeason(String),
    /// A round number that is empty, too long, or contains non-digit characters.
    InvalidRound(String),
    /// An empty league name, so `search_all_teams.php` cannot be queried.
    InvalidLeagueName,
    /// An API key that is empty, too long, or contains characters outside a URL
    /// path segment. The raw key is never copied into the error value.
    InvalidApiKey,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "thesportsdb request failed: {message}"),
            Self::Status(status) => write!(f, "thesportsdb answered http {status}"),
            Self::Backoff { until } => write!(f, "thesportsdb asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "thesportsdb answer is not json: {message}"),
            Self::InvalidId(id) => write!(f, "`{id}` is not a thesportsdb provider id"),
            Self::InvalidSeason(season) => write!(f, "`{season}` is not a thesportsdb season"),
            Self::InvalidRound(round) => write!(f, "`{round}` is not a thesportsdb round"),
            Self::InvalidLeagueName => write!(f, "thesportsdb league name is empty"),
            Self::InvalidApiKey => {
                write!(f, "thesportsdb api key is too long or contains characters outside A-Z, a-z, 0-9, _ and -")
            }
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the TheSportsDB wait ends, when TheSportsDB asked to slow down.
    #[must_use]
    pub fn backoff_until(&self) -> Option<i64> {
        if let Self::Backoff { until } = self {
            Some(*until)
        } else {
            None
        }
    }
}

impl From<HttpError> for Error {
    fn from(err: HttpError) -> Self {
        match err {
            HttpError::Transport(message) => Self::Transport(message),
            HttpError::Status(status) => Self::Status(status),
            HttpError::Backoff { until } => Self::Backoff { until },
            HttpError::Decode(message) => Self::Decode(message),
        }
    }
}

impl From<Error> for String {
    fn from(err: Error) -> Self { err.to_string() }
}

/// Requests to the TheSportsDB v1 JSON API below one base URL and API key.
#[derive(Clone)]
pub struct Client {
    base_url: String,
    api_key: String,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client").field("base_url", &self.base_url).field("api_key", &"***").finish()
    }
}

impl Client {
    /// A client for `base_url` and `api_key`, trimming whitespace (and trailing
    /// slashes on `base_url`) and falling back to the built-in defaults when
    /// blank.
    #[must_use]
    pub fn new(base_url: &str, api_key: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved_base = if base.is_empty() { DEFAULT_THESPORTSDB_BASE_URL } else { base };
        let key = api_key.trim();
        let resolved_key = if key.is_empty() { DEFAULT_THESPORTSDB_API_KEY } else { key };
        Self { base_url: resolved_base.to_string(), api_key: resolved_key.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// Events of `league_id` grouped by TheSportsDB's UK match `date`
    /// (`eventsday.php?d=YYYY-MM-DD&l=<id>`).
    pub fn day(&self, league_id: &str, date: NaiveDate) -> Result<Value, Error> {
        self.validate_api_key()?;
        let league_id = path_id(league_id)?;
        let path = format!("eventsday.php?d={}&l={league_id}", date.format("%Y-%m-%d"));
        self.get_path(league_id, &path)
    }

    /// Events of `league_id` in `season` and `round`
    /// (`eventsround.php?id=<id>&r=<round>&s=<season>`).
    pub fn round(&self, league_id: &str, season: &str, round: &str) -> Result<Value, Error> {
        self.validate_api_key()?;
        let league_id = path_id(league_id)?;
        let season = digits_only(season).ok_or_else(|| Error::InvalidSeason(season.trim().to_string()))?;
        let round = digits_only(round).ok_or_else(|| Error::InvalidRound(round.trim().to_string()))?;
        let path = format!("eventsround.php?id={league_id}&r={round}&s={season}");
        self.get_path(league_id, &path)
    }

    /// Teams of `league_name` (`search_all_teams.php?l=<url-encoded name>`).
    pub fn teams(&self, league_name: &str) -> Result<Value, Error> {
        self.validate_api_key()?;
        let name = league_name.trim();
        if name.is_empty() {
            return Err(Error::InvalidLeagueName);
        }
        let encoded = encode_query_component(name);
        let path = format!("search_all_teams.php?l={encoded}");
        self.get_path(&path, &path)
    }

    fn validate_api_key(&self) -> Result<(), Error> {
        let valid = !self.api_key.is_empty()
            && self.api_key.len() <= MAX_API_KEY_BYTES
            && self.api_key.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidApiKey)
        }
    }

    fn get_path(&self, route: &str, path: &str) -> Result<Value, Error> {
        let url = format!("{}/{}/{path}", self.base_url, self.api_key);
        let log_url = format!("{}/***/{path}", self.base_url);
        Ok(providers::http_get_json_redacted(Gate::THESPORTSDB, &url, &log_url, Some(&self.api_key), route, None)?)
    }
}

fn path_id(id: &str) -> Result<&str, Error> { providers::validate_path_id(id).map_err(Error::InvalidId) }

fn digits_only(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= providers::MAX_ID_BYTES
        && trimmed.bytes().all(|byte| byte.is_ascii_digit());
    valid.then_some(trimmed)
}

/// RFC 3986 percent-encoding for a query parameter value (`' '` -> `%20`).
fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS},
        HTTP_MAX_ATTEMPTS as MAX_ATTEMPTS, MAX_ID_BYTES,
    };
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18983";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn client_at(now: i64, key: &str) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE, key)
    }

    #[test]
    fn base_url_and_api_key_are_trimmed_and_blank_falls_back_to_defaults() {
        assert_eq!(Client::new(" https://example.test/api/ ", " 123 ").base_url(), "https://example.test/api");
        assert_eq!(Client::new("   ", "   ").base_url(), DEFAULT_THESPORTSDB_BASE_URL);
        assert_eq!(Client::new("///", "").base_url(), DEFAULT_THESPORTSDB_BASE_URL);

        mock::reset();
        mock::set_now(NOW);
        let default_key_client = Client::new(BASE, "   ");
        let expected_url = format!("{BASE}/123/eventsday.php?d=2026-07-04&l=4415");
        mock::http_respond(http::Method::Get, &expected_url, 200, r#"{"events":null}"#);
        assert_eq!(default_key_client.day("4415", date(2026, 7, 4)), Ok(serde_json::json!({"events": null})));
        assert_eq!(mock::http_requests()[0].url(), expected_url);
    }

    #[test]
    fn invalid_ids_names_and_api_keys_are_refused_before_any_request() {
        let client = client_at(NOW, "123");
        let long = "a".repeat(MAX_ID_BYTES + 1);
        for bad_id in ["", "   ", "4415/../x", "4415:1", "44 15", "4415?x=1", long.as_str()] {
            assert_eq!(client.day(bad_id, date(2026, 7, 4)), Err(Error::InvalidId(bad_id.trim().to_string())));
        }
        assert_eq!(client.teams("   "), Err(Error::InvalidLeagueName));

        let bad_key = "secret/key?leak";
        let bad_client = Client::new(BASE, bad_key);
        let err = bad_client.day("4415", date(2026, 7, 4)).expect_err("invalid key refused");
        assert_eq!(err, Error::InvalidApiKey);
        assert_eq!(
            err.to_string(),
            "thesportsdb api key is too long or contains characters outside A-Z, a-z, 0-9, _ and -"
        );
        assert!(!err.to_string().contains(bad_key));
        assert!(!format!("{bad_client:?}").contains(bad_key));
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn api_key_accepts_100_char_key_and_refuses_129_char_or_slash() {
        let valid_100 = format!("key_1-{}", "a".repeat(94));
        assert_eq!(valid_100.len(), 100);
        let valid_client = client_at(NOW, &valid_100);
        let valid_url = format!("{BASE}/{valid_100}/eventsday.php?d=2026-07-04&l=4415");
        mock::http_respond(http::Method::Get, &valid_url, 200, r#"{"events":null}"#);
        assert_eq!(valid_client.day("4415", date(2026, 7, 4)), Ok(serde_json::json!({"events": null})));
        assert_eq!(mock::http_requests().len(), 1);

        let too_long_key = "a".repeat(129);
        let too_long_err =
            Client::new(BASE, &too_long_key).day("4415", date(2026, 7, 4)).expect_err("129-byte key refused");
        assert_eq!(too_long_err, Error::InvalidApiKey);
        assert!(!too_long_err.to_string().contains(&too_long_key));

        let slash_key = "abc/def";
        let slash_err = Client::new(BASE, slash_key).day("4415", date(2026, 7, 4)).expect_err("slash key refused");
        assert_eq!(slash_err, Error::InvalidApiKey);
        assert!(!slash_err.to_string().contains(slash_key));
        assert_eq!(mock::http_requests().len(), 1);
    }

    #[test]
    fn teams_endpoint_percent_encodes_league_name() {
        let client = client_at(NOW, "123");
        let url = format!("{BASE}/123/search_all_teams.php?l=English%20Rugby%20League%20Super%20League");
        mock::http_respond(http::Method::Get, &url, 200, r#"{"teams":[]}"#);
        assert_eq!(client.teams(" English Rugby League Super League "), Ok(serde_json::json!({"teams": []})));
        assert_eq!(mock::http_requests()[0].url(), url);
    }

    #[test]
    fn rate_limit_and_single_403_start_thesportsdb_wait_independently() {
        let client = client_at(NOW, "123");
        let day_url = format!("{BASE}/123/eventsday.php?d=2026-07-04&l=4415");
        let teams_url = format!("{BASE}/123/search_all_teams.php?l=English%20RFL%20Championship");
        mock::http_respond(http::Method::Get, &day_url, 429, "");

        assert_eq!(client.day("4415", date(2026, 7, 4)), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::THESPORTSDB.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::OPENLIGADB.active(NOW), None);
        assert_eq!(Gate::JOLPICA.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::THESPORTSDB.key()));

        // While the wait runs, no further request is sent.
        assert_eq!(client.teams("English RFL Championship"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        // Once the wait expires, a 2xx clears it.
        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &teams_url, 200, r#"{"teams":[]}"#);
        assert_eq!(client.teams("English RFL Championship"), Ok(serde_json::json!({"teams": []})));
        assert_eq!(Gate::THESPORTSDB.active(NOW + FIRST_WAIT_SECS), None);

        // A single 403 starts the wait immediately and honors Retry-After.
        mock::http_respond_with(
            http::Method::Get,
            &day_url,
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(
            client.day("4415", date(2026, 7, 4)),
            Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS + MIN_WAIT_SECS })
        );
    }

    #[test]
    fn api_key_never_appears_in_logs_errors_debug_or_kv_state() {
        let secret = "s3cr3t-tsdb-key-99";
        let client = client_at(NOW, secret);
        assert!(!format!("{client:?}").contains(secret));

        let day_url = format!("{BASE}/{secret}/eventsday.php?d=2026-07-04&l=4415");
        let redacted_url = format!("{BASE}/***/eventsday.php?d=2026-07-04&l=4415");

        // 1. 5xx retries + non-JSON decode error containing the secret.
        for _ in 0..MAX_ATTEMPTS {
            mock::http_respond(http::Method::Get, &day_url, 503, "");
        }
        let err_503 = client.day("4415", date(2026, 7, 4)).expect_err("503 fails after retries");
        assert_eq!(err_503, Error::Status(503));
        assert!(!err_503.to_string().contains(secret));

        mock::http_respond(http::Method::Get, &day_url, 200, format!("not-json-{secret}"));
        let err_decode = client.day("4415", date(2026, 7, 4)).expect_err("bad json fails");
        assert!(!err_decode.to_string().contains(secret));

        // 2. Unmocked URL produces a transport error naming the URL; key must be redacted.
        let missing_url = format!("{BASE}/***/eventsday.php?d=2026-03-01&l=4589");
        let err_transport = client.day("4589", date(2026, 3, 1)).expect_err("unmocked url fails");
        assert!(!err_transport.to_string().contains(secret), "transport error leaked key: {err_transport}");

        // 3. 429 logs the redacted URL and stores backoff in KV without the key.
        mock::http_respond(http::Method::Get, &day_url, 429, "");
        assert_eq!(client.day("4415", date(2026, 7, 4)), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));

        let logs = mock::logs();
        assert!(logs.iter().any(|entry| entry.message.contains(&redacted_url)));
        assert!(logs.iter().any(|entry| entry.message.contains(&missing_url)));
        for entry in &logs {
            assert!(!entry.message.contains(secret), "log leaked key: {}", entry.message);
        }
        for (kv_key, kv_val) in mock::kv_snapshot() {
            assert!(!kv_key.contains(secret), "kv key leaked secret: {kv_key}");
            let text = String::from_utf8_lossy(&kv_val);
            assert!(!text.contains(secret), "kv value leaked secret: {text}");
        }
    }

    #[test]
    fn round_validates_digits_only_trims_and_redacts_api_key() {
        let secret = "round-secret-55";
        let client = client_at(NOW, secret);
        let round_url = format!("{BASE}/{secret}/eventsround.php?id=4415&r=17&s=2026");
        let redacted_url = format!("{BASE}/***/eventsround.php?id=4415&r=17&s=2026");
        mock::http_respond(http::Method::Get, &round_url, 200, r#"{"events":null}"#);

        assert_eq!(client.round("4415", " 2026 ", " 17 "), Ok(serde_json::json!({"events": null})));
        assert_eq!(mock::http_requests()[0].url(), round_url);

        for bad in ["", "   ", "2026-27", "2026a", "2026&x=1", &"9".repeat(MAX_ID_BYTES + 1)] {
            assert_eq!(client.round("4415", bad, "17"), Err(Error::InvalidSeason(bad.trim().to_string())));
            assert_eq!(client.round("4415", "2026", bad), Err(Error::InvalidRound(bad.trim().to_string())));
        }
        assert_eq!(client.round("bad/id", "2026", "17"), Err(Error::InvalidId("bad/id".to_string())));
        assert_eq!(Client::new(BASE, "bad/key").round("4415", "2026", "17"), Err(Error::InvalidApiKey));
        assert_eq!(mock::http_requests().len(), 1);

        // Unmocked round URL logs only the redacted URL.
        let missing_url = format!("{BASE}/***/eventsround.php?id=4415&r=18&s=2026");
        let err = client.round("4415", "2026", "18").expect_err("unmocked round fails");
        assert!(!err.to_string().contains(secret));
        mock::http_respond(http::Method::Get, &round_url, 429, "");
        assert_eq!(client.round("4415", "2026", "17"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        let logs = mock::logs();
        assert!(logs.iter().any(|entry| entry.message.contains(&redacted_url)));
        assert!(logs.iter().any(|entry| entry.message.contains(&missing_url)));
        assert!(logs.iter().all(|entry| !entry.message.contains(secret)));
    }
}
