//! The Jolpica-F1 provider: fetch season calendars, session results and driver
//! rosters and parse them into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, RacingResult},
};
use chrono::{Datelike, NaiveDate};
pub use client::Client;
pub use parse::RaceEntry;
use tuliprox_plugin_sdk::prelude::*;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "jolpica";

/// F1 seasons follow the calendar year (`2026` for the 2026 championship).
#[must_use]
pub fn season_for_date(date: NaiveDate) -> i32 { date.year() }

/// Why a Jolpica-F1 provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not a Jolpica-F1 league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
    /// The races payload lacked a valid `MRData.RaceTable.Races` array.
    InvalidPayload(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no jolpica entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
            Self::InvalidPayload(message) => write!(f, "invalid jolpica races payload: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the Jolpica-F1 wait ends, when Jolpica asked to slow down.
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

/// Outcome of enriching one race weekend against Jolpica-F1 session endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrichOutcome {
    /// Every due endpoint ran with classifications present and without hitting the run deadline.
    Complete,
    /// Enrichment finished with at least one due session classification still
    /// missing (qualifying, sprint, or race results failed or returned empty);
    /// valid Grand Prix classifications and the event's calendar-derived status
    /// are preserved while callers must treat its days as unsettled for cache TTLs.
    ResultsFailed,
    /// Stopped before a due endpoint because the run deadline was reached. The flag
    /// is set when a due endpoint already failed: the provider, not only the budget,
    /// ended this enrichment.
    StoppedAtBudget(bool),
}

/// The Jolpica-F1 provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// Every race weekend of `league` in `season`.
    pub fn season(&self, league: &str, season: i32, now_unix: i64) -> Result<Vec<RaceEntry>, Error> {
        let (code, sport) = resolve_league(league)?;
        let payload = self.client.races(season)?;
        parse::races(&payload, code, sport, now_unix).map_err(|msg| Error::InvalidPayload(msg.to_string()))
    }

    /// Enriches one race weekend with qualifying, sprint, race results, or a
    /// pre-race driver/constructor roster.
    ///
    /// Session endpoints are requested only once their scheduled start time has
    /// passed (`now_unix >= session.start_unix`). Before each due endpoint, the
    /// host clock is checked against `deadline`; once reached, enrichment stops
    /// immediately and returns [`EnrichOutcome::StoppedAtBudget`] carrying whether
    /// an earlier endpoint already failed. When the
    /// Grand Prix has no race classification yet, qualifying provides the
    /// pre-race grid roster, or `driverstandings.json` is fetched at most once
    /// per season via `season_roster`. Backoff errors abort immediately;
    /// non-backoff session or roster failures are logged and leave the calendar
    /// event usable, and missing or failed classifications on any due session
    /// endpoint return [`EnrichOutcome::ResultsFailed`] so callers avoid long
    /// settled cache TTLs.
    pub fn enrich_race(
        &self,
        entry: &mut RaceEntry,
        now_unix: i64,
        deadline: i64,
        season_roster: &mut Option<Option<Vec<RacingResult>>>,
    ) -> Result<EnrichOutcome, Error> {
        self.enrich_race_with(entry, now_unix, deadline, season_roster, clock::now_unix)
    }

    fn enrich_race_with(
        &self,
        entry: &mut RaceEntry,
        now_unix: i64,
        deadline: i64,
        season_roster: &mut Option<Option<Vec<RacingResult>>>,
        mut now_fn: impl FnMut() -> i64,
    ) -> Result<EnrichOutcome, Error> {
        let mut results_failed = false;

        if session_started(&entry.event, "qualifying", now_unix) {
            if now_fn() >= deadline {
                return Ok(EnrichOutcome::StoppedAtBudget(results_failed));
            }
            match self.client.qualifying(entry.season, entry.round) {
                Ok(payload) => parse::apply_qualifying(&mut entry.event, parse::qualifying_results(&payload)),
                Err(err) if err.backoff_until().is_some() => return Err(err.into()),
                Err(err) => warn!("jolpica qualifying {} round {} failed: {err}", entry.season, entry.round),
            }
            results_failed |= !session_has_results(&entry.event, "qualifying");
        }

        if entry.has_sprint && session_started(&entry.event, "sprint", now_unix) {
            if now_fn() >= deadline {
                return Ok(EnrichOutcome::StoppedAtBudget(results_failed));
            }
            match self.client.sprint(entry.season, entry.round) {
                Ok(payload) => parse::apply_sprint(&mut entry.event, parse::sprint_results(&payload)),
                Err(err) if err.backoff_until().is_some() => return Err(err.into()),
                Err(err) => warn!("jolpica sprint {} round {} failed: {err}", entry.season, entry.round),
            }
            results_failed |= !session_has_results(&entry.event, "sprint");
        }

        if session_started(&entry.event, "race", now_unix) {
            if now_fn() >= deadline {
                return Ok(EnrichOutcome::StoppedAtBudget(results_failed));
            }
            match self.client.results(entry.season, entry.round) {
                Ok(payload) => {
                    let (results, laps) = parse::race_results(&payload);
                    parse::apply_race_results(&mut entry.event, results, laps);
                }
                Err(err) if err.backoff_until().is_some() => return Err(err.into()),
                Err(err) => {
                    warn!("jolpica results {} round {} failed: {err}", entry.season, entry.round);
                    results_failed = true;
                }
            }
            results_failed |= !race_has_results(&entry.event);
        }

        if !race_has_results(&entry.event) && !parse::apply_qualifying_pre_race_roster(&mut entry.event) {
            if season_roster.is_none() {
                if now_fn() >= deadline {
                    return Ok(EnrichOutcome::StoppedAtBudget(results_failed));
                }
                match self.client.driver_standings(entry.season) {
                    Ok(payload) => {
                        let roster = parse::driver_standings_roster(&payload);
                        *season_roster = Some((!roster.is_empty()).then_some(roster));
                    }
                    Err(err) if err.backoff_until().is_some() => return Err(err.into()),
                    Err(err) => {
                        warn!("jolpica driverstandings {} failed: {err}", entry.season);
                        *season_roster = Some(None);
                    }
                }
            }
            if let Some(Some(roster)) = season_roster.as_ref() {
                parse::apply_pre_race_roster(&mut entry.event, roster);
            }
        }

        Ok(if results_failed { EnrichOutcome::ResultsFailed } else { EnrichOutcome::Complete })
    }
}

fn session_started(event: &Event, code: &str, now_unix: i64) -> bool {
    event.sessions.iter().find(|session| session.code == code).is_some_and(|session| now_unix >= session.start_unix)
}

fn session_results<'a>(event: &'a Event, code: &str) -> Option<&'a [RacingResult]> {
    event.sessions.iter().find(|session| session.code == code).map(|session| session.results.as_slice())
}

fn session_has_results(event: &Event, code: &str) -> bool {
    session_results(event, code).is_some_and(|results| !results.is_empty())
}

fn race_has_results(event: &Event) -> bool { session_has_results(event, "race") }

fn resolve_league(league: &str) -> Result<(&'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "racing" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), sport))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::StatusState, time};
    use tuliprox_plugin_sdk::mock;

    const BASE: &str = "http://127.0.0.1:18982";
    const RACES_2026: &str = include_str!("../../../tests/fixtures/jolpica_races_2026.json");
    const QUALIFYING_1: &str = include_str!("../../../tests/fixtures/jolpica_qualifying_2026_1.json");
    const RESULTS_1: &str = include_str!("../../../tests/fixtures/jolpica_results_2026_1.json");
    const SPRINT_2: &str = include_str!("../../../tests/fixtures/jolpica_sprint_2026_2.json");
    const STANDINGS_2026: &str = include_str!("../../../tests/fixtures/jolpica_driverstandings_2026.json");

    #[test]
    fn provider_refuses_non_jolpica_leagues_and_fetches_season() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.season("nfl", 2026, 0), Err(Error::UnknownLeague("nfl".to_string())));
        assert_eq!(provider.season("f1", 2026, 0), Err(Error::UnknownLeague("f1".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        let races = provider.season("F1-JOLPICA", 2026, 0).expect("season parses");
        assert_eq!(races.len(), 3);
        assert_eq!(races[0].event.league, "f1-jolpica");

        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, r#"{"MRData":{}}"#);
        assert!(matches!(provider.season("f1-jolpica", 2026, 0), Err(Error::InvalidPayload(_))));

        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/2026/races.json"),
            200,
            r#"{"MRData":{"RaceTable":{"Races":[]}}}"#,
        );
        assert_eq!(provider.season("f1-jolpica", 2026, 0), Ok(Vec::new()));
    }

    #[test]
    fn enrich_race_bounds_requests_by_session_state_and_memoizes_roster() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);

        // Before round 1 & 2 practice/qualifying (2026-03-05T12:00Z): only driverstandings fetched once.
        let before_weekend = time::rfc3339_unix("2026-03-05T12:00:00Z").unwrap();
        mock::set_now(before_weekend);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/driverstandings.json"), 200, STANDINGS_2026);

        let mut races = provider.season("f1-jolpica", 2026, before_weekend).expect("season");
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[0], before_weekend, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::Complete)
        );
        assert_eq!(
            provider.enrich_race(&mut races[1], before_weekend, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::Complete)
        );

        let urls: Vec<String> = mock::http_requests().iter().map(|r| r.url().to_string()).collect();
        assert_eq!(urls, [format!("{BASE}/2026/races.json"), format!("{BASE}/2026/driverstandings.json")]);
        let r1_race = races[0].event.sessions.iter().find(|s| s.code == "race").unwrap();
        assert_eq!(r1_race.results.len(), 4);
        assert!(r1_race.results.iter().all(|row| row.position.is_none()));

        // After round 1 finished (2026-03-09T12:00Z): fetches qualifying + results (no sprint).
        mock::reset();
        let after_r1 = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(after_r1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/qualifying.json"), 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/results.json"), 200, RESULTS_1);

        let mut races = provider.season("f1-jolpica", 2026, after_r1).expect("season");
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[0], after_r1, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::Complete)
        );
        assert_eq!(races[0].event.status.state, StatusState::Final);
        assert_eq!(races[0].event.race_laps, Some(58));
        assert_eq!(
            mock::http_requests().iter().map(|r| r.url().to_string()).collect::<Vec<_>>(),
            [
                format!("{BASE}/2026/races.json"),
                format!("{BASE}/2026/1/qualifying.json"),
                format!("{BASE}/2026/1/results.json"),
            ]
        );

        // Sprint weekend (round 2) after qualifying and sprint, before GP race: fetches qualifying + sprint.
        mock::reset();
        let before_r2_race = time::rfc3339_unix("2026-03-14T12:00:00Z").unwrap();
        mock::set_now(before_r2_race);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/qualifying.json"), 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/sprint.json"), 200, SPRINT_2);

        let mut races = provider.season("f1-jolpica", 2026, before_r2_race).expect("season");
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[1], before_r2_race, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::Complete)
        );
        let r2_race = races[1].event.sessions.iter().find(|s| s.code == "race").unwrap();
        assert_eq!(r2_race.results.len(), 3, "uses qualifying grid as pre-race roster without calling driverstandings");
        assert!(r2_race.results.iter().all(|row| row.position.is_none()));
        assert_eq!(
            mock::http_requests().iter().map(|r| r.url().to_string()).collect::<Vec<_>>(),
            [
                format!("{BASE}/2026/races.json"),
                format!("{BASE}/2026/2/qualifying.json"),
                format!("{BASE}/2026/2/sprint.json"),
            ]
        );
    }

    #[test]
    fn enrich_race_tracks_results_failure_separately_from_calendar_final_status() {
        mock::reset();
        let provider = Provider::new(BASE);
        let after_r1 = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(after_r1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/qualifying.json"), 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/results.json"), 404, "");

        let mut races = provider.season("f1-jolpica", 2026, after_r1).expect("season");
        assert_eq!(races[0].event.status.state, StatusState::Final);

        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[0], after_r1, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::ResultsFailed)
        );
        assert_eq!(races[0].event.status.state, StatusState::Final, "calendar fallback stays intact");
        assert_eq!(races[0].event.race_laps, None);

        // Empty 200 OK results (not published yet) also keep the event unsettled.
        mock::reset();
        mock::set_now(after_r1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/qualifying.json"), 200, QUALIFYING_1);
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/2026/1/results.json"),
            200,
            r#"{"MRData":{"RaceTable":{"Races":[]}}}"#,
        );
        let mut races = provider.season("f1-jolpica", 2026, after_r1).expect("season");
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[0], after_r1, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::ResultsFailed)
        );
        assert_eq!(races[0].event.status.state, StatusState::Final, "calendar fallback stays intact");
        assert_eq!(races[0].event.race_laps, None);
    }

    #[test]
    fn enrich_race_stops_at_deadline_before_each_endpoint() {
        let provider = Provider::new(BASE);
        let after_r2 = time::rfc3339_unix("2026-03-16T12:00:00Z").unwrap();
        let deadline = after_r2 + 10;

        // 1. Stop before qualifying.
        mock::reset();
        mock::set_now(after_r2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        let mut races = provider.season("f1-jolpica", 2026, after_r2).expect("season");
        mock::set_now(deadline);
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[1], after_r2, deadline, &mut roster_cache),
            Ok(EnrichOutcome::StoppedAtBudget(false))
        );
        assert_eq!(
            mock::http_requests().iter().map(|r| r.url().to_string()).collect::<Vec<_>>(),
            [format!("{BASE}/2026/races.json")]
        );

        // 2. Stop after qualifying, before sprint.
        mock::reset();
        mock::set_now(after_r2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/qualifying.json"), 200, QUALIFYING_1);
        let mut races = provider.season("f1-jolpica", 2026, after_r2).expect("season");
        let mut checks = 0;
        let mut roster_cache = None;
        let outcome = provider.enrich_race_with(&mut races[1], after_r2, deadline, &mut roster_cache, || {
            checks += 1;
            if checks >= 2 {
                deadline
            } else {
                after_r2
            }
        });
        assert_eq!(outcome, Ok(EnrichOutcome::StoppedAtBudget(false)));
        assert_eq!(
            mock::http_requests().iter().map(|r| r.url().to_string()).collect::<Vec<_>>(),
            [format!("{BASE}/2026/races.json"), format!("{BASE}/2026/2/qualifying.json")]
        );

        // 3. Stop after sprint, before results.
        mock::reset();
        mock::set_now(after_r2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/qualifying.json"), 200, QUALIFYING_1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/sprint.json"), 200, SPRINT_2);
        let mut races = provider.season("f1-jolpica", 2026, after_r2).expect("season");
        let mut checks = 0;
        let mut roster_cache = None;
        let outcome = provider.enrich_race_with(&mut races[1], after_r2, deadline, &mut roster_cache, || {
            checks += 1;
            if checks >= 3 {
                deadline
            } else {
                after_r2
            }
        });
        assert_eq!(outcome, Ok(EnrichOutcome::StoppedAtBudget(false)));
        assert_eq!(
            mock::http_requests().iter().map(|r| r.url().to_string()).collect::<Vec<_>>(),
            [
                format!("{BASE}/2026/races.json"),
                format!("{BASE}/2026/2/qualifying.json"),
                format!("{BASE}/2026/2/sprint.json"),
            ]
        );

        // 4. Stop after results failure/absence, before driverstandings.
        mock::reset();
        mock::set_now(after_r2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/qualifying.json"), 404, "");
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/sprint.json"), 200, SPRINT_2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/results.json"), 404, "");
        let mut races = provider.season("f1-jolpica", 2026, after_r2).expect("season");
        let mut checks = 0;
        let mut roster_cache = None;
        let outcome = provider.enrich_race_with(&mut races[1], after_r2, deadline, &mut roster_cache, || {
            checks += 1;
            if checks >= 4 {
                deadline
            } else {
                after_r2
            }
        });
        assert_eq!(
            outcome,
            Ok(EnrichOutcome::StoppedAtBudget(true)),
            "the provider failures before the stop stay visible"
        );
        assert_eq!(
            mock::http_requests().iter().map(|r| r.url().to_string()).collect::<Vec<_>>(),
            [
                format!("{BASE}/2026/races.json"),
                format!("{BASE}/2026/2/qualifying.json"),
                format!("{BASE}/2026/2/sprint.json"),
                format!("{BASE}/2026/2/results.json"),
            ]
        );
    }

    #[test]
    fn enrich_race_keeps_missing_qualifying_or_sprint_retryable_while_preserving_gp_results() {
        let provider = Provider::new(BASE);

        // Missing qualifying classification + valid GP results -> ResultsFailed with GP results intact.
        mock::reset();
        let after_r1 = time::rfc3339_unix("2026-03-09T12:00:00Z").unwrap();
        mock::set_now(after_r1);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/qualifying.json"), 404, "");
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/1/results.json"), 200, RESULTS_1);

        let mut races = provider.season("f1-jolpica", 2026, after_r1).expect("season");
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[0], after_r1, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::ResultsFailed)
        );
        assert_eq!(races[0].event.status.state, StatusState::Final);
        assert_eq!(races[0].event.race_laps, Some(58));
        assert!(races[0].event.sessions.iter().find(|s| s.code == "race").unwrap().results[0].position.is_some());

        // Missing sprint classification (empty 200) + valid GP results -> ResultsFailed with GP results intact.
        mock::reset();
        let after_r2 = time::rfc3339_unix("2026-03-16T12:00:00Z").unwrap();
        mock::set_now(after_r2);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/races.json"), 200, RACES_2026);
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/qualifying.json"), 200, QUALIFYING_1);
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/2026/2/sprint.json"),
            200,
            r#"{"MRData":{"RaceTable":{"Races":[]}}}"#,
        );
        mock::http_respond(http::Method::Get, &format!("{BASE}/2026/2/results.json"), 200, RESULTS_1);

        let mut races = provider.season("f1-jolpica", 2026, after_r2).expect("season");
        let mut roster_cache = None;
        assert_eq!(
            provider.enrich_race(&mut races[1], after_r2, i64::MAX, &mut roster_cache),
            Ok(EnrichOutcome::ResultsFailed)
        );
        assert_eq!(races[1].event.status.state, StatusState::Final);
        assert_eq!(races[1].event.race_laps, Some(58));
        assert!(races[1].event.sessions.iter().find(|s| s.code == "race").unwrap().results[0].position.is_some());
    }
}
