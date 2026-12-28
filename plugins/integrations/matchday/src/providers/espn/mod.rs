//! The ESPN provider: fetch a league's payloads from the site API and parse them
//! into the plugin's model.
//!
//! Every call is scoped to one league code from the settings. The code is resolved
//! to the ESPN path through the built-in league table ([`crate::leagues`]) before
//! any request is made, so an unknown code fails fast instead of 404ing later.

pub mod client;
pub mod cricket;
pub mod mma;
pub mod parse;
pub mod standings;
pub mod tennis;
pub mod tournament;

use crate::{
    leagues,
    model::{Event, EventType, StandingsTable, Team, TeamStats},
};
use chrono_tz::Tz;
pub use client::Client;
use serde_json::Value;
use std::{collections::HashSet, time::Duration};
use tuliprox_plugin_sdk::prelude::clock;

/// The provider id stored on every entity this module produces.
pub const PROVIDER: &str = "espn";

/// The most games one team season carries into the cache and the answer.
pub const MAX_SEASON_GAMES: usize = 200;

/// The `byeWeek` number of a schedule payload, when it names one.
fn bye_week_of(payload: &Value) -> Option<i64> {
    let week = payload.get("byeWeek")?.as_i64().or_else(|| payload.get("byeWeek")?.as_f64().map(|n| n as i64))?;
    (1..=53).contains(&week).then_some(week)
}

/// Why a provider call produced no events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The league code has no ESPN path (`epl` instead of `eng.1`).
    UnknownLeague(String),
    /// The request or its JSON failed.
    Http(client::Error),
    /// The run had no time left for the remaining cricket tours.
    Deadline,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownLeague(code) => {
                write!(f, "unknown league `{code}`: it has no ESPN path in the built-in league table")
            }
            Self::Http(err) => err.fmt(f),
            Self::Deadline => write!(f, "no time left in this run for the remaining cricket tours"),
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
    /// A cricket class takes several requests and starts none at or after `deadline`.
    pub fn scoreboard(&self, league: &str, day: i64, tz: &Tz, deadline: i64) -> Result<Vec<Event>, Error> {
        let route = self.route(league)?;
        if let Some(class) = cricket::Class::of_league(&route.league) {
            return self.cricket_scoreboard(class, league, &route.sport, day, tz, deadline);
        }
        let payload = self.client.scoreboard(&route.sport, &route.league, day)?;
        Ok(parse_scoreboard(&payload, league, &route.sport, day, tz))
    }

    /// One day of an international cricket class, collected from every tour that
    /// plays it. A tour that fails, or that `deadline` leaves no time for, fails the
    /// day, so a partial day is never cached. An answer without the expected lists is
    /// a failure too, not a day without matches.
    fn cricket_scoreboard(
        &self,
        class: cricket::Class,
        league: &str,
        sport: &str,
        day: i64,
        tz: &Tz,
        deadline: i64,
    ) -> Result<Vec<Event>, Error> {
        let header = self.client.scoreboard_header(sport, day)?;
        let missing = |what: &str| Error::Http(client::Error::Decode(format!("{what} missing")));
        let mut events = Vec::new();
        for tour in cricket::tours(&header, class).ok_or_else(|| missing("the list of sports is"))? {
            if clock::now_unix() >= deadline {
                return Err(Error::Deadline);
            }
            let payload = self.client.scoreboard(sport, &tour, day)?;
            events.extend(
                cricket::events(&payload, class, league, sport, tz).ok_or_else(|| missing("the tour events are"))?,
            );
        }
        Ok(events)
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

    /// The league standings table. A league without a table answers an empty
    /// table; a league without team endpoints answers empty without a request.
    pub fn standings(&self, league: &str) -> Result<StandingsTable, Error> {
        let route = self.route(league)?;
        if team_endpoints_absent(&route) {
            return Ok(StandingsTable::default());
        }
        let payload = self.client.standings(&route.sport, &route.league)?;
        Ok(standings::parse(&payload, &route.sport))
    }

    /// One team's season for a player answer: every played and coming game,
    /// earliest first, plus the bye week an American schedule names.
    ///
    /// Soccer splits the season over two answers - the plain schedule carries
    /// the played games, `schedule?fixture=true` the coming ones - so both are
    /// fetched and joined by event id, the played copy winning a duplicate.
    /// Every other sport needs the one schedule answer. Each URL is asked
    /// once with `timeout` as per-phase and total bound; a failed answer
    /// fails the season.
    pub fn team_season(
        &self,
        league: &str,
        team_id: &str,
        tz: &Tz,
        timeout: Duration,
    ) -> Result<(Vec<Event>, Option<i64>), Error> {
        let route = self.route(league)?;
        if team_endpoints_absent(&route) {
            return Ok((Vec::new(), None));
        }
        let played = self.client.team_schedule_once(&route.sport, &route.league, team_id, timeout)?;
        let bye_week = bye_week_of(&played);
        let mut games = parse::events(&played, league, &route.sport, tz);
        if route.sport.eq_ignore_ascii_case("soccer") {
            let coming = self.client.team_schedule_fixture_once(&route.sport, &route.league, team_id, timeout)?;
            let mut seen: HashSet<String> = games.iter().map(|game| game.id.clone()).collect();
            for game in parse::events(&coming, league, &route.sport, tz) {
                if seen.insert(game.id.clone()) {
                    games.push(game);
                }
            }
        }
        games.sort_by(|left, right| (left.start_unix, &left.id).cmp(&(right.start_unix, &right.id)));
        games.truncate(MAX_SEASON_GAMES);
        Ok((games, bye_week))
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
        let events = provider.scoreboard("nfl", 20231108, &utc(), i64::MAX).expect("the fake espn answers");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status.state, StatusState::Final);
        assert_eq!(mock::http_requests()[0].url(), format!("{BASE}/football/nfl/scoreboard?dates=20231108"));
    }

    #[test]
    fn a_dotted_league_code_that_the_table_lacks_goes_to_soccer() {
        mock::reset();
        mock::http_respond(http::Method::Get, &format!("{BASE}/soccer/eng.2/scoreboard?dates=20261129"), 200, "{}");
        let provider = Provider::new(BASE);
        assert!(provider.scoreboard("eng.2", 20261129, &utc(), i64::MAX).expect("the fake espn answers").is_empty());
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
        assert_eq!(
            provider.scoreboard("epl", 20261129, &utc(), i64::MAX),
            Err(Error::UnknownLeague("epl".to_string()))
        );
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
    fn an_international_cricket_class_is_read_from_the_tours_that_play_it() {
        mock::reset();
        let header = format!("{BASE}/scoreboard/header?sport=cricket&dates=20261227");
        let tour = format!("{BASE}/cricket/24198/scoreboard?dates=20261227");
        mock::http_respond(
            http::Method::Get,
            &header,
            200,
            include_str!("../../../tests/fixtures/espn_cricket_header.json"),
        );
        mock::http_respond(
            http::Method::Get,
            &tour,
            200,
            include_str!("../../../tests/fixtures/espn_scoreboard_cricket_tour.json"),
        );
        let events =
            Provider::new(BASE).scoreboard("cricket-test", 20261227, &utc(), i64::MAX).expect("the fake espn answers");
        assert_eq!(events.len(), 1, "the ODI of the same tour is another class");
        assert_eq!(events[0].home.name, "South Africa");
        assert_eq!(events[0].away.name, "England");
        assert_eq!(events[0].league, "cricket-test");
        let days: Vec<&str> = events[0].sessions.iter().map(|session| session.code.as_str()).collect();
        assert_eq!(days, ["day1", "day2", "day3", "day4", "day5"]);
        assert_eq!(events[0].sessions[1].start_unix, events[0].start_unix + 86_400);
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert_eq!(urls, [header, tour], "a tour without a Test is never requested");
    }

    #[test]
    fn a_failing_cricket_tour_fails_the_day() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/scoreboard/header?sport=cricket&dates=20261227"),
            200,
            include_str!("../../../tests/fixtures/espn_cricket_header.json"),
        );
        mock::http_respond(http::Method::Get, &format!("{BASE}/cricket/24198/scoreboard?dates=20261227"), 404, "");
        let result = Provider::new(BASE).scoreboard("cricket-test", 20261227, &utc(), i64::MAX);
        assert_eq!(result, Err(Error::Http(client::Error::Status(404))));
    }

    #[test]
    fn no_cricket_tour_is_requested_at_the_deadline() {
        mock::reset();
        mock::set_now(1_000);
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/scoreboard/header?sport=cricket&dates=20261227"),
            200,
            include_str!("../../../tests/fixtures/espn_cricket_header.json"),
        );
        let result = Provider::new(BASE).scoreboard("cricket-test", 20261227, &utc(), 1_000);
        assert_eq!(result, Err(Error::Deadline));
        assert_eq!(mock::http_requests().len(), 1, "only the header");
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

        let ufc = provider.scoreboard("ufc", 20241208, &utc(), i64::MAX).expect("the fake espn answers");
        assert_eq!(ufc.len(), 1);
        assert_eq!(ufc[0].id, "600049178");

        let f1 = provider.scoreboard("f1", 20241208, &utc(), i64::MAX).expect("the fake espn answers");
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].id, "600041201");

        let atp = provider.scoreboard("atp", 20241103, &utc(), i64::MAX).expect("the fake espn answers");
        assert_eq!(atp.len(), 2);
        assert_eq!(atp[0].name, "Paris Masters: Jannik Sinner vs Alexander Zverev");
    }

    #[test]
    fn a_standings_call_requests_the_standings_path_and_parses_the_table() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/standings"),
            200,
            include_str!("../../../tests/fixtures/espn_standings_nfl.json"),
        );
        let provider = Provider::new(BASE);
        let table = provider.standings("nfl").expect("the fake espn answers");
        assert_eq!(table.groups.len(), 2);
        assert_eq!(table.groups[0].rows[0].team.name, "Buffalo Bills");
        assert_eq!(mock::http_requests()[0].url(), format!("{BASE}/football/nfl/standings"));
    }

    #[test]
    fn a_league_without_a_table_answers_empty_and_a_card_league_asks_nothing() {
        mock::reset();
        mock::http_respond(http::Method::Get, &format!("{BASE}/basketball/nba/standings"), 200, "{}");
        let provider = Provider::new(BASE);
        assert_eq!(provider.standings("nba"), Ok(crate::model::StandingsTable::default()));
        assert_eq!(provider.standings("ufc"), Ok(crate::model::StandingsTable::default()));
        assert_eq!(mock::http_requests().len(), 1, "only the nba table was asked for");
    }

    #[test]
    fn a_soccer_season_joins_the_played_and_the_coming_answers_without_doubles() {
        const PLAYED: &str = include_str!("../../../tests/fixtures/espn_team_season_soccer.json");
        const COMING: &str = include_str!("../../../tests/fixtures/espn_team_season_soccer_fixture.json");
        mock::reset();
        // The recorded played answer is empty (between the season parts); the
        // test puts the first coming game into it as its played copy, so the
        // join has one id in both answers.
        let mut played: Value = serde_json::from_str(PLAYED).expect("the fixture is json");
        let coming: Value = serde_json::from_str(COMING).expect("the fixture is json");
        let mut first = coming["events"][0].clone();
        first["name"] = Value::String("Played Copy".to_string());
        played["events"] = json!([first]);
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/soccer/ger.1/teams/132/schedule"),
            200,
            played.to_string(),
        );
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/soccer/ger.1/teams/132/schedule?fixture=true"),
            200,
            COMING,
        );
        let provider = Provider::new(BASE);
        let (games, bye_week) = provider
            .team_season("ger.1", "132", &utc(), std::time::Duration::from_secs(2))
            .expect("the fake espn answers");
        assert_eq!(bye_week, None);
        let ids: Vec<&str> = games.iter().map(|game| game.id.as_str()).collect();
        assert_eq!(ids, ["401934397", "401884687", "401884682"]);
        assert_eq!(games[0].name, "Played Copy", "the played copy wins the duplicate id");
        assert_eq!(games[1].name, "Bayern Munich at Borussia Mönchengladbach");
        let urls: Vec<String> = mock::http_requests().iter().map(|request| request.url().to_string()).collect();
        assert_eq!(
            urls,
            [
                format!("{BASE}/soccer/ger.1/teams/132/schedule"),
                format!("{BASE}/soccer/ger.1/teams/132/schedule?fixture=true"),
            ]
        );
        let totals: Vec<Option<std::time::Duration>> =
            mock::http_requests().iter().map(http::Request::total_timeout_value).collect();
        assert_eq!(totals, [Some(std::time::Duration::from_secs(2)), Some(std::time::Duration::from_secs(2))]);
    }

    #[test]
    fn a_soccer_season_fails_when_the_coming_answer_fails() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/soccer/ger.1/teams/132/schedule"),
            200,
            include_str!("../../../tests/fixtures/espn_team_season_soccer.json"),
        );
        mock::http_respond(http::Method::Get, &format!("{BASE}/soccer/ger.1/teams/132/schedule?fixture=true"), 503, "");
        let provider = Provider::new(BASE);
        assert_eq!(
            provider.team_season("ger.1", "132", &utc(), std::time::Duration::from_secs(2)),
            Err(Error::Http(client::Error::Status(503)))
        );
        assert_eq!(mock::http_requests().len(), 2, "each answer was asked once");
    }

    #[test]
    fn a_one_answer_season_carries_the_bye_week_and_sorts_by_start() {
        mock::reset();
        mock::http_respond(
            http::Method::Get,
            &format!("{BASE}/football/nfl/teams/8/schedule"),
            200,
            include_str!("../../../tests/fixtures/espn_team_season_nfl.json"),
        );
        let provider = Provider::new(BASE);
        let (games, bye_week) =
            provider.team_season("nfl", "8", &utc(), std::time::Duration::from_secs(2)).expect("the fake espn answers");
        assert_eq!(bye_week, Some(6));
        let ids: Vec<&str> = games.iter().map(|game| game.id.as_str()).collect();
        assert_eq!(ids, ["401872923", "401873020", "401873155"]);
        assert_eq!(games[0].status.state, StatusState::Final);
        assert_eq!(games[0].home.name, "Detroit Lions");
        assert_eq!(games[2].status.state, StatusState::Scheduled);
        assert_eq!(games[2].away.name, "New York Giants");
        assert_eq!(mock::http_requests().len(), 1, "a non-soccer season asks one answer");
    }
}
