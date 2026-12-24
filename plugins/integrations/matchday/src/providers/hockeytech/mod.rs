//! The HockeyTech provider: fetch season schedules and team lists and parse
//! them into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, Team},
    providers,
};
pub use client::Client;
use tuliprox_plugin_sdk::prelude::*;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "hockeytech";

/// Why a HockeyTech provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not a HockeyTech league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no hockeytech entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the HockeyTech wait ends, when HockeyTech asked to slow down.
    #[must_use]
    pub fn backoff_until(&self) -> Option<i64> {
        if let Self::Http(err) = self {
            err.backoff_until()
        } else {
            None
        }
    }
}

impl From<client::Error> for Error {
    fn from(err: client::Error) -> Self { Self::Http(err) }
}

impl From<Error> for String {
    fn from(err: Error) -> Self { err.to_string() }
}

/// The HockeyTech provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// The instant the active HockeyTech wait ends, when one is running. A
    /// failed optional view (`seasons`) still parses the schedule, so the
    /// caller reads the wait here for its report instead of an error.
    #[must_use]
    pub fn backoff_until(&self) -> Option<i64> { providers::backoff::Gate::HOCKEYTECH.active(clock::now_unix()) }

    /// Every game of the current season schedule of `league`. Season types
    /// come from the `seasons` view; when it cannot be read, games parse
    /// without one, so a metadata failure never drops the schedule.
    /// A wait it asks for holds back the next request only.
    pub fn season(&self, league: &str) -> Result<Vec<Event>, Error> {
        let (code, client_code, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.schedule(client_code)?, "/SiteKit/Schedule")
            .map_err(client::Error::from)?;
        let seasons = match self.client.seasons(client_code) {
            Ok(meta) => parse::seasons(&meta),
            Err(err) => {
                warn!("hockeytech seasons of `{code}` failed: {err}");
                std::collections::HashMap::new()
            }
        };
        Ok(parse::events(&payload, code, sport, client_code, &seasons))
    }

    /// Every team of the current season of `league`.
    pub fn teams(&self, league: &str) -> Result<Vec<Team>, Error> {
        let (code, client_code, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.teams(client_code)?, "/SiteKit/Teamsbyseason")
            .map_err(client::Error::from)?;
        Ok(parse::teams(&payload, code, sport, client_code))
    }
}

fn resolve_league(league: &str) -> Result<(&'static str, &'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    let client_code = row.provider_league_id.trim();
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || client_code.is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "hockey" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), client_code, sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    const BASE: &str = "http://127.0.0.1:18992";
    const SCHEDULE: &str = include_str!("../../../tests/fixtures/hockeytech_schedule.json");
    const TEAMS: &str = include_str!("../../../tests/fixtures/hockeytech_teams.json");
    const SEASONS: &str = include_str!("../../../tests/fixtures/hockeytech_seasons.json");

    fn url(view: &str) -> String {
        format!("{BASE}/?feed=modulekit&key=2c2b89ea7345cae8&view={view}&client_code=echl&fmt=json&lang=en")
    }

    #[test]
    fn provider_fetches_season_and_teams_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.season("ohl"), Err(Error::UnknownLeague("ohl".to_string())));
        assert_eq!(provider.teams("nope"), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(http::Method::Get, &url("schedule"), 200, SCHEDULE);
        mock::http_respond(http::Method::Get, &url("seasons"), 200, SEASONS);
        mock::http_respond(http::Method::Get, &url("teamsbyseason"), 200, TEAMS);

        let events = provider.season("echl").expect("season parses");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].league, "echl");
        assert_eq!(events[0].sport, "hockey");
        assert_eq!(events[1].season_type, Some(crate::model::SeasonType::Postseason));

        let teams = provider.teams("ECHL").expect("teams parse");
        assert_eq!(teams.len(), 2);
        assert_eq!(mock::http_requests().len(), 3);
    }

    #[test]
    fn a_failed_seasons_view_still_parses_the_schedule() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &url("schedule"), 200, SCHEDULE);
        mock::http_respond(http::Method::Get, &url("seasons"), 404, "");

        let events = provider.season("echl").expect("season parses without metadata");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].season_type, None);
    }

    #[test]
    fn a_wait_on_the_seasons_view_keeps_the_fetched_schedule() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &url("schedule"), 200, SCHEDULE);
        mock::http_respond(http::Method::Get, &url("seasons"), 429, "");
        assert_eq!(provider.season("echl").expect("the schedule is kept").len(), 3);
        assert_eq!(
            provider.backoff_until(),
            providers::backoff::Gate::HOCKEYTECH.active(clock::now_unix()),
            "the active wait stays readable for the task report"
        );
        assert!(provider.backoff_until().is_some());
    }

    #[test]
    fn an_answer_without_its_list_is_an_error() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &url("schedule"), 200, r#"{"SiteKit":{}}"#);
        assert!(provider.season("echl").is_err());
    }
}
