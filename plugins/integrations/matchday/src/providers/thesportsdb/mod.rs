//! The TheSportsDB provider: fetch daily league schedules and team lists and
//! parse them into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, League, Team},
};
use chrono::NaiveDate;
use chrono_tz::Tz;
pub use client::Client;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "thesportsdb";

/// Why a TheSportsDB provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not a TheSportsDB league in the built-in league table.
    UnknownLeague(String),
    /// The league row carries no `provider_league_name` for `search_all_teams.php`.
    MissingLeagueName(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no TheSportsDB entry in the built-in league table")
            }
            Self::MissingLeagueName(code) => {
                write!(f, "league `{code}` has no provider_league_name in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the TheSportsDB wait ends, when TheSportsDB asked to slow down.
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

/// The TheSportsDB provider for one base URL and API key.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str, api_key: &str) -> Self { Self { client: Client::new(base_url, api_key) } }

    /// Every event of `league` scheduled on `date`.
    pub fn day(&self, league: &str, date: NaiveDate, tz: &Tz) -> Result<Vec<Event>, Error> {
        Ok(self.day_with_meta(league, date, tz)?.into_iter().map(|item| item.event).collect())
    }

    /// Every event of `league` in `season` and `round`.
    pub fn round(&self, league: &str, season: &str, round: &str, tz: &Tz) -> Result<Vec<Event>, Error> {
        Ok(self.round_with_meta(league, season, round, tz)?.into_iter().map(|item| item.event).collect())
    }

    pub(crate) fn day_with_meta(
        &self,
        league: &str,
        date: NaiveDate,
        tz: &Tz,
    ) -> Result<Vec<parse::ParsedEvent>, Error> {
        let (code, league_id, _, sport) = resolve_league_in(leagues::all(), league)?;
        let payload = self.client.day(league_id, date)?;
        Ok(parse::events_with_meta(&payload, code, sport, tz))
    }

    pub(crate) fn round_with_meta(
        &self,
        league: &str,
        season: &str,
        round: &str,
        tz: &Tz,
    ) -> Result<Vec<parse::ParsedEvent>, Error> {
        let (code, league_id, _, sport) = resolve_league_in(leagues::all(), league)?;
        let payload = self.client.round(league_id, season, round)?;
        Ok(parse::events_with_meta(&payload, code, sport, tz))
    }

    /// The `search_all_teams.php` team list of `league`.
    pub fn teams(&self, league: &str) -> Result<Vec<Team>, Error> {
        let (code, _, league_name, sport) = resolve_league_in(leagues::all(), league)?;
        let Some(league_name) = league_name else {
            return Err(Error::MissingLeagueName(code.to_string()));
        };
        let payload = self.client.teams(league_name)?;
        Ok(parse::teams(&payload, code, sport))
    }
}

fn resolve_league_in<'a>(
    table: &'a [League],
    league: &str,
) -> Result<(&'a str, &'a str, Option<&'a str>, &'a str), Error> {
    let trimmed = league.trim();
    let Some(row) = table.iter().find(|entry| entry.league_code.eq_ignore_ascii_case(trimmed)) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    let league_id = row.provider_league_id.trim();
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || league_id.is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let league_name = row.provider_league_name.as_deref().map(str::trim).filter(|name| !name.is_empty());
    let sport = if row.sport.trim().is_empty() { "rugby" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), league_id, league_name, sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::UTC;
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18983";
    const EVENTS_4415: &str = include_str!("../../../tests/fixtures/thesportsdb_eventsday_4415_2026_07_04.json");
    const TEAMS_4589: &str = include_str!("../../../tests/fixtures/thesportsdb_teams_rfl_championship.json");

    #[test]
    fn provider_fetches_day_and_teams_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE, "123");
        let jul4 = NaiveDate::from_ymd_opt(2026, 7, 4).expect("valid date");
        assert_eq!(provider.day("nfl", jul4, &UTC), Err(Error::UnknownLeague("nfl".to_string())));
        assert_eq!(provider.teams("nope"), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/123/eventsday.php?d=2026-07-04&l=4415"),
            200,
            EVENTS_4415,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/123/search_all_teams.php?l=English%20RFL%20Championship"),
            200,
            TEAMS_4589,
        );

        let events = provider.day("super-league", jul4, &UTC).expect("day parses");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].league, "super-league");
        assert_eq!(events[0].sport, "rugby");

        let teams = provider.teams("RFL-CHAMPIONSHIP").expect("teams parse");
        assert_eq!(teams.len(), 10);
        assert_eq!(teams[0].league, "rfl-championship");
        assert_eq!(teams[0].sport, "rugby");

        assert_eq!(provider.round("nfl", "2026", "17", &UTC), Err(Error::UnknownLeague("nfl".to_string())));
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/123/eventsround.php?id=4415&r=17&s=2026"),
            200,
            include_str!("../../../tests/fixtures/thesportsdb_eventsround_4415_2026_17.json"),
        );
        let round_events = provider.round("super-league", "2026", "17", &UTC).expect("round parses");
        assert_eq!(round_events.len(), 7);
        assert_eq!(round_events[3].id, "tsdb-2395956");
    }
}
