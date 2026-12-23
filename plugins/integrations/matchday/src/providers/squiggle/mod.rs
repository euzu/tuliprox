//! The Squiggle provider: fetch season games and team lists and parse them
//! into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, Team},
    providers,
};
use chrono::{Datelike, NaiveDate};
pub use client::Client;
use tuliprox_plugin_sdk::prelude::*;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "squiggle";

/// Squiggle seasons follow the calendar year (`2026` for the 2026 season).
#[must_use]
pub fn season_for_date(date: NaiveDate) -> i32 { date.year() }

/// Why a Squiggle provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not a Squiggle league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no squiggle entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the Squiggle wait ends, when Squiggle asked to slow down.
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

/// The Squiggle provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// The instant the active Squiggle wait ends, when one is running. A
    /// failed optional teams request still parses the games, so the caller
    /// reads the wait here for its report instead of an error.
    #[must_use]
    pub fn backoff_until(&self) -> Option<i64> { providers::backoff::Gate::SQUIGGLE.active(clock::now_unix()) }

    /// Every game of `league` in `year`. Team details come from the teams
    /// endpoint; when it cannot be read, games parse from their own names. A
    /// wait it asks for holds back the next request, not the games at hand.
    pub fn season(&self, league: &str, year: i32) -> Result<Vec<Event>, Error> {
        let (code, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.games(year)?, "/games").map_err(client::Error::from)?;
        let teams_by_id = match self.client.teams() {
            Ok(teams_payload) => parse::teams_by_id(&teams_payload, code, sport),
            Err(err) => {
                warn!("squiggle teams of `{code}` failed: {err}");
                std::collections::HashMap::new()
            }
        };
        Ok(parse::events(&payload, code, sport, &teams_by_id))
    }

    /// Every team of `league`.
    pub fn teams(&self, league: &str) -> Result<Vec<Team>, Error> {
        let (code, sport) = resolve_league(league)?;
        let payload = providers::with_list(self.client.teams()?, "/teams").map_err(client::Error::from)?;
        Ok(parse::teams(&payload, code, sport))
    }
}

fn resolve_league(league: &str) -> Result<(&'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || row.provider_league_id.trim().is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "australian-football" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    const BASE: &str = "http://127.0.0.1:18994";
    const GAMES: &str = include_str!("../../../tests/fixtures/squiggle_games.json");
    const TEAMS: &str = include_str!("../../../tests/fixtures/squiggle_teams.json");

    #[test]
    fn provider_fetches_season_and_teams_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.season("nfl", 2026), Err(Error::UnknownLeague("nfl".to_string())));
        assert_eq!(provider.teams("nope"), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(http::Method::Get, &format!("{BASE}?q=games&year=2026"), 200, GAMES);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=teams"), 200, TEAMS);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=teams"), 200, TEAMS);

        let events = provider.season("afl", 2026).expect("season parses");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].league, "afl");
        assert_eq!(events[0].sport, "australian-football");

        let teams = provider.teams("AFL").expect("teams parse");
        assert_eq!(teams.len(), 3);
        assert_eq!(mock::http_requests().len(), 3);
    }

    #[test]
    fn a_failed_teams_view_still_parses_the_season() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=games&year=2026"), 200, GAMES);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=teams"), 404, "");

        let events = provider.season("afl", 2026).expect("season parses without teams");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].home.name, "Sydney");
        assert_eq!(events[0].home.logo_url, None);
    }

    #[test]
    fn a_wait_on_the_teams_view_keeps_the_fetched_games() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=games&year=2026"), 200, GAMES);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=teams"), 429, "");

        assert_eq!(provider.season("afl", 2026).expect("the games are kept").len(), 3);
        assert_eq!(
            provider.backoff_until(),
            providers::backoff::Gate::SQUIGGLE.active(clock::now_unix()),
            "the active wait stays readable for the task report"
        );
        assert!(provider.backoff_until().is_some());
        let again = provider.season("afl", 2026).expect_err("the wait holds back the next request");
        assert!(again.backoff_until().is_some());
    }

    #[test]
    fn an_answer_without_its_list_is_an_error() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=games&year=2026"), 200, "{}");
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=teams"), 200, r#"{"teams":{}}"#);
        assert!(provider.season("afl", 2026).is_err());
        assert!(provider.teams("afl").is_err());
        mock::http_respond(http::Method::Get, &format!("{BASE}?q=games&year=2026"), 200, r#"{"games":[]}"#);
        assert_eq!(provider.season("afl", 2026), Ok(Vec::new()));
    }
}
