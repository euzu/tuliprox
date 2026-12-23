//! The Bell Media provider: fetch competitor lists, season calendars and
//! schedule groupings and parse them into the plugin's model.

pub mod client;
pub mod parse;

use crate::{
    leagues,
    model::{Event, Team},
    providers,
};
use chrono::NaiveDate;
pub use client::Client;
use serde_json::Value;
use std::collections::HashSet;
use tuliprox_plugin_sdk::prelude::*;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "bellmedia";

/// Why a Bell Media provider call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code is not a Bell Media league in the built-in league table.
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
    /// The run had no time left for the remaining schedule groupings.
    Deadline,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no bellmedia entry in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
            Self::Deadline => write!(f, "no time left in this run for the remaining schedule groupings"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the Bell Media wait ends, when Bell Media asked to slow down.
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

/// The Bell Media provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// Every game of `league` the calendar groups of `start..=end` name. The
    /// competitor list enriches the event teams; when it cannot be read, the
    /// games parse from their own team fields. A daily league needs one request
    /// per game day, so no request starts after `deadline`; the answers so far
    /// stay cached for the next run.
    pub fn events_between(
        &self,
        league: &str,
        start: NaiveDate,
        end: NaiveDate,
        deadline: i64,
    ) -> Result<Vec<Event>, Error> {
        let (code, sport, provider_league_id) = resolve_league(league)?;
        let teams_by_id = match self.client.competitors(sport, provider_league_id) {
            Ok(payload) => parse::teams_by_id(&payload, code, sport, provider_league_id),
            Err(err) if err.backoff_until().is_some() => return Err(err.into()),
            Err(err) => {
                warn!("bellmedia competitors of `{code}` failed: {err}");
                std::collections::HashMap::new()
            }
        };
        let calendar = self.client.calendar(sport, provider_league_id)?;
        if !["weeklyCalendar", "monthlyCalendar"].iter().any(|key| calendar.get(*key).is_some_and(Value::is_object)) {
            return Err(client::Error::Decode("the calendar is missing".to_string()).into());
        }
        let (season, groupings) = parse::calendar_groups(&calendar, start, end);
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut any_valid_group = false;
        for grouping in &groupings {
            if clock::now_unix() >= deadline {
                return Err(Error::Deadline);
            }
            let payload = self.client.schedule_group(sport, provider_league_id, grouping, season)?;
            if !payload.is_object() {
                return Err(client::Error::Decode("the schedule groups are missing".to_string()).into());
            }
            // A valid answer carries its rows as arrays under the group labels.
            // An object without any array holds no usable schedule groups.
            any_valid_group |= payload.as_object().is_some_and(|groups| groups.values().any(Value::is_array));
            for event in parse::events(&payload, code, sport, provider_league_id, &teams_by_id) {
                if seen.insert(event.id.clone()) {
                    out.push(event);
                }
            }
        }
        // Without one valid group the answer must not replace the stored games with nothing.
        if !groupings.is_empty() && !any_valid_group {
            return Err(client::Error::Decode("the schedule groups are missing".to_string()).into());
        }
        Ok(out)
    }

    /// Every team of `league`.
    pub fn teams(&self, league: &str) -> Result<Vec<Team>, Error> {
        let (code, sport, provider_league_id) = resolve_league(league)?;
        let payload = providers::with_list(self.client.competitors(sport, provider_league_id)?, "")
            .map_err(client::Error::from)?;
        Ok(parse::teams(&payload, code, sport, provider_league_id))
    }
}

fn resolve_league(league: &str) -> Result<(&'static str, &'static str, &'static str), Error> {
    let trimmed = league.trim();
    let Some(row) = leagues::get(trimmed) else {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    };
    let provider_league_id = row.provider_league_id.trim();
    if !row.provider.trim().eq_ignore_ascii_case(PROVIDER) || provider_league_id.is_empty() {
        return Err(Error::UnknownLeague(trimmed.to_string()));
    }
    let sport = if row.sport.trim().is_empty() { "football" } else { row.sport.trim() };
    Ok((row.league_code.as_str(), sport, provider_league_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    const BASE: &str = "http://127.0.0.1:18995";
    const COMPETITORS: &str = include_str!("../../../tests/fixtures/bellmedia_competitors.json");
    const CALENDAR: &str = include_str!("../../../tests/fixtures/bellmedia_calendar.json");
    const SCHEDULE: &str = include_str!("../../../tests/fixtures/bellmedia_schedule.json");

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    fn competitors_url() -> String { format!("{BASE}/competitor/football/cfl?brand=tsn&lang=en") }
    fn calendar_url() -> String { format!("{BASE}/leagueCalendar/sports/football/leagues/cfl?brand=tsn&lang=en") }
    fn schedule_url(grouping: &str) -> String {
        format!(
            "{BASE}/schedule/sports/football/leagues/cfl?brand=tsn&lang=en&grouping={grouping}&nbDaysOrWeeksToShow=1&season=2026"
        )
    }

    #[test]
    fn provider_fetches_the_range_and_teams_and_refuses_unknown_leagues() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(
            provider.events_between("nfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX),
            Err(Error::UnknownLeague("nfl".to_string()))
        );
        assert_eq!(provider.teams("nope"), Err(Error::UnknownLeague("nope".to_string())));
        assert!(mock::http_requests().is_empty());

        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);
        mock::http_respond(http::Method::Get, &schedule_url("11"), 200, SCHEDULE);

        let events =
            provider.events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX).expect("range parses");
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].league, "cfl");
        assert_eq!(events[0].sport, "football");
        assert_eq!(mock::http_requests().len(), 3, "competitors, calendar and one grouping");

        let teams = provider.teams("CFL").expect("teams parse from the cache");
        assert_eq!(teams.len(), 3);
        assert_eq!(mock::http_requests().len(), 3, "the competitor answer stays cached");
    }

    #[test]
    fn a_failed_competitor_list_still_parses_the_range() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 404, "");
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);
        mock::http_respond(http::Method::Get, &schedule_url("11"), 200, SCHEDULE);

        let events = provider
            .events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX)
            .expect("range parses without competitors");
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].home.name, "Calgary Stampeders");
        assert_eq!(
            events[0].home.logo_url.as_deref(),
            Some("https://widgets.sports.bellmedia.ca/img/cfl/calgary-stampeders.webp"),
            "the event team still carries its SEO identifier"
        );
    }

    #[test]
    fn an_empty_range_asks_for_no_schedule_grouping() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);

        let events = provider
            .events_between("cfl", day(2026, 8, 16), day(2026, 8, 19), i64::MAX)
            .expect("an empty range parses");
        assert_eq!(events, Vec::<Event>::new());
        assert_eq!(mock::http_requests().len(), 2, "no grouping overlaps the range");
    }

    #[test]
    fn an_empty_answer_for_every_named_grouping_is_an_error() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);
        mock::http_respond(http::Method::Get, &schedule_url("11"), 200, "{}");
        assert!(provider.events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX).is_err());
    }

    #[test]
    fn an_answer_without_schedule_groups_is_an_error_and_valid_empty_groups_pass() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);
        mock::http_respond(http::Method::Get, &schedule_url("11"), 200, r#"{"11":{"unexpected":true}}"#);
        assert!(
            provider.events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX).is_err(),
            "an answer without valid schedule groups must not replace the stored games"
        );

        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);
        mock::http_respond(http::Method::Get, &schedule_url("11"), 200, r#"{"11":[]}"#);
        let events = provider
            .events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX)
            .expect("valid empty groups parse");
        assert_eq!(events, Vec::<Event>::new());
    }

    #[test]
    fn no_grouping_is_requested_after_the_deadline() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        mock::http_respond(http::Method::Get, &calendar_url(), 200, CALENDAR);
        mock::http_respond(http::Method::Get, &schedule_url("11"), 200, SCHEDULE);
        assert_eq!(provider.events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), 0), Err(Error::Deadline));
        assert_eq!(mock::http_requests().len(), 2, "only the competitors and the calendar");
    }

    #[test]
    fn an_ordinary_failure_after_the_deadline_is_not_the_deadline() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, COMPETITORS);
        for _ in 0..3 {
            mock::http_respond(http::Method::Get, &calendar_url(), 500, "");
        }
        assert_eq!(
            provider.events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), 0),
            Err(Error::Http(client::Error::Status(500))),
            "a failed calendar request stays a failure"
        );
    }

    #[test]
    fn an_answer_without_its_list_is_an_error() {
        mock::reset();
        let provider = Provider::new(BASE);
        mock::http_respond(http::Method::Get, &competitors_url(), 200, "{}");
        mock::http_respond(http::Method::Get, &calendar_url(), 200, "{}");
        assert!(provider.teams("cfl").is_err());
        assert!(provider.events_between("cfl", day(2026, 8, 13), day(2026, 8, 15), i64::MAX).is_err());
    }
}
