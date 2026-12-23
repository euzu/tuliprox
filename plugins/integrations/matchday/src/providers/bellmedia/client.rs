//! The Bell Media HTTP client: URL building, widget parameters, answer cache.
//!
//! The API is undocumented and serves TSN's public score widget, so the client
//! stays conservative: the calendar and the competitor list are kept for a
//! day and one schedule grouping for half an hour, as the widget page does.

use crate::{
    providers::{self, backoff::Gate, HttpError},
    settings::DEFAULT_BELLMEDIA_BASE_URL,
};
use serde_json::Value;
use std::{cell::RefCell, collections::BTreeMap};
use tuliprox_plugin_sdk::prelude::clock;

/// The query every widget request carries.
const PARAMS: &str = "brand=tsn&lang=en";
/// How long a league calendar answer stays usable.
const CALENDAR_TTL_SECS: i64 = 24 * 3600;
/// How long a competitor list answer stays usable.
const TEAMS_TTL_SECS: i64 = 24 * 3600;
/// How long one schedule grouping answer stays usable.
const SCHEDULE_TTL_SECS: i64 = 30 * 60;

/// Why a Bell Media request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// Bell Media asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// A sport, league or grouping that is not a provider id.
    InvalidId(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "bellmedia request failed: {message}"),
            Self::Status(status) => write!(f, "bellmedia answered http {status}"),
            Self::Backoff { until } => write!(f, "bellmedia asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "bellmedia answer is not json: {message}"),
            Self::InvalidId(id) => write!(f, "`{id}` is not a bellmedia provider id"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the Bell Media wait ends, when Bell Media asked to slow down.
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

/// Requests to the Bell Media widget API below one base URL. Answers are
/// cached in memory until their TTL ends; the cache lives as long as the
/// client, which one refresh run shares.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
    cache: RefCell<BTreeMap<String, (i64, Value)>>,
}

impl Client {
    /// A client for `base_url`, trimming whitespace and trailing slashes and
    /// falling back to [`DEFAULT_BELLMEDIA_BASE_URL`] when blank.
    #[must_use]
    pub fn new(base_url: &str) -> Self {
        let base = base_url.trim().trim_end_matches('/');
        let resolved = if base.is_empty() { DEFAULT_BELLMEDIA_BASE_URL } else { base };
        Self { base_url: resolved.to_string(), cache: RefCell::new(BTreeMap::new()) }
    }

    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// Every competitor of `{sport}/{league}` (`competitor/{sport}/{league}`).
    pub fn competitors(&self, sport: &str, league: &str) -> Result<Value, Error> {
        let (sport, league) = self.checked(sport, league)?;
        let key = format!("competitors:{sport}:{league}");
        if let Some(hit) = self.recall(&key) {
            return Ok(hit);
        }
        let url = format!("{}/competitor/{sport}/{league}?{PARAMS}", self.base_url);
        let value = self.get_json_for(league, &url)?;
        self.remember(key, TEAMS_TTL_SECS, &value);
        Ok(value)
    }

    /// The season calendar of `{sport}/{league}`.
    pub fn calendar(&self, sport: &str, league: &str) -> Result<Value, Error> {
        let (sport, league) = self.checked(sport, league)?;
        let key = format!("calendar:{sport}:{league}");
        if let Some(hit) = self.recall(&key) {
            return Ok(hit);
        }
        let path = format!("leagueCalendar/sports/{sport}/leagues/{league}");
        let url = format!("{}/{path}?{PARAMS}", self.base_url);
        let value = self.get_json_for(league, &url)?;
        self.remember(key, CALENDAR_TTL_SECS, &value);
        Ok(value)
    }

    /// One schedule grouping of `{sport}/{league}` (`schedule/sports/...`).
    pub fn schedule_group(
        &self,
        sport: &str,
        league: &str,
        grouping: &str,
        season: Option<i64>,
    ) -> Result<Value, Error> {
        let (sport, league) = self.checked(sport, league)?;
        let grouping = providers::validate_path_id(grouping).map_err(|id| Error::InvalidId(id.to_string()))?;
        let key = format!(
            "schedule:{sport}:{league}:{grouping}:{}",
            season.map_or("".to_string(), |value| value.to_string())
        );
        if let Some(hit) = self.recall(&key) {
            return Ok(hit);
        }
        let mut url = format!(
            "{}/schedule/sports/{sport}/leagues/{league}?{PARAMS}&grouping={grouping}&nbDaysOrWeeksToShow=1",
            self.base_url
        );
        if let Some(season) = season {
            url.push_str(&format!("&season={season}"));
        }
        let value = self.get_json_for(league, &url)?;
        self.remember(key, SCHEDULE_TTL_SECS, &value);
        Ok(value)
    }

    fn checked<'a>(&self, sport: &'a str, league: &'a str) -> Result<(&'a str, &'a str), Error> {
        let sport = providers::validate_path_id(sport).map_err(|id| Error::InvalidId(id.to_string()))?;
        let league = providers::validate_path_id(league).map_err(|id| Error::InvalidId(id.to_string()))?;
        Ok((sport, league))
    }

    fn get_json_for(&self, route: &str, url: &str) -> Result<Value, Error> {
        Ok(providers::http_get_json(Gate::BELLMEDIA, url, route, None)?)
    }

    fn recall(&self, key: &str) -> Option<Value> {
        let now = clock::now_unix();
        self.cache.borrow().get(key).and_then(|(until, value)| (*until > now).then(|| value.clone()))
    }

    fn remember(&self, key: String, ttl_secs: i64, value: &Value) {
        let until = clock::now_unix().saturating_add(ttl_secs);
        self.cache.borrow_mut().insert(key, (until, value.clone()));
    }
}

/// The widget artwork URL of one competitor, from its SEO identifier.
#[must_use]
pub fn logo_url(provider_league_id: &str, seo_identifier: &str) -> String {
    format!("https://widgets.sports.bellmedia.ca/img/{provider_league_id}/{seo_identifier}.webp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::backoff::{FIRST_WAIT_SECS, MIN_WAIT_SECS};
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18995";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    fn calendar_url() -> String { format!("{BASE}/leagueCalendar/sports/football/leagues/cfl?{PARAMS}") }

    #[test]
    fn base_url_is_trimmed_and_blank_falls_back_to_default() {
        assert_eq!(Client::new(" https://example.test/v2/ ").base_url(), "https://example.test/v2");
        assert_eq!(Client::new("   ").base_url(), DEFAULT_BELLMEDIA_BASE_URL);
        assert_eq!(Client::new("///").base_url(), DEFAULT_BELLMEDIA_BASE_URL);
    }

    #[test]
    fn invalid_ids_are_refused_before_any_request() {
        let client = client_at(NOW);
        assert_eq!(client.calendar("foot ball", "cfl"), Err(Error::InvalidId("foot ball".to_string())));
        assert_eq!(client.competitors("football", "../cfl"), Err(Error::InvalidId("../cfl".to_string())));
        assert_eq!(
            client.schedule_group("football", "cfl", "2026/09/13", None),
            Err(Error::InvalidId("2026/09/13".to_string()))
        );
        assert!(mock::http_requests().is_empty());
    }

    #[test]
    fn widget_paths_carry_the_brand_parameters() {
        let client = client_at(NOW);
        let competitors_url = format!("{BASE}/competitor/football/cfl?{PARAMS}");
        let schedule_url = format!(
            "{BASE}/schedule/sports/football/leagues/cfl?{PARAMS}&grouping=11&nbDaysOrWeeksToShow=1&season=2026"
        );
        mock::http_respond(http::Method::Get, &competitors_url, 200, "[]");
        mock::http_respond(http::Method::Get, &schedule_url, 200, "{}");
        assert_eq!(client.competitors("football", "cfl"), Ok(serde_json::json!([])));
        assert_eq!(client.schedule_group("football", "cfl", "11", Some(2026)), Ok(serde_json::json!({})));
        let requests = mock::http_requests();
        assert_eq!(requests[0].url(), competitors_url);
        assert_eq!(requests[1].url(), schedule_url);
    }

    #[test]
    fn calendar_answers_are_kept_for_a_day() {
        let client = client_at(NOW);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, "{\"season\":2026}");
        assert_eq!(client.calendar("football", "cfl"), Ok(serde_json::json!({"season": 2026})));
        assert_eq!(client.calendar("football", "cfl"), Ok(serde_json::json!({"season": 2026})));
        assert_eq!(mock::http_requests().len(), 1, "the second read is the cached answer");

        mock::advance(CALENDAR_TTL_SECS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, "{\"season\":2027}");
        assert_eq!(client.calendar("football", "cfl"), Ok(serde_json::json!({"season": 2027})));
        assert_eq!(mock::http_requests().len(), 2, "an expired cache entry is fetched again");
    }

    #[test]
    fn rate_limit_and_single_403_start_bellmedia_wait_independently() {
        let client = client_at(NOW);
        mock::http_respond(http::Method::Get, &calendar_url(), 429, "");

        assert_eq!(client.calendar("football", "cfl"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(Gate::BELLMEDIA.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(Gate::ESPN.active(NOW), None);
        assert_eq!(Gate::SQUIGGLE.active(NOW), None);
        assert!(mock::kv_snapshot().contains_key(Gate::BELLMEDIA.key()));

        assert_eq!(client.calendar("football", "cfl"), Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }));
        assert_eq!(mock::http_requests().len(), 1);

        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, "{}");
        assert_eq!(client.calendar("football", "cfl"), Ok(serde_json::json!({})));
        assert_eq!(Gate::BELLMEDIA.active(NOW + FIRST_WAIT_SECS), None);

        // The cached CFL answer still covers that read; a new league asks again.
        let url = format!("{BASE}/leagueCalendar/sports/hockey/leagues/ohl?{PARAMS}");
        mock::http_respond_with(
            http::Method::Get,
            &url,
            http::Response::new(403, vec![("retry-after".to_string(), "10".to_string())], Vec::new()),
        );
        assert_eq!(
            client.calendar("hockey", "ohl"),
            Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS + MIN_WAIT_SECS })
        );
        assert_eq!(Gate::ESPN.active(NOW), None);
    }
}
