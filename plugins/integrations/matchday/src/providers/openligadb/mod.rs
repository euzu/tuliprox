//! The OpenLigaDB provider: fetch season matches and team lists and parse them
//! into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, Team},
};
use chrono::{Datelike, NaiveDate};
pub use client::Client;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "openligadb";

/// Season start year for `date` (OpenLigaDB names seasons by start year, e.g.
/// `2026` for 2026/27: July through December belong to `year`, January through
/// June to `year - 1`).
#[must_use]
pub fn season_for_date(date: NaiveDate) -> i32 {
    if date.month() >= 7 {
        date.year()
    } else {
        date.year() - 1
    }
}

/// Why an OpenLigaDB provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not an OpenLigaDB league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no OpenLigaDB entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the OpenLigaDB wait ends, when OpenLigaDB asked to slow down.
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

/// The OpenLigaDB provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// Every match of `league` in `season`.
    pub fn season(&self, league: &str, season: i32, now_unix: i64) -> Result<Vec<Event>, Error> {
        let (code, shortcut, sport) = resolve_league(league)?;
        let payload = self.client.season(shortcut, season)?;
        Ok(parse::events(&payload, code, sport, now_unix))
    }

    /// Every team of `league` in `season`.
    pub fn teams(&self, league: &str, season: i32) -> Result<Vec<Team>, Error> {
        let (code, shortcut, sport) = resolve_league(league)?;
        let payload = self.client.teams(shortcut, season)?;
        Ok(parse::teams(&payload, code, sport))
    }
}

fn resolve_league(league: &str) -> Result<(&'static str, &'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    let shortcut = row.provider_league_id.trim();
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || shortcut.is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "soccer" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), shortcut, sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18981";
    const MATCHDATA_BL3: &str = include_str!("../../../tests/fixtures/openligadb_matchdata_bl3_2026.json");
    const TEAMS_BL3: &str = include_str!("../../../tests/fixtures/openligadb_teams_bl3_2026.json");

    #[test]
    fn season_rule_splits_at_july_first() {
        assert_eq!(season_for_date(NaiveDate::from_ymd_opt(2026, 6, 30).unwrap()), 2025);
        assert_eq!(season_for_date(NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()), 2026);
        assert_eq!(season_for_date(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()), 2026);
        assert_eq!(season_for_date(NaiveDate::from_ymd_opt(2027, 5, 22).unwrap()), 2026);
    }

    #[test]
    fn provider_fetches_season_and_teams_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.season("nfl", 2026, 0), Err(Error::UnknownLeague("nfl".to_string())));
        assert_eq!(provider.teams("nope", 2026), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(http::Method::Get, &format!("{BASE}/getmatchdata/bl3/2026"), 200, MATCHDATA_BL3);
        mock::http_respond(http::Method::Get, &format!("{BASE}/getavailableteams/bl3/2026"), 200, TEAMS_BL3);

        let events = provider.season("ger.3", 2026, 1_795_953_600).expect("season parses");
        assert_eq!(events.len(), 8);
        assert_eq!(events[0].league, "ger.3");

        let teams = provider.teams("GER.3", 2026).expect("teams parse");
        assert_eq!(teams.len(), 7);
        assert_eq!(teams[0].league, "ger.3");
    }
}
