//! The NASCAR HTTP client: URL building, shared backoff gate, raw JSON.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_NASCAR_BASE_URL,
};
use serde_json::Value;

/// Why a NASCAR request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// NASCAR asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A series id outside `1`, `2`, `3`.
    InvalidId(String),
    /// A year outside the accepted season range.
    InvalidYear(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "nascar request failed: {message}"),
            Self::Status(status) => write!(f, "nascar answered http {status}"),
            Self::Backoff { until } => write!(f, "nascar asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "nascar answer is not json: {message}"),
            Self::InvalidId(id) => write!(f, "`{id}` is not a nascar series id"),
            Self::InvalidYear(year) => write!(f, "`{year}` is not a nascar season year"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the NASCAR wait ends, when NASCAR asked to slow down.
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

/// The schedule file of one series below the season directory.
fn suffix(series: &str) -> Result<&'static str, Error> {
    match series.trim() {
        "1" => Ok("1/race_list_basic.json"),
        "2" | "3" => Ok("race_list_basic.json"),
        other => Err(Error::InvalidId(other.to_string())),
    }
}

/// Requests to the NASCAR schedule feed below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_NASCAR_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_NASCAR_BASE_URL } else { base };
        Self { base_url: resolved.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// The season race list of `series` (`1`, `2` or `3`) in `year`.
    pub fn season(&self, series: &str, year: i32) -> Result<Value, Error> {
        let series = suffix(series)?;
        if !(1900..=2200).contains(&year) {
            return Err(Error::InvalidYear(year.to_string()));
        }
        let url = format!("{}/{year}/{series}", self.base_url);
        Ok(providers::http_get_json(Gate::NASCAR, &url, &url, None)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS};
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18993";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/cacher/ ").base_url(), "https://example.test/cacher");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_NASCAR_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_NASCAR_BASE_URL);
    }

    #[test]
    fn invalid_series_and_years_are_refused_before_any_request() {
        let client = client_at(NOW);
        for bad in ["", "  ", "0", "4", "cup", "1/../x", "1:2"] {
            assert_eq!(client.season(bad, 2026), Err(Error::InvalidId(bad.trim().to_string())));
        }
        for year in [0, 1899, 2201] {
            assert_eq!(client.season("1", year), Err(Error::InvalidYear(year.to_string())));
        }
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn cup_and_shared_series_use_their_documented_paths() {
        let client = client_at(NOW);
        let cup_url = format!("{BASE}/2026/1/race_list_basic.json");
        let shared_url = format!("{BASE}/2026/race_list_basic.json");
        mock::http_respond(http::Method::Get, &cup_url, 200, "[]");
        mock::http_respond(http::Method::Get, &shared_url, 200, "{}");
        mock::http_respond(http::Method::Get, &shared_url, 200, "{}");
        assert_eq!(client.season("1", 2026), Ok(serde_json::json!([])));
        assert_eq!(client.season("2", 2026), Ok(serde_json::json!({})));
        assert_eq!(client.season(" 3 ", 2026), Ok(serde_json::json!({})));
        assert_eq!(
            mock::http_requests().iter().map(|request| request.url()).collect::<Vec<_>>(),
            [cup_url, shared_url.clone(), shared_url]
        );
    }

    #[test]
    fn rate_limit_and_single_403_start_nascar_wait_independently() {
        let client = client_at(NOW);
        let cup_url = format!("{BASE}/2026/1/race_list_basic.json");
        let shared_url = format!("{BASE}/2026/race_list_basic.json");
        mock::http_respond(http::Method::Get, &cup_url, 429, "");

        assert_eq!(client.season("1", 2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::NASCAR.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::SQUIGGLE.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::NASCAR.key()));

        assert_eq!(client.season("2", 2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &shared_url, 200, "{}");
        assert_eq!(client.season("2", 2026), Ok(serde_json::json!({})));
        assert_eq!(Gate::NASCAR.active(NOW + FIRST_WAIT_SECS), None);

        mock::http_respond_with(
            http::Method::Get,
            &cup_url,
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(client.season("1", 2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS + MIN_WAIT_SECS }));
        assert_eq!(Gate::ESPN.active(NOW), None);
    }
}
