//! The NASCAR provider: fetch season race lists and parse them into racing
//! events with their practice, qualifying and race sessions.

pub mod client;
pub mod parse;

use crate::{leagues, model::Event, providers};
use chrono::{Datelike, NaiveDate};
pub use client::Client;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "nascar";

/// NASCAR seasons follow the calendar year (`2026` for the 2026 season).
#[must_use]
pub fn season_for_date(date: NaiveDate) -> i32 { date.year() }

/// Why a NASCAR provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not a NASCAR league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no nascar entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the NASCAR wait ends, when NASCAR asked to slow down.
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

/// The NASCAR provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// Every race weekend of `league` in `year`, with its sessions as the
    /// race segments the racing path reads.
    pub fn season(&self, league: &str, year: i32, now_unix: i64) -> Result<Vec<Event>, Error> {
        let (code, series, sport) = resolve_league(league)?;
        let payload = self.client.season(series, year)?;
        let pointer = parse::list_pointer(&payload, series);
        let payload = providers::with_list(payload, pointer).map_err(client::Error::from)?;
        Ok(parse::events(&payload, series, code, sport, now_unix))
    }
}

fn resolve_league(league: &str) -> Result<(&'static str, &'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    let series = row.provider_league_id.trim();
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || series.is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "racing" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), series, sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18993";
    const CUP: &str = include_str!("../../../tests/fixtures/nascar_cup.json");
    const SHARED: &str = include_str!("../../../tests/fixtures/nascar_shared.json");

    #[test]
    fn provider_fetches_each_series_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.season("f1-jolpica", 2026, 0), Err(Error::UnknownLeague("f1-jolpica".to_string())));
        assert_eq!(provider.season("nope", 2026, 0), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/race_list_basic.json"), 200, CUP);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/race_list_basic.json"), 200, SHARED);

        let cup = provider.season("nascar-cup", 2026, 0).expect("cup parses");
        assert_eq!(cup.len(), 1);
        assert_eq!(cup[0].league, "nascar-cup");
        assert_eq!(cup[0].sport, "racing");

        let truck = provider.season("NASCAR-TRUCK", 2026, 0).expect("/shared parses");
        assert_eq!(truck.len(), 1);
        assert_eq!(truck[0].league, "nascar-truck");
        assert_eq!(mock::http_requests().len(), 2);
    }

    #[test]
    fn a_season_without_its_race_list_is_an_error_and_an_empty_list_is_not() {
        let cup = format!("{BASE}/2026/1/race_list_basic.json");
        let shared = format!("{BASE}/2026/race_list_basic.json");
        let season = |url: &str, league: &str, body: &str| {
            mock::reset();
            mock::http_respond(http::Method::Get, url, 200, body);
            Provider::new(BASE).season(league, 2026, 0)
        };
        for body in ["{}", "null", r#"{"series_1":{}}"#] {
            assert!(season(&cup, "nascar-cup", body).is_err(), "{body}");
        }
        assert!(season(&shared, "nascar-truck", r#"{"series_1":[],"series_2":[]}"#).is_err());
        assert_eq!(season(&cup, "nascar-cup", "[]"), Ok(Vec::new()));
        assert_eq!(season(&cup, "nascar-cup", r#"{"series_1":[]}"#), Ok(Vec::new()));
        assert_eq!(season(&shared, "nascar-truck", r#"{"series_3":[]}"#), Ok(Vec::new()));
    }
}
