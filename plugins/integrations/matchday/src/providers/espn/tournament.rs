//! Race-weekend and tournament parsing: one event per grand prix, one event per
//! tournament.
//!
//! A race weekend is one ESPN event with one competition per session (practice,
//! qualifying, sprint, race). Each session carries its own start time and its
//! ordered driver list; a session that has run ranks its drivers by position and
//! a scheduled one by its grid. The event's status comes from the last session,
//! because ESPN's top-level status turns final as soon as the first practice
//! ends.
//!
//! A tournament without sessions (golf, a single-entry event) carries a
//! placeholder competitor: the event itself.

use crate::{
    model::{Event, RacingResult, RacingSession, Team},
    providers::espn::{parse, PROVIDER},
    time,
};
use serde_json::Value;
use std::collections::HashSet;

/// The session a competition's `type` block names, as its canonical code and
/// display name.
fn session_info(type_data: Option<&Value>) -> (&'static str, &'static str) {
    let abbreviation =
        type_data.map_or_else(String::new, |type_data| parse::text(type_data, "abbreviation").to_ascii_lowercase());
    match abbreviation.as_str() {
        "fp1" | "p1" => ("fp1", "Practice 1"),
        "fp2" | "p2" => ("fp2", "Practice 2"),
        "fp3" | "p3" => ("fp3", "Practice 3"),
        "pr" | "practice" | "warmup" => ("practice", "Practice"),
        "ss" | "sq" | "sprint qualifying" | "sprint shootout" => ("sprint_qualifying", "Sprint Qualifying"),
        "sr" | "sprint race" | "sprint" => ("sprint", "Sprint"),
        "q1" | "q2" | "q3" | "qual" | "qualifying" => ("qualifying", "Qualifying"),
        // A single competition with no type is a race: ESPN serves NASCAR's
        // race this way, and a race is at worst the weekend's clincher.
        _ => ("race", "Race"),
    }
}

/// Every race weekend of a scoreboard payload, in payload order.
///
/// A weekend that ESPN lists twice keeps one entry per id.
#[must_use]
pub fn racing_events(payload: &Value, league: &str, sport: &str) -> Vec<Event> {
    let Some(list) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| racing_event(entry, league, sport))
        .filter(|event| seen.insert(event.id.clone()))
        .collect()
}

/// One race weekend, or `None` when the payload lacks what a weekend needs.
#[must_use]
pub fn racing_event(payload: &Value, league: &str, sport: &str) -> Option<Event> {
    let id = parse::non_empty(payload, "id")?;
    let start_unix = parse::non_empty(payload, "date").and_then(|date| time::rfc3339_unix(&date))?;
    let name = parse::text(payload, "name");
    let short_name = parse::non_empty(payload, "shortName").unwrap_or_else(|| name.clone());
    let placeholder = placeholder_team(&format!("event_{id}"), &name, &short_name, league, sport);
    let circuit_name = payload.get("circuit").and_then(|circuit| parse::non_empty(circuit, "fullName"));
    let mut sessions: Vec<RacingSession> = payload
        .get("competitions")
        .and_then(Value::as_array)
        .map(|competitions| competitions.iter().filter_map(session).collect())
        .unwrap_or_default();
    sessions.sort_by_key(|session| session.start_unix);

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name,
        short_name,
        start_unix,
        home: placeholder.clone(),
        away: placeholder,
        status: parse::status(last_session_status(payload)),
        venue: parse::venue(payload.get("circuit")),
        circuit_name,
        sessions,
        ..Event::default()
    })
}

/// The status of the last session, which says whether the weekend is over.
fn last_session_status(payload: &Value) -> Option<&Value> {
    let last = payload
        .get("competitions")
        .and_then(Value::as_array)
        .and_then(|competitions| competitions.iter().max_by_key(|competition| parse::text(competition, "date")));
    last.and_then(|competition| competition.get("status")).or_else(|| payload.get("status"))
}

/// One session of a weekend, or `None` when it carries no start time.
fn session(competition: &Value) -> Option<RacingSession> {
    let start_unix = parse::non_empty(competition, "date").and_then(|date| time::rfc3339_unix(&date))?;
    let (code, name) = session_info(competition.get("type"));
    let finished = competition.get("status").and_then(|status| status.pointer("/type/state")).and_then(Value::as_str)
        == Some("post");
    let results = competition
        .get("competitors")
        .and_then(Value::as_array)
        .map(|competitors| competitors.iter().filter_map(|competitor| result(competitor, finished)).collect())
        .unwrap_or_default();
    Some(RacingSession { code: code.to_string(), name: name.to_string(), start_unix, results })
}

/// One driver's slot in a session. A finished session ranks by position, a
/// scheduled one by grid slot.
fn result(competitor: &Value, finished: bool) -> Option<RacingResult> {
    let athlete = competitor.get("athlete").unwrap_or(competitor);
    let driver_name = parse::non_empty(athlete, "fullName").or_else(|| parse::non_empty(athlete, "displayName"))?;
    let order = parse::number(competitor.get("order"));
    let statistics = competitor.get("statistics").and_then(Value::as_array);
    Some(RacingResult {
        driver_name,
        position: if finished { order } else { None },
        grid_position: if finished { None } else { order },
        points: statistics.and_then(|statistics| points_stat(statistics)),
        fastest_lap: statistics.is_some_and(|statistics| has_fastest_lap(statistics)),
        status: finished.then(|| "Finished".to_string()),
        ..RacingResult::default()
    })
}

/// The championship points of a competitor, as the provider writes them: the
/// display text when the stat carries one, else the number.
fn points_stat(statistics: &[Value]) -> Option<String> {
    statistics.iter().find_map(|stat| {
        let name = parse::text(stat, "name").to_ascii_lowercase();
        if !name.contains("points") {
            return None;
        }
        parse::non_empty(stat, "displayValue")
            .or_else(|| parse::decimal(stat.get("value")).map(|points| points.to_string()))
    })
}

/// Whether a competitor holds a fastest-lap flag.
fn has_fastest_lap(statistics: &[Value]) -> bool {
    statistics.iter().any(|stat| {
        parse::text(stat, "name").to_ascii_lowercase().contains("fastestlap")
            && stat.get("value").and_then(Value::as_bool).unwrap_or(false)
    })
}

/// Every tournament (a single-entry event without sessions) of a scoreboard
/// payload, in payload order.
#[must_use]
pub fn tournament_events(payload: &Value, league: &str, sport: &str) -> Vec<Event> {
    let Some(list) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| tournament_event(entry, league, sport))
        .filter(|event| seen.insert(event.id.clone()))
        .collect()
}

/// One tournament event, or `None` when the payload lacks what an event needs.
#[must_use]
pub fn tournament_event(payload: &Value, league: &str, sport: &str) -> Option<Event> {
    let id = parse::non_empty(payload, "id")?;
    let start_unix = parse::non_empty(payload, "date").and_then(|date| time::rfc3339_unix(&date))?;
    let name = parse::text(payload, "name");
    let short_name = parse::non_empty(payload, "shortName").unwrap_or_else(|| name.clone());
    let placeholder = placeholder_team(&format!("tournament_{id}"), &name, &short_name, league, sport);

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name,
        short_name,
        start_unix,
        home: placeholder.clone(),
        away: placeholder,
        status: parse::status(payload.get("status")),
        venue: parse::venue(payload.pointer("/competitions/0/venue")),
        ..Event::default()
    })
}

/// The placeholder competitor that stands for the event itself.
fn placeholder_team(id: &str, name: &str, short_name: &str, league: &str, sport: &str) -> Team {
    Team {
        id: id.to_string(),
        provider: PROVIDER.to_string(),
        name: name.to_string(),
        short_name: short_name.chars().take(20).collect(),
        abbreviation: tournament_abbrev(name),
        league: league.to_string(),
        sport: sport.to_string(),
        ..Team::default()
    }
}

/// Initials of the significant words of a name, or its first letters when it is
/// one word.
fn tournament_abbrev(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().filter(|word| word.chars().count() > 2).collect();
    if words.len() >= 2 {
        words.iter().take(4).filter_map(|word| word.chars().next()).flat_map(char::to_uppercase).collect()
    } else {
        name.chars().take(6).collect::<String>().to_uppercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        matching::{
            detection::DetectionKeywords,
            matcher::{MatcherConfig, StreamMatchCache, StreamMatcher},
            result::MatchMethod,
        },
        model::{StatusState, Venue},
    };
    use chrono::NaiveDate;
    use chrono_tz::UTC;
    use serde_json::json;
    use std::collections::BTreeMap;

    const SCOREBOARD_F1: &str = include_str!("../../../tests/fixtures/espn_scoreboard_f1.json");

    fn parsed(source: &str) -> Vec<Event> {
        let payload: Value = serde_json::from_str(source).expect("the fixture is json");
        racing_events(&payload, "f1", "racing")
    }

    #[test]
    fn a_race_weekend_carries_its_sessions_circuit_and_placeholder_team() {
        let weekends = parsed(SCOREBOARD_F1);
        assert_eq!(weekends.len(), 1);
        let weekend = &weekends[0];
        assert_eq!(weekend.id, "600041201");
        assert_eq!(weekend.league, "f1");
        assert_eq!(weekend.sport, "racing");
        assert_eq!(weekend.name, "Abu Dhabi Grand Prix");
        assert_eq!(weekend.short_name, "Abu Dhabi GP");
        assert_eq!(weekend.start_unix, 1_733_662_800, "2024-12-08T13:00Z");
        assert_eq!(weekend.circuit_name.as_deref(), Some("Yas Marina Circuit"));
        assert_eq!(
            weekend.venue,
            Some(Venue {
                name: "Yas Marina Circuit".to_string(),
                city: Some("Abu Dhabi".to_string()),
                state: None,
                country: Some("United Arab Emirates".to_string()),
            })
        );
        assert_eq!(weekend.home.id, "event_600041201");
        assert_eq!(weekend.home.name, "Abu Dhabi Grand Prix");
        assert_eq!(weekend.home.short_name, "Abu Dhabi GP");
        assert_eq!(weekend.home.abbreviation, "ADGP");
        assert_eq!(weekend.home, weekend.away, "the placeholder is both sides");
        assert_eq!(weekend.home.provider, "espn");
        assert_eq!(weekend.status.state, StatusState::Final, "the last session is the race");
    }

    #[test]
    fn the_sessions_are_ordered_and_their_drivers_ranked_by_state() {
        let weekends = parsed(SCOREBOARD_F1);
        let weekend = &weekends[0];
        let codes: Vec<&str> = weekend.sessions.iter().map(|session| session.code.as_str()).collect();
        assert_eq!(codes, ["fp1", "qualifying", "race"]);
        let starts: Vec<i64> = weekend.sessions.iter().map(|session| session.start_unix).collect();
        assert_eq!(starts, [1_733_477_400, 1_733_580_000, 1_733_662_800]);

        let practice = &weekend.sessions[0];
        assert_eq!(practice.name, "Practice 1");
        assert_eq!(practice.results.len(), 2);
        assert_eq!(practice.results[0].driver_name, "Charles Leclerc");
        assert_eq!(practice.results[0].position, Some(1));
        assert_eq!(practice.results[0].grid_position, None, "a finished session ranks by position");
        assert_eq!(practice.results[0].status.as_deref(), Some("Finished"));
        assert_eq!(practice.results[0].points, None);

        let race = &weekend.sessions[2];
        assert_eq!(race.name, "Race");
        assert_eq!(race.results.len(), 3);
        assert_eq!(race.results[0].driver_name, "Lando Norris");
        assert_eq!(race.results[0].position, Some(1));
        assert_eq!(race.results[0].points.as_deref(), Some("25"));
        assert!(!race.results[0].fastest_lap);
        assert_eq!(race.results[2].driver_name, "Charles Leclerc");
        assert_eq!(race.results[2].position, Some(3));
        assert_eq!(race.results[2].points.as_deref(), Some("15"));
        assert!(race.results[2].fastest_lap);
        assert_eq!(race.results[2].team_name, None, "the payload names no constructor");
    }

    #[test]
    fn a_scheduled_session_ranks_its_drivers_by_grid_slot() {
        let payload = json!({"events": [{
            "id": "600000010",
            "name": "Monaco Grand Prix",
            "date": "2026-05-24T13:00Z",
            "competitions": [{
                "date": "2026-05-24T13:00Z",
                "type": {"abbreviation": "Race"},
                "status": {"type": {"state": "pre", "description": "Scheduled"}},
                "competitors": [
                    {"order": 1, "athlete": {"fullName": "Max Verstappen"}},
                    {"order": 2, "athlete": {"fullName": "Lando Norris"}}
                ]
            }]
        }]});
        let weekends = racing_events(&payload, "f1", "racing");
        assert_eq!(weekends.len(), 1);
        let session = &weekends[0].sessions[0];
        assert_eq!(session.code, "race");
        assert_eq!(session.results[0].position, None);
        assert_eq!(session.results[0].grid_position, Some(1));
        assert_eq!(session.results[0].status, None);
        assert_eq!(weekends[0].status.state, StatusState::Scheduled);
    }

    #[test]
    fn points_prefer_the_display_text_and_reject_a_non_finite_value() {
        let statistics = [
            json!({"name": "points", "value": 25.5, "displayValue": "25.5"}),
            json!({"name": "fastestLap", "value": true}),
        ];
        assert_eq!(points_stat(&statistics).as_deref(), Some("25.5"));
        assert_eq!(points_stat(&[json!({"name": "points", "value": "NaN"})]), None);
        assert_eq!(points_stat(&[json!({"name": "points", "value": 18})]).as_deref(), Some("18"));
        assert!(has_fastest_lap(&statistics));
        assert!(!has_fastest_lap(&[json!({"name": "points", "value": 18})]));
    }

    #[test]
    fn a_session_type_maps_to_its_canonical_code() {
        assert_eq!(session_info(Some(&json!({"abbreviation": "SQ"}))), ("sprint_qualifying", "Sprint Qualifying"));
        assert_eq!(session_info(Some(&json!({"abbreviation": "Sprint"}))), ("sprint", "Sprint"));
        assert_eq!(session_info(Some(&json!({"abbreviation": "Q3"}))), ("qualifying", "Qualifying"));
        assert_eq!(session_info(Some(&json!({"abbreviation": "Practice"}))), ("practice", "Practice"));
        assert_eq!(session_info(Some(&json!({"abbreviation": "FP2"}))), ("fp2", "Practice 2"));
        assert_eq!(session_info(Some(&json!({"abbreviation": "Race"}))), ("race", "Race"));
        assert_eq!(session_info(None), ("race", "Race"), "NASCAR's untyped competition is the race");
    }

    #[test]
    fn a_tournament_without_sessions_is_one_placeholder_event() {
        let payload = json!({"events": [{
            "id": "401.1",
            "name": "The Masters",
            "shortName": "Masters",
            "date": "2026-04-09T12:00Z",
            "status": {"type": {"state": "in", "description": "Round 1"}},
            "competitions": [{"venue": {"fullName": "Augusta National", "address": {"city": "Augusta", "state": "GA", "country": "USA"}}}]
        }]});
        let events = tournament_events(&payload, "masters", "golf");
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.id, "401.1");
        assert_eq!(event.home.id, "tournament_401.1");
        assert_eq!(event.home.abbreviation, "TM");
        assert_eq!(event.venue.as_ref().map(|venue| venue.name.as_str()), Some("Augusta National"));
        assert_eq!(event.status.state, StatusState::Live);
        assert!(event.sessions.is_empty());
    }

    #[test]
    fn a_payload_without_a_start_time_or_competitions_yields_nothing() {
        assert!(racing_events(&json!({}), "f1", "racing").is_empty());
        assert!(racing_events(&json!({"events": []}), "f1", "racing").is_empty());
        let payload = json!({"events": [
            {"id": "no-date", "name": "Race"},
            {"id": "bad-date", "name": "Race", "date": "tomorrow"},
        ]});
        assert!(racing_events(&payload, "f1", "racing").is_empty());
        let no_competitions = json!({"events": [
            {"id": "1", "name": "Race", "date": "2026-05-24T13:00Z"}
        ]});
        let weekends = racing_events(&no_competitions, "f1", "racing");
        assert_eq!(weekends.len(), 1);
        assert!(weekends[0].sessions.is_empty());
    }

    #[test]
    fn a_parsed_weekend_reaches_the_racing_matcher() {
        let weekends = parsed(SCOREBOARD_F1);
        let pool = BTreeMap::from([("f1".to_string(), weekends)]);
        let config = MatcherConfig { search_leagues: vec!["f1".to_string()], user_tz: UTC, ..MatcherConfig::default() };
        let mut matcher =
            StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), pool, StreamMatchCache::new());
        let target = NaiveDate::from_ymd_opt(2024, 12, 8).expect("the race day is a valid date");
        let outcomes = matcher.match_stream(1, "F1 Abu Dhabi GP Race", target);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].is_matched(), "{:?}", outcomes[0].failed_reason);
        assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("600041201"));
        assert_eq!(outcomes[0].match_method, Some(MatchMethod::Direct));
    }
}
