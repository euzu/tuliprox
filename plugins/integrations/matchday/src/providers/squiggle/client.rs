//! The Squiggle HTTP client: URL building, descriptive user agent, backoff.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_SQUIGGLE_BASE_URL,
};
use serde_json::Value;

/// Squiggle asks every client for a descriptive user agent; this plugin
/// names itself and its home.
const USER_AGENT: &str = "Matchday (https://github.com/euzu/tuliprox/tree/develop/plugins/integrations/matchday)";
/// The API domain that hosts the team logo files `teams` names.
const LOGO_DOMAIN: &str = "https://squiggle.com.au";
/// Where bare logo filenames live below [`LOGO_DOMAIN`].
const LOGO_FALLBACK_PATH: &str = "/wp-content/themes/squiggle/assets/images/";

/// Why a Squiggle request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// Squiggle asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A year outside the accepted season range.
    InvalidYear(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "squiggle request failed: {message}"),
            Self::Status(status) => write!(f, "squiggle answered http {status}"),
            Self::Backoff { until } => write!(f, "squiggle asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "squiggle answer is not json: {message}"),
            Self::InvalidYear(year) => write!(f, "`{year}` is not a squiggle season year"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the Squiggle wait ends, when Squiggle asked to slow down.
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

/// Requests to the Squiggle API below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_SQUIGGLE_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_SQUIGGLE_BASE_URL } else { base };
        Self { base_url: resolved.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// Every game of `year` (`?q=games&year=`).
    pub fn games(&self, year: i32) -> Result<Value, Error> {
        let year = valid_year(year)?;
        self.get_json_for("games", &format!("{}?q=games&year={year}", self.base_url))
    }

    /// Every team (`?q=teams`).
    pub fn teams(&self) -> Result<Value, Error> { self.get_json_for("teams", &format!("{}?q=teams", self.base_url)) }

    fn get_json_for(&self, route: &str, url: &str) -> Result<Value, Error> {
        Ok(providers::http_get_json(Gate::SQUIGGLE, url, route, Some(USER_AGENT))?)
    }
}

fn valid_year(year: i32) -> Result<i32, Error> {
    if (1900..=2200).contains(&year) {
        Ok(year)
    } else {
        Err(Error::InvalidYear(year.to_string()))
    }
}

/// The full logo URL of a `logo` field: absolute URLs pass through, root
/// paths join the Squiggle domain, bare filenames join the image folder.
#[must_use]
pub fn logo_url(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    if path.starts_with("http") {
        path.to_string()
    } else if let Some(rest) = path.strip_prefix('/') {
        format!("{LOGO_DOMAIN}/{rest}")
    } else {
        format!("{LOGO_DOMAIN}{LOGO_FALLBACK_PATH}{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS};
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18994";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/ ").base_url(), "https://example.test");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_SQUIGGLE_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_SQUIGGLE_BASE_URL);
    }

    #[test]
    fn invalid_year_is_refused_before_any_request() {
        let client = client_at(NOW);
        for year in [0, 1899, 2201, -5] {
            assert_eq!(client.games(year), Err(Error::InvalidYear(year.to_string())));
        }
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn requests_carry_the_descriptive_user_agent() {
        let client = client_at(NOW);
        let games_url = format!("{BASE}?q=games&year=2026");
        mock::http_respond(http::Method::Get, &games_url, 200, "{}");
        assert_eq!(client.games(2026), Ok(serde_json::json!({})));
        let requests = mock::http_requests();
        assert_eq!(requests[0].url(), games_url);
        assert!(requests[0].headers().contains(&("user-agent".to_string(), USER_AGENT.to_string())));
    }

    #[test]
    fn logo_paths_join_the_squiggle_domain() {
        assert_eq!(logo_url(""), "");
        assert_eq!(logo_url(" https://example.test/x.png "), "https://example.test/x.png");
        assert_eq!(
            logo_url("/wp-content/themes/squiggle/assets/images/Adelaide.png"),
            "https://squiggle.com.au/wp-content/themes/squiggle/assets/images/Adelaide.png"
        );
        assert_eq!(
            logo_url("Adelaide.png"),
            "https://squiggle.com.au/wp-content/themes/squiggle/assets/images/Adelaide.png"
        );
    }

    #[test]
    fn rate_limit_and_single_403_start_squiggle_wait_independently() {
        let client = client_at(NOW);
        let games_url = format!("{BASE}?q=games&year=2026");
        let teams_url = format!("{BASE}?q=teams");
        mock::http_respond(http::Method::Get, &games_url, 429, "");

        assert_eq!(client.games(2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::SQUIGGLE.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::NASCAR.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::SQUIGGLE.key()));

        assert_eq!(client.teams(), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &teams_url, 200, "{}");
        assert_eq!(client.teams(), Ok(serde_json::json!({})));
        assert_eq!(Gate::SQUIGGLE.active(NOW + FIRST_WAIT_SECS), None);

        mock::http_respond_with(
            http::Method::Get,
            &games_url,
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(client.games(2026), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS + MIN_WAIT_SECS }));
        assert_eq!(Gate::ESPN.active(NOW), None);
    }
}
