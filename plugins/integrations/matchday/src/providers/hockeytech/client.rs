//! The HockeyTech HTTP client: URL building, public site keys, backoff gate.
//!
//! The API keys below are the public keys the official league websites embed
//! in their own pages, so they are safe to keep in the source. They still ride
//! in the request URL, so log lines redact them.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_HOCKEYTECH_BASE_URL,
};
use serde_json::Value;

/// Public HockeyTech site keys by client code, as embedded in the official
/// league websites. These keys are public: every browser visiting a league
/// site sends the same value.
const API_KEYS: &[(&str, &str)] = &[
    ("chl", "f1aa699db3d81487"),
    ("ohl", "f1aa699db3d81487"),
    ("whl", "f1aa699db3d81487"),
    ("lhjmq", "f1aa699db3d81487"),
    ("ahl", "50c2cd9b5e18e390"),
    ("echl", "2c2b89ea7345cae8"),
    ("pwhl", "446521baf8c38984"),
    ("ushl", "e828f89b243dc43f"),
    ("ojhl", "77a0bd73d9d363d3"),
    ("bchl", "ca4e9e599d4dae55"),
    ("sjhl", "2fb5c2e84bf3e4a8"),
    ("ajhl", "cbe60a1d91c44ade"),
    ("mjhl", "f894c324fe5fd8f0"),
    ("mhl", "4a948e7faf5ee58d"),
    ("gojhl", "34b10d4d34d7b59a"),
];

/// Why a HockeyTech request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// HockeyTech asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A client code with no public site key in the table.
    UnknownClientCode(String),
    /// A client code that is not a provider id, so it cannot go in a query.
    InvalidId(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "hockeytech request failed: {message}"),
            Self::Status(status) => write!(f, "hockeytech answered http {status}"),
            Self::Backoff { until } => write!(f, "hockeytech asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "hockeytech answer is not json: {message}"),
            Self::UnknownClientCode(code) => write!(f, "no public hockeytech site key for client code `{code}`"),
            Self::InvalidId(id) => write!(f, "`{id}` is not a hockeytech provider id"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the HockeyTech wait ends, when HockeyTech asked to slow down.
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

/// Requests to the HockeyTech feed below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_HOCKEYTECH_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_HOCKEYTECH_BASE_URL } else { base };
        Self { base_url: resolved.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// The full season schedule of `client_code` (`view=schedule`).
    pub fn schedule(&self, client_code: &str) -> Result<Value, Error> { self.view(client_code, "schedule") }

    /// The teams of the current season of `client_code` (`view=teamsbyseason`).
    pub fn teams(&self, client_code: &str) -> Result<Value, Error> { self.view(client_code, "teamsbyseason") }

    /// The season metadata of `client_code` (`view=seasons`).
    pub fn seasons(&self, client_code: &str) -> Result<Value, Error> { self.view(client_code, "seasons") }

    fn view(&self, client_code: &str, view: &str) -> Result<Value, Error> {
        let code = providers::validate_path_id(client_code).map_err(|id| Error::InvalidId(id.to_string()))?;
        let key = api_key_for(code).ok_or_else(|| Error::UnknownClientCode(code.to_string()))?;
        let path = format!("feed=modulekit&key={key}&view={view}&client_code={code}&fmt=json&lang=en");
        let url = format!("{}/?{path}", self.base_url);
        let log_url = format!("{}/?{}", self.base_url, path.replace(key, "***"));
        Ok(providers::http_get_json_redacted(Gate::HOCKEYTECH, &url, &log_url, Some(key), code, None)?)
    }
}

/// The public site key of `client_code`, when the table holds one.
#[must_use]
pub fn api_key_for(client_code: &str) -> Option<&'static str> {
    API_KEYS.iter().find(|(code, _)| *code == client_code.trim()).map(|(_, key)| *key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS},
        HTTP_MAX_ATTEMPTS as MAX_ATTEMPTS, MAX_ID_BYTES,
    };
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18992";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    fn url_for(code: &str, key: &str, view: &str) -> String {
        format!("{BASE}/?feed=modulekit&key={key}&view={view}&client_code={code}&fmt=json&lang=en")
    }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/feed/ ").base_url(), "https://example.test/feed");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_HOCKEYTECH_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_HOCKEYTECH_BASE_URL);
    }

    #[test]
    fn every_seeded_client_code_has_a_public_key() {
        for code in ["echl", "ushl", "ojhl", "bchl", "sjhl", "ajhl", "mjhl", "mhl", "gojhl"] {
            assert!(api_key_for(code).is_some(), "{code} has a public site key");
        }
        assert_eq!(api_key_for("ohl"), api_key_for("chl"));
        assert_eq!(api_key_for("nope"), None);
    }

    #[test]
    fn invalid_and_unknown_codes_are_refused_before_any_request() {
        let client = client_at(NOW);
        let long = "a".repeat(MAX_ID_BYTES + 1);
        for bad in ["", "   ", "echl/../x", "echl:1", "ec hl", "echl?x=1", long.as_str()] {
            assert_eq!(client.schedule(bad), Err(Error::InvalidId(bad.trim().to_string())));
        }
        assert_eq!(client.schedule("nosuchcode"), Err(Error::UnknownClientCode("nosuchcode".to_string())));
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn views_send_the_public_key_and_logs_redact_it() {
        let client = client_at(NOW);
        let key = "2c2b89ea7345cae8";
        let url = url_for("echl", key, "schedule");
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.schedule(" echl "), Ok(serde_json::json!({})));
        assert_eq!(mock::http_requests()[0].url(), url);

        // An unmocked URL fails with a transport error; the key stays out of it.
        let err = client.schedule("echl").expect_err("unmocked url fails");
        assert!(!err.to_string().contains(key), "transport error leaked key: {err}");
        let logs = mock::logs();
        assert!(logs.iter().all(|entry| !entry.message.contains(key)), "a log line leaked the key");
    }

    #[test]
    fn rate_limit_and_single_403_start_hockeytech_wait_independently() {
        let client = client_at(NOW);
        let key = "2c2b89ea7345cae8";
        let schedule_url = url_for("echl", key, "schedule");
        let teams_url = url_for("echl", key, "teamsbyseason");
        mock::http_respond(http::Method::Get, &schedule_url, 429, "");

        assert_eq!(client.schedule("echl"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::HOCKEYTECH.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::MLBSTATS.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::HOCKEYTECH.key()));

        assert_eq!(client.teams("echl"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &teams_url, 200, "{}");
        assert_eq!(client.teams("echl"), Ok(serde_json::json!({})));
        assert_eq!(Gate::HOCKEYTECH.active(NOW + FIRST_WAIT_SECS), None);

        mock::http_respond_with(
            http::Method::Get,
            &teams_url,
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(client.teams("echl"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS + MIN_WAIT_SECS }));

        mock::advance(MAX_WAIT_FOR_TEST);
        for _ in 0..MAX_ATTEMPTS {
            mock::http_respond(http::Method::Get, &schedule_url, 503, "");
        }
        assert_eq!(client.schedule("echl"), Err(Error::Status(503)));
    }

    const MAX_WAIT_FOR_TEST: i64 = 6 * 3600;
}
