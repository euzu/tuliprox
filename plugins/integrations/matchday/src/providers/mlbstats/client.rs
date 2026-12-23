//! The MLB Stats API HTTP client: URL building, shared backoff gate, raw JSON.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_MLBSTATS_BASE_URL,
};
use chrono::NaiveDate;
use serde_json::Value;

/// Why an MLB Stats API request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// MLB Stats asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A sport or team id that is not numeric, so it cannot go in a query.
    InvalidId(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "mlbstats request failed: {message}"),
            Self::Status(status) => write!(f, "mlbstats answered http {status}"),
            Self::Backoff { until } => write!(f, "mlbstats asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "mlbstats answer is not json: {message}"),
            Self::InvalidId(id) => write!(f, "`{id}` is not an mlbstats provider id"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the MLB Stats wait ends, when MLB Stats asked to slow down.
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

/// Requests to the MLB Stats API below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_MLBSTATS_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_MLBSTATS_BASE_URL } else { base };
        Self { base_url: resolved.to_string() }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// Every game of `sport_id` on `date` (`schedule?sportId=&date=&hydrate=`).
    pub fn day(&self, sport_id: &str, date: NaiveDate) -> Result<Value, Error> {
        let sport_id = digits_only(sport_id)?;
        let url = format!(
            "{}/schedule?sportId={sport_id}&date={}&hydrate=teams,venue",
            self.base_url,
            date.format("%Y-%m-%d")
        );
        self.get_json_for(sport_id, &url)
    }

    /// Games of one team between `start` and `end` inclusive.
    pub fn team_schedule(
        &self,
        sport_id: &str,
        team_id: &str,
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Value, Error> {
        let sport_id = digits_only(sport_id)?;
        let team_id = digits_only(team_id)?;
        let url = format!(
            "{}/schedule?sportId={sport_id}&startDate={}&endDate={}&teamId={team_id}&hydrate=teams,venue",
            self.base_url,
            start.format("%Y-%m-%d"),
            end.format("%Y-%m-%d"),
        );
        self.get_json_for(sport_id, &url)
    }

    /// Every team of `sport_id` (`teams?sportId=`).
    pub fn teams(&self, sport_id: &str) -> Result<Value, Error> {
        let sport_id = digits_only(sport_id)?;
        self.get_json_for(sport_id, &format!("{}/teams?sportId={sport_id}", self.base_url))
    }

    fn get_json_for(&self, route: &str, url: &str) -> Result<Value, Error> {
        Ok(providers::http_get_json(Gate::MLBSTATS, url, route, None)?)
    }
}

fn digits_only(value: &str) -> Result<&str, Error> {
    let trimmed = value.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= providers::MAX_ID_BYTES
        && trimmed.bytes().all(|byte| byte.is_ascii_digit());
    if valid {
        Ok(trimmed)
    } else {
        Err(Error::InvalidId(trimmed.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{
        backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS},
        HTTP_MAX_ATTEMPTS as MAX_ATTEMPTS, MAX_ID_BYTES,
    };
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18991";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/api/ ").base_url(), "https://example.test/api");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_MLBSTATS_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_MLBSTATS_BASE_URL);
    }

    #[test]
    fn invalid_ids_are_refused_before_any_request() {
        let client = client_at(NOW);
        let long = "1".repeat(MAX_ID_BYTES + 1);
        for bad in ["", "   ", "11/../x", "11:1", "1a", "11?x=1", long.as_str()] {
            assert_eq!(client.day(bad, date(2026, 7, 4)), Err(Error::InvalidId(bad.trim().to_string())));
            assert_eq!(client.teams(bad), Err(Error::InvalidId(bad.trim().to_string())));
        }
        assert_eq!(
            client.team_schedule("11", "bad team", date(2026, 7, 4), date(2026, 8, 3)),
            Err(Error::InvalidId("bad team".to_string()))
        );
        assert!(mock::http_requests().is_empty());

        let url = format!("{BASE}/schedule?sportId=11&date=2026-07-04&hydrate=teams,venue");
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.day(" 11 ", date(2026, 7, 4)), Ok(serde_json::json!({})));
        assert_eq!(mock::http_requests()[0].url(), url);
    }

    #[test]
    fn rate_limit_and_single_403_start_mlbstats_wait_independently() {
        let client = client_at(NOW);
        let day_url = format!("{BASE}/schedule?sportId=11&date=2026-07-04&hydrate=teams,venue");
        let teams_url = format!("{BASE}/teams?sportId=11");
        mock::http_respond(http::Method::Get, &day_url, 429, "");

        assert_eq!(client.day("11", date(2026, 7, 4)), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::MLBSTATS.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::HOCKEYTECH.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::MLBSTATS.key()));

        assert_eq!(client.teams("11"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &teams_url, 200, "{}");
        assert_eq!(client.teams("11"), Ok(serde_json::json!({})));
        assert_eq!(Gate::MLBSTATS.active(NOW + FIRST_WAIT_SECS), None);

        mock::http_respond_with(
            http::Method::Get,
            &day_url,
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(
            client.day("11", date(2026, 7, 4)),
            Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS + MIN_WAIT_SECS })
        );
        assert_eq!(Gate::ESPN.active(NOW), None);
    }

    #[test]
    fn retries_transient_answers_up_to_the_shared_limit() {
        let client = client_at(NOW);
        let url = format!("{BASE}/teams?sportId=11");
        mock::http_respond(http::Method::Get, &url, 503, "");
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.teams("11"), Ok(serde_json::json!({})));
        assert_eq!(mock::http_requests().len(), 2);

        for _ in 0..MAX_ATTEMPTS {
            mock::http_respond(http::Method::Get, &url, 502, "");
        }
        assert_eq!(client.teams("11"), Err(Error::Status(502)));
        assert_eq!(mock::http_requests().len(), 5);
    }
}
