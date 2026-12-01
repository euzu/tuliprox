//! The OpenLigaDB HTTP client: URL building, shared backoff gate, and raw JSON.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_OPENLIGADB_BASE_URL,
};
use serde_json::Value;

/// Why an OpenLigaDB request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// OpenLigaDB asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A shortcut that is not a provider id, so it cannot be part of a path.
    InvalidId(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "openligadb request failed: {message}"),
            Self::Status(status) => write!(f, "openligadb answered http {status}"),
            Self::Backoff { until } => write!(f, "openligadb asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "openligadb answer is not json: {message}"),
            Self::InvalidId(id) => write!(f, "`{id}` is not an openligadb provider id"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the OpenLigaDB wait ends, when OpenLigaDB asked to slow down.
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

/// The league shortcut segment of an OpenLigaDB URL below `base_url`.
fn route_of<'a>(base_url: &str, url: &'a str) -> &'a str {
    let rest = url.strip_prefix(base_url).unwrap_or(url).trim_start_matches('/');
    rest.split('/').nth(1).unwrap_or(rest)
}

/// Requests to the OpenLigaDB REST API below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_OPENLIGADB_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_OPENLIGADB_BASE_URL } else { base };
        Self { base_url: resolved.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// Every match of `shortcut` for `season` (start year, e.g. `2026` for 2026/27).
    pub fn season(&self, shortcut: &str, season: i32) -> Result<Value, Error> {
        let shortcut = path_id(shortcut)?;
        self.get_json_for(shortcut, &format!("{}/getmatchdata/{shortcut}/{season}", self.base_url))
    }

    /// Every available team of `shortcut` for `season`.
    pub fn teams(&self, shortcut: &str, season: i32) -> Result<Value, Error> {
        let shortcut = path_id(shortcut)?;
        self.get_json_for(shortcut, &format!("{}/getavailableteams/{shortcut}/{season}", self.base_url))
    }

    /// `GET url`, parsed as JSON, using the shared retry and backoff policy
    /// under [`Gate::OPENLIGADB`].
    pub fn get_json(&self, url: &str) -> Result<Value, Error> {
        let route = route_of(&self.base_url, url);
        self.get_json_for(route, url)
    }

    fn get_json_for(&self, route: &str, url: &str) -> Result<Value, Error> {
        Ok(providers::http_get_json(Gate::OPENLIGADB, url, route, None)?)
    }
}

fn path_id(id: &str) -> Result<&str, Error> { providers::validate_path_id(id).map_err(Error::InvalidId) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS},
        HTTP_MAX_ATTEMPTS as MAX_ATTEMPTS, MAX_ID_BYTES,
    };
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18981";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/api/ ").base_url(), "https://example.test/api");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_OPENLIGADB_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_OPENLIGADB_BASE_URL);
    }

    #[test]
    fn invalid_shortcut_is_refused_before_any_request() {
        let client = client_at(NOW);
        let long = "a".repeat(MAX_ID_BYTES + 1);
        for shortcut in ["", "   ", "bl3/../x", "bl3:1", "a b", "bl3?x=1", long.as_str()] {
            assert_eq!(client.season(shortcut, 2026), Err(Error::InvalidId(shortcut.trim().to_string())));
            assert_eq!(client.teams(shortcut, 2026), Err(Error::InvalidId(shortcut.trim().to_string())));
        }
        assert!(mock::http_requests().is_empty());

        let url = format!("{BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &url, 200, "[]");
        assert_eq!(client.season(" bl3 ", 2026), Ok(serde_json::json!([])));
        assert_eq!(mock::http_requests()[0].url(), url);
    }

    #[test]
    fn rate_limit_starts_openligadb_wait_and_leaves_espn_untouched() {
        let client = client_at(NOW);
        let season_url = format!("{BASE}/getmatchdata/bl3/2026");
        let teams_url = format!("{BASE}/getavailableteams/bl3/2026");
        mock::http_respond(http::Method::Get, &season_url, 429, "");

        assert_eq!(client.season("bl3", 2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::OPENLIGADB.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None, "an openligadb 429 never touches espn:backoff");
        assert!(!mock::kv_snapshot().contains_key(Gate::ESPN.key()));
        assert!(mock::kv_snapshot().contains_key(Gate::OPENLIGADB.key()));

        // While the wait runs, no further request is sent.
        assert_eq!(client.teams("bl3", 2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        // Once the wait expires, a 2xx clears it.
        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &teams_url, 200, "[]");
        assert_eq!(client.teams("bl3", 2026), Ok(serde_json::json!([])));
        assert_eq!(Gate::OPENLIGADB.active(NOW + FIRST_WAIT_SECS), None);
    }

    #[test]
    fn retry_and_forbidden_streak_follow_the_shared_policy() {
        let client = client_at(NOW);
        let url = format!("{BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &url, 503, "");
        mock::http_respond(http::Method::Get, &url, 200, "[]");
        assert_eq!(client.season("bl3", 2026), Ok(serde_json::json!([])));
        assert_eq!(mock::http_requests().len(), 2);

        for _ in 0..MAX_ATTEMPTS {
            mock::http_respond(http::Method::Get, &url, 502, "");
        }
        assert_eq!(client.season("bl3", 2026), Err(Error::Status(502)));
        assert_eq!(mock::http_requests().len(), 5);

        // A 403 on OpenLigaDB starts the wait immediately and honors Retry-After.
        mock::http_respond_with(
            http::Method::Get,
            &format!("{BASE}/getmatchdata/l1/2026"),
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(client.season("l1", 2026), Err(Error::Backoff { until: NOW + MIN_WAIT_SECS }));
        assert_eq!(Gate::ESPN.active(NOW), None);
    }

    #[test]
    fn a_single_403_starts_openligadb_wait_at_once() {
        let client = client_at(NOW);
        let url = format!("{BASE}/getmatchdata/bl3/2026");
        mock::http_respond(http::Method::Get, &url, 403, "");

        assert_eq!(client.season("bl3", 2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::OPENLIGADB.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
    }
}
