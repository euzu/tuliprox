//! The Jolpica-F1 HTTP client: URL building, shared backoff gate, and raw JSON.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_JOLPICA_BASE_URL,
};
use serde_json::Value;

/// Why a Jolpica-F1 request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// Jolpica-F1 asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "jolpica request failed: {message}"),
            Self::Status(status) => write!(f, "jolpica answered http {status}"),
            Self::Backoff { until } => write!(f, "jolpica asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "jolpica answer is not json: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the Jolpica-F1 wait ends, when Jolpica asked to slow down.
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

/// The route segment of a Jolpica-F1 URL below `base_url`.
fn route_of<'a>(base_url: &str, url: &'a str) -> &'a str {
    url.strip_prefix(base_url).unwrap_or(url).trim_start_matches('/')
}

/// Requests to the Jolpica-F1 Ergast-compatible API below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_JOLPICA_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_JOLPICA_BASE_URL } else { base };
        Self { base_url: resolved.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// Every race weekend of `season`.
    pub fn races(&self, season: i32) -> Result<Value, Error> {
        self.get_json(&format!("{}/{season}/races.json", self.base_url))
    }

    /// Qualifying classification for `season` round `round`.
    pub fn qualifying(&self, season: i32, round: u32) -> Result<Value, Error> {
        self.get_json(&format!("{}/{season}/{round}/qualifying.json", self.base_url))
    }

    /// Grand Prix results for `season` round `round`.
    pub fn results(&self, season: i32, round: u32) -> Result<Value, Error> {
        self.get_json(&format!("{}/{season}/{round}/results.json", self.base_url))
    }

    /// Sprint race results for `season` round `round`.
    pub fn sprint(&self, season: i32, round: u32) -> Result<Value, Error> {
        self.get_json(&format!("{}/{season}/{round}/sprint.json", self.base_url))
    }

    /// Current driver standings (driver + constructor roster) for `season`.
    pub fn driver_standings(&self, season: i32) -> Result<Value, Error> {
        self.get_json(&format!("{}/{season}/driverstandings.json", self.base_url))
    }

    /// `GET url`, parsed as JSON, using the shared retry and backoff policy
    /// under [`Gate::JOLPICA`].
    pub fn get_json(&self, url: &str) -> Result<Value, Error> {
        let route = route_of(&self.base_url, url);
        providers::http_get_json(Gate::JOLPICA, url, route, None).map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS},
        HTTP_MAX_ATTEMPTS as MAX_ATTEMPTS,
    };
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18982";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/f1/ ").base_url(), "https://example.test/f1");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_JOLPICA_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_JOLPICA_BASE_URL);
    }

    #[test]
    fn rate_limit_starts_jolpica_wait_and_leaves_espn_and_openligadb_untouched() {
        let client = client_at(NOW);
        let races_url = format!("{BASE}/2026/races.json");
        let standings_url = format!("{BASE}/2026/driverstandings.json");
        mock::http_respond(http::Method::Get, &races_url, 429, "");

        assert_eq!(client.races(2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::JOLPICA.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::OPENLIGADB.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::JOLPICA.key()));

        // While the wait runs, no further request is sent.
        assert_eq!(client.driver_standings(2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        // Once the wait expires, a 2xx clears it.
        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &standings_url, 200, "{}");
        assert_eq!(client.driver_standings(2026), Ok(serde_json::json!({})));
        assert_eq!(Gate::JOLPICA.active(NOW + FIRST_WAIT_SECS), None);
    }

    #[test]
    fn retry_and_single_403_follow_the_shared_policy() {
        let client = client_at(NOW);
        let url = format!("{BASE}/2026/races.json");
        mock::http_respond(http::Method::Get, &url, 503, "");
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.races(2026), Ok(serde_json::json!({})));
        assert_eq!(mock::http_requests().len(), 2);

        for _ in 0..MAX_ATTEMPTS {
            mock::http_respond(http::Method::Get, &url, 502, "");
        }
        assert_eq!(client.races(2026), Err(Error::Status(502)));
        assert_eq!(mock::http_requests().len(), 5);

        mock::http_respond_with(
            http::Method::Get,
            &format!("{BASE}/2026/1/results.json"),
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(client.results(2026, 1), Err(Error::Backoff { until: NOW + MIN_WAIT_SECS }));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::OPENLIGADB.active(NOW), None);
    }
}
