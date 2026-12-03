//! The ESPN provider: fetch a league's payloads from the site API and parse them
//! into the plugin's model.
//!
//! Every call is scoped to one league code from the settings. The code is resolved
//! to the ESPN path through the built-in league table ([`crate::leagues`]) before
//! any request is made, so an unknown code fails fast instead of 404ing later.

pub mod client;
pub mod mma;
pub mod parse;
pub mod tennis;
pub mod tournament;

use crate::{
    leagues,
    model::{Event, EventType, Team, TeamStats},
};
use chrono_tz::Tz;
pub use client::Client;
use serde_json::Value;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "espn";

/// Why a provider call produced no events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code has no ESPN path (`epl` instead of `eng.1`).
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no ESPN path in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    /// The instant the plugin-wide wait ends, when ESPN asked to slow down.
    ///
    /// A backoff is no failure of the call: the league and the request are fine,
    /// and a later run fetches what this one skipped.
    #[must_use]
    pub fn backoff_until(&self) -> Option<i64> {
        if let Self::Http(client::Error::Backoff { until }) = self {
            Some(*until)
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

/// The provider for one base URL.
#[derive(Debug, Clone)]
pub struct Provider {
    client: Client,
}

impl Provider {
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { client: Client::new(base_url) } }

    /// One day bucket of a league's schedule, `day` being a `YYYYMMDD` key.
    ///
    /// The bucket is the provider's own calendar day, which is not necessarily the
    /// configured timezone's: callers fetch the buckets around the day they mean.
    pub fn scoreboard(&self, league: &str, day: i64, tz: &Tz) -> Result<Vec<Event>, Error> {
        let route = self.route(league)?;
        let payload = self.client.scoreboard(&route.sport, &route.league, day)?;
        Ok(parse_scoreboard(&payload, league, &route.sport, day, tz))
    }

    /// Every team of a league. A league without team endpoints answers an empty
    /// list without a request.
    pub fn teams(&self, league: &str) -> Result<Vec<Team>, Error> {
        let route = self.route(league)?;
        if team_endpoints_absent(&route) {
            return Ok(Vec::new());
        }
        let payload = self.client.teams(&route.sport, &route.league)?;
        Ok(parse::teams(&payload, league, &route.sport))
    }

    /// A team's own schedule (past and future games). A league without team
    /// endpoints answers an empty schedule.
    pub fn team_schedule(&self, league: &str, team_id: &str, tz: &Tz) -> Result<Vec<Event>, Error> {
        let route = self.route(league)?;
        if team_endpoints_absent(&route) {
            return Ok(Vec::new());
        }
        let payload = self.client.team_schedule(&route.sport, &route.league, team_id)?;
        Ok(parse::events(&payload, league, &route.sport, tz))
    }

    /// One event by id, or `None` when the provider answers no event for it.
    pub fn summary(&self, league: &str, event_id: &str, tz: &Tz) -> Result<Option<Event>, Error> {
        let route = self.route(league)?;
        let payload = self.client.summary(&route.sport, &route.league, event_id)?;
        Ok(parse::summary_event(&payload, league, &route.sport, event_id, tz))
    }

    /// A team's record, streak and scoring averages, or `None` when the league's
    /// team payload has no overall record row.
    pub fn team_stats(&self, league: &str, team_id: &str) -> Result<Option<TeamStats>, Error> {
        let route = self.route(league)?;
        // A card, racing, tennis or cricket league has no per-team payload, so the
        // request would only be refused.
        if team_endpoints_absent(&route) {
            return Ok(None);
        }
        let payload = self.client.team(&route.sport, &route.league, team_id)?;
        Ok(parse::team_stats(&payload))
    }

    /// A league's poll rankings as `{team id: rank}`. A league that publishes no
    /// poll answers empty without a request.
    pub fn rankings(&self, league: &str, now_unix: i64) -> Result<std::collections::BTreeMap<String, i64>, Error> {
        let route = self.route(league)?;
        if !crate::stats::publishes_rankings(&route.league) {
            return Ok(std::collections::BTreeMap::new());
        }
        let payload = self.client.rankings(&route.sport, &route.league)?;
        Ok(parse::rankings(&payload, now_unix))
    }

    fn route(&self, league: &str) -> Result<leagues::Route, Error> {
        leagues::route(league).ok_or_else(|| Error::UnknownLeague(league.trim().to_string()))
    }
}

/// One scoreboard payload parsed with the parser the league's event type and
/// sport select.
///
/// A fight card reads its bouts from every competition, a racing weekend its
/// sessions, tennis expands to one event per match on `day`, and every other
/// event-typed league is a tournament with a placeholder competitor. A
/// team-vs-team league keeps the scoreboard parser.
#[must_use]
pub fn parse_scoreboard(payload: &Value, league: &str, sport: &str, day: i64, tz: &Tz) -> Vec<Event> {
    let event_type = leagues::get(league).map_or(EventType::TeamVsTeam, |row| row.event_type);
    match event_type {
        EventType::EventCard => mma::events(payload, league, sport),
        EventType::Event => match sport {
            "racing" => tournament::racing_events(payload, league, sport),
            "tennis" => tennis::events(payload, league, sport, day),
            _ => tournament::tournament_events(payload, league, sport),
        },
        EventType::TeamVsTeam => parse::events(payload, league, sport, tz),
    }
}

/// Whether a league has no per-team endpoints: `/teams/{id}` and
/// `/teams/{id}/schedule` answer 400 or 404 there. A card, racing or tennis event
/// carries synthetic competitor ids and a cricket panel carries no record, so
/// the requests are never spent. The answer comes from the built-in league
/// table's sport and event type. `/summary` is no team endpoint: it takes an
/// event id and answers for those leagues too.
#[must_use]
pub fn team_endpoints_absent(route: &leagues::Route) -> bool {
    if matches!(route.sport.as_str(), "mma" | "racing" | "tennis" | "cricket") {
        return true;
    }
    leagues::all().iter().any(|league| {
        league.is_espn()
            && league.event_type != crate::model::EventType::TeamVsTeam
            && league.provider_league_id.split_once('/').is_some_and(|(sport, slug)| {
                sport.eq_ignore_ascii_case(&route.sport) && slug.eq_ignore_ascii_case(&route.league)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::StatusState, time};
    use serde_json::json;
    use tuliprox_plugin_sdk::{mock, prelude::*};

    const BASE: &str = "http://127.0.0.1:18980";
    const SCOREBOARD_NFL: &str = include_str!("../../../tests/fixtures/espn_scoreboard_nfl.json");

    fn utc() -> Tz { time::resolve_tz("UTC").expect("utc resolves") }

    #[test]
    fn a_scoreboard_call_requests_the_table_path_for_the_day() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/scoreboard?dates=20231108"),
            200,
            SCOREBOARD_NFL,
        );
        let provider = Provider::new(BASE);
        let events = provider.scoreboard("nfl", 20231108, &utc()).expect("the fake espn answers");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status.state, StatusState::Final);
        assert_eq!(mock::http_requests()[0].url(), format!("{BASE}/football/nfl/scoreboard?dates=20231108"));
    }

    #[test]
    fn a_dotted_league_code_that_the_table_lacks_goes_to_soccer() {
        mock::reset();
        mock::http_respond(http::Method::Get, &format!("{BASE}/soccer/eng.2/scoreboard?dates=20261129"), 200, "{}");
        let provider = Provider::new(BASE);
        assert!(provider.scoreboard("eng.2", 20261129, &utc()).expect("the fake espn answers").is_empty());
        assert_eq!(mock::http_requests()[0].url(), format!("{BASE}/soccer/eng.2/scoreboard?dates=20261129"));
    }

    #[test]
    fn a_team_schedule_payload_parses_every_game_of_the_team() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/teams/8/schedule"),
            200,
            include_str!("../../../tests/fixtures/espn_team_schedule_nfl.json"),
        );
        let provider = Provider::new(BASE);
        let schedule = provider.team_schedule("nfl", "8", &utc()).expect("the fake espn answers");
        assert_eq!(schedule.len(), 2);
        assert_eq!(schedule[0].id, "401700001");
        assert_eq!(schedule[0].status.state, StatusState::Final);
        assert_eq!(schedule[0].home.id, "12");
        assert_eq!(schedule[0].away.id, "8");
        assert_eq!(schedule[0].start_unix, 1_795_370_400, "2026-11-22T18:00Z");
        assert_eq!(schedule[1].id, "401700002");
        assert_eq!(schedule[1].status.state, StatusState::Scheduled);
        assert_eq!(schedule[1].home.id, "8", "the second game is at home");
        assert_eq!(schedule[1].home.name, "Detroit Lions");
        assert_eq!(schedule[1].away.name, "Green Bay Packers");
        assert_eq!(schedule[1].start_unix, 1_795_975_200, "2026-11-29T18:00Z");
    }

    #[test]
    fn an_unknown_league_fails_before_any_request() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.scoreboard("epl", 20261129, &utc()), Err(Error::UnknownLeague("epl".to_string())));
        assert_eq!(provider.teams("epl"), Err(Error::UnknownLeague("epl".to_string())));
        assert!(mock::http_requests().is_empty());
        let message: String = provider.teams("epl").unwrap_err().into();
        assert!(message.contains("`epl`"), "{message}");
    }

    #[test]
    fn a_provider_status_failure_reaches_the_caller() {
        mock::reset();
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams?limit=1000"), 404, "");
        let provider = Provider::new(BASE);
        assert_eq!(provider.teams("nfl"), Err(Error::Http(client::Error::Status(404))));
        assert!(provider.summary("nfl", "401671789", &utc()).is_err());
    }

    #[test]
    fn a_backoff_reaches_the_caller_unchanged() {
        mock::reset();
        mock::set_now(1_795_953_600);
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams?limit=1000"), 429, "");
        let provider = Provider::new(BASE);

        let err = provider.teams("nfl").expect_err("the fake espn answers a 429");
        assert_eq!(err, Error::Http(client::Error::Backoff { until: 1_795_953_900 }));
        assert_eq!(err.backoff_until(), Some(1_795_953_900));
        assert_eq!(err.to_string(), "espn asked to slow down; next request after 1795953900");
    }

    #[test]
    fn a_team_record_is_fetched_from_the_team_path() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/college-football/teams/55"),
            200,
            include_str!("../../../tests/fixtures/espn_team_stats_ncaaf.json"),
        );
        let provider = Provider::new(BASE);
        let stats = provider.team_stats("college-football", "55").expect("the fake espn answers");
        let stats = stats.expect("the fixture carries a record");
        assert_eq!(stats.record, "5-2");
        assert_eq!(stats.streak.as_deref(), Some("W4"));
        assert_eq!(mock::http_requests()[0].url(), format!("{BASE}/football/college-football/teams/55"));
    }

    #[test]
    fn a_league_without_a_record_answers_none() {
        mock::reset();
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/12"), 200, r#"{"team": {}}"#);
        let provider = Provider::new(BASE);
        assert_eq!(provider.team_stats("nfl", "12"), Ok(None));
    }

    #[test]
    fn a_professional_league_spends_no_rankings_request() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.rankings("nfl", 1_796_006_400), Ok(std::collections::BTreeMap::new()));
        assert!(mock::http_requests().is_empty(), "a pro league publishes no poll");
    }

    #[test]
    fn a_college_league_fetches_its_poll() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/college-football/rankings"),
            200,
            include_str!("../../../tests/fixtures/espn_rankings_ncaaf.json"),
        );
        let provider = Provider::new(BASE);
        let ranks = provider.rankings("college-football", 1_796_006_400).expect("the fake espn answers");
        assert_eq!(ranks.get("194"), Some(&1));
        assert_eq!(ranks.get("61"), Some(&3));
        assert_eq!(mock::http_requests()[0].url(), format!("{BASE}/football/college-football/rankings"));
    }

    #[test]
    fn a_cricket_league_skips_the_team_payload() {
        mock::reset();
        let provider = Provider::new(BASE);
        assert_eq!(provider.team_stats("cricket-t20i", "1"), Ok(None));
        assert!(mock::http_requests().is_empty(), "a cricket team payload carries no record");
    }

    #[test]
    fn a_card_racing_or_tennis_league_skips_its_team_endpoints() {
        mock::reset();
        let provider = Provider::new(BASE);
        for league in ["ufc", "pfl", "f1", "indycar", "atp", "wta"] {
            assert_eq!(provider.team_stats(league, "1"), Ok(None), "{league}");
            assert_eq!(provider.team_schedule(league, "1", &utc()), Ok(Vec::new()), "{league}");
            assert_eq!(provider.teams(league), Ok(Vec::new()), "{league}");
        }
        assert!(mock::http_requests().is_empty(), "a synthetic id is never put in a URL");
    }

    #[test]
    fn a_card_league_summary_is_requested_by_its_event_id() {
        mock::reset();
        let url = format!("{BASE}/mma/ufc/summary?event=600049178");
        mock::http_respond(http::Method::Get, &url, 200, r#"{"header": {"competitions": []}}"#);
        let provider = Provider::new(BASE);

        assert_eq!(provider.summary("ufc", "600049178", &utc()), Ok(None));
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert_eq!(urls, [url], "a summary takes an event id, so it is asked for a card league too");
    }

    #[test]
    fn the_team_schedule_and_summary_are_parsed_from_their_endpoints() {
        mock::reset();
        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/12/schedule"), 200, SCOREBOARD_NFL);
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/summary?event=401671789"),
            200,
            include_str!("../../../tests/fixtures/espn_summary_nfl.json"),
        );
        let provider = Provider::new(BASE);
        let schedule = provider.team_schedule("nfl", "12", &utc()).expect("the fake espn answers");
        assert_eq!(schedule.len(), 1);
        assert_eq!(schedule[0].home.id, "12");
        let summary = provider.summary("nfl", "401671789", &utc()).expect("the fake espn answers");
        assert_eq!(summary.map(|event| event.id), Some("401671789".to_string()));

        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/summary?event=1"),
            200,
            json!({"header": {"competitions": []}}).to_string(),
        );
        assert_eq!(provider.summary("nfl", "1", &utc()).expect("the fake espn answers"), None);
    }

    #[test]
    fn scoreboard_dispatches_event_card_racing_and_tennis_leagues() {
        const SCOREBOARD_UFC: &str = include_str!("../../../tests/fixtures/espn_scoreboard_ufc.json");
        const SCOREBOARD_F1: &str = include_str!("../../../tests/fixtures/espn_scoreboard_f1.json");
        const SCOREBOARD_ATP: &str = include_str!("../../../tests/fixtures/espn_scoreboard_atp.json");

        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/mma/ufc/scoreboard?dates=20241208"),
            200,
            SCOREBOARD_UFC,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/racing/f1/scoreboard?dates=20241208"),
            200,
            SCOREBOARD_F1,
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/tennis/atp/scoreboard?dates=20241103"),
            200,
            SCOREBOARD_ATP,
        );
        let provider = Provider::new(BASE);

        let ufc = provider.scoreboard("ufc", 20241208, &utc()).expect("the fake espn answers");
        assert_eq!(ufc.len(), 1);
        assert_eq!(ufc[0].id, "600049178");

        let f1 = provider.scoreboard("f1", 20241208, &utc()).expect("the fake espn answers");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].id, "600041201");

        let atp = provider.scoreboard("atp", 20241103, &utc()).expect("the fake espn answers");
        assert_eq!(atp.len(), 2);
        assert_eq!(atp[0].name, "Paris Masters: Jannik Sinner vs Alexander Zverev");
    }
}
