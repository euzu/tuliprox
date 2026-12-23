//! The MLB Stats provider: fetch daily schedules, season ranges and team
//! lists and parse them into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, Team},
    providers,
};
use chrono::NaiveDate;
pub use client::Client;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "mlbstats";

/// Why an MLB Stats provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not an MLB Stats league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no mlbstats entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the MLB Stats wait ends, when MLB Stats asked to slow down.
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

/// The MLB Stats provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// Every game of `league` scheduled on `date`.
    pub fn day(&self, league: &str, date: NaiveDate) -> Result<Vec<Event>, Error> {
        let (code, sport_id, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.day(sport_id, date)?, "/dates").map_err(client::Error::from)?;
        Ok(parse::events(&payload, code, sport))
    }

    /// Games of one team between `start` and `end` inclusive.
    pub fn team_schedule(
        &self,
        league: &str,
        team_id: &str,
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Vec<Event>, Error> {
        let (code, sport_id, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.team_schedule(sport_id, team_id, start, end)?, "/dates")
            .map_err(client::Error::from)?;
        Ok(parse::events(&payload, code, sport))
    }

    /// Every team of `league`.
    pub fn teams(&self, league: &str) -> Result<Vec<Team>, Error> {
        let (code, sport_id, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.teams(sport_id)?, "/teams").map_err(client::Error::from)?;
        Ok(parse::teams(&payload, code, sport))
    }
}

fn resolve_league(league: &str) -> Result<(&'static str, &'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    let sport_id = row.provider_league_id.trim();
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || sport_id.is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "baseball" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), sport_id, sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18991";
    const SCHEDULE: &str = include_str!("../../../tests/fixtures/mlbstats_schedule.json");
    const TEAMS: &str = include_str!("../../../tests/fixtures/mlbstats_teams.json");

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    #[test]
    fn provider_fetches_day_range_and_teams_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.day("mlb", date(2026, 7, 4)), Err(Error::UnknownLeague("mlb".to_string())));
        assert_eq!(provider.teams("nope"), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/schedule?sportId=11&date=2026-07-04&hydrate=teams,venue"),
            200,
            SCHEDULE,
        );
        mock::http_respond(http::Method::Get, &format!("{BASE}/teams?sportId=11"), 200, TEAMS);
        mock::http_respond(
            http::Method::Get,
            &format!(
                "{BASE}/schedule?sportId=11&startDate=2026-07-04&endDate=2026-08-03&teamId=512&hydrate=teams,venue"
            ),
            200,
            SCHEDULE,
        );

        let events = provider.day("milb-aaa", date(2026, 7, 4)).expect("day parses");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].league, "milb-aaa");
        assert_eq!(events[0].sport, "baseball");

        let teams = provider.teams("MILB-AAA").expect("teams parse");
        assert_eq!(teams.len(), 2);

        let schedule =
            provider.team_schedule("milb-aaa", "512", date(2026, 7, 4), date(2026, 8, 3)).expect("range parses");
        assert_eq!(schedule.len(), 3);
    }
}
