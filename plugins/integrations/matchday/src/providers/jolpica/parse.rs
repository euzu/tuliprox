//! Parsing of Jolpica-F1 (Ergast-compatible) JSON payloads into the plugin's
//! racing event model.

use crate::{
    model::{Event, RacingResult, RacingSession, Status, StatusState, Venue},
    providers::{id_text, jolpica::PROVIDER, non_empty, placeholder_team, text},
    time,
};
use serde_json::Value;
use std::collections::HashSet;

/// Seconds after the race start after which an F1 Grand Prix without fetched
/// results counts as final.
pub const STALE_LIVE_AFTER_SECS: i64 = 3 * 3600;

const SESSION_SPECS: [(&str, &str, &str); 6] = [
    ("FirstPractice", "fp1", "Practice 1"),
    ("SecondPractice", "fp2", "Practice 2"),
    ("ThirdPractice", "fp3", "Practice 3"),
    ("SprintQualifying", "sprint_qualifying", "Sprint Qualifying"),
    ("Sprint", "sprint", "Sprint"),
    ("Qualifying", "qualifying", "Qualifying"),
];

/// One parsed race weekend with the Jolpica-F1 identifiers needed for session
/// and roster follow-up requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaceEntry {
    pub season: i32,
    pub round: u32,
    pub has_sprint: bool,
    pub event: Event,
}

/// Every race weekend of a `<season>/races.json` payload, in payload order and
/// deduplicated by event id.
///
/// Returns an error when `MRData.RaceTable.Races` is absent or not an array;
/// a valid empty array returns `Ok(Vec::new())`.
pub fn races(payload: &Value, league: &str, sport: &str, now_unix: i64) -> Result<Vec<RaceEntry>, &'static str> {
    let Some(list) = payload.pointer("/MRData/RaceTable/Races").and_then(Value::as_array) else {
        return Err("missing or non-array MRData.RaceTable.Races");
    };
    let mut seen = HashSet::new();
    Ok(list
        .iter()
        .filter_map(|entry| race(entry, league, sport, now_unix))
        .filter(|entry| seen.insert(entry.event.id.clone()))
        .collect())
}

/// One race object from `RaceTable.Races`, or `None` when required fields are
/// absent.
#[must_use]
pub fn race(payload: &Value, league: &str, sport: &str, now_unix: i64) -> Option<RaceEntry> {
    let season = parse_i32(payload.get("season"))?;
    let round = parse_u32(payload.get("round"))?;
    let id = format!("jolpica-{season}-{round}");
    let (start_unix, time_tbd) = parse_date_time(payload)?;
    let name = text(payload, "raceName");
    if name.is_empty() {
        return None;
    }
    let short_name = shorten_race_name(&name);
    let placeholder = placeholder_team(&format!("event_{id}"), PROVIDER, &name, &short_name, league, sport);
    let circuit = payload.get("Circuit");
    let circuit_name = circuit.and_then(|value| non_empty(value, "circuitName"));
    let venue = parse_venue(circuit);

    let mut sessions = Vec::new();
    for (field, code, display) in SESSION_SPECS {
        if let Some(session_obj) = payload.get(field) {
            if let Some((session_start, _)) = parse_date_time(session_obj) {
                sessions.push(RacingSession {
                    code: code.to_string(),
                    name: display.to_string(),
                    start_unix: session_start,
                    results: Vec::new(),
                });
            }
        }
    }
    let has_sprint = payload.get("Sprint").is_some() || payload.get("SprintQualifying").is_some();
    sessions.push(RacingSession {
        code: "race".to_string(),
        name: "Race".to_string(),
        start_unix,
        results: Vec::new(),
    });
    sessions.sort_by_key(|session| session.start_unix);

    let state = if now_unix >= start_unix.saturating_add(STALE_LIVE_AFTER_SECS) {
        StatusState::Final
    } else if now_unix >= start_unix {
        StatusState::Live
    } else {
        StatusState::Scheduled
    };

    Some(RaceEntry {
        season,
        round,
        has_sprint,
        event: Event {
            id,
            league: league.to_string(),
            sport: sport.to_string(),
            name,
            short_name,
            start_unix,
            home: placeholder.clone(),
            away: placeholder,
            status: Status { state, ..Status::default() },
            venue,
            time_tbd,
            circuit_name,
            sessions,
            round_name: Some(format!("Round {round}")),
            ..Event::default()
        },
    })
}

/// Qualifying grid from `<season>/<round>/qualifying.json`.
#[must_use]
pub fn qualifying_results(payload: &Value) -> Vec<RacingResult> {
    let Some(list) = payload.pointer("/MRData/RaceTable/Races/0/QualifyingResults").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| {
            let driver_name = driver_name(entry.get("Driver")?)?;
            let position = parse_i64(entry.get("position"));
            Some(RacingResult {
                driver_name,
                team_name: entry.get("Constructor").and_then(|value| non_empty(value, "name")),
                position,
                grid_position: position,
                ..RacingResult::default()
            })
        })
        .collect()
}

/// Grand Prix race classification and race lap count from
/// `<season>/<round>/results.json`.
#[must_use]
pub fn race_results(payload: &Value) -> (Vec<RacingResult>, Option<i64>) {
    let Some(list) = payload.pointer("/MRData/RaceTable/Races/0/Results").and_then(Value::as_array) else {
        return (Vec::new(), None);
    };
    parse_classified_results(list)
}

/// Sprint classification from `<season>/<round>/sprint.json`.
#[must_use]
pub fn sprint_results(payload: &Value) -> Vec<RacingResult> {
    let Some(list) = payload.pointer("/MRData/RaceTable/Races/0/SprintResults").and_then(Value::as_array) else {
        return Vec::new();
    };
    parse_classified_results(list).0
}

/// Season driver and constructor roster from `<season>/driverstandings.json`,
/// with `position` left `None` so pre-race events do not report race results.
#[must_use]
pub fn driver_standings_roster(payload: &Value) -> Vec<RacingResult> {
    let Some(list) =
        payload.pointer("/MRData/StandingsTable/StandingsLists/0/DriverStandings").and_then(Value::as_array)
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| {
            let driver_name = driver_name(entry.get("Driver")?)?;
            let team_name = entry
                .get("Constructors")
                .and_then(Value::as_array)
                .and_then(|constructors| constructors.first())
                .and_then(|constructor| non_empty(constructor, "name"));
            Some(RacingResult { driver_name, team_name, ..RacingResult::default() })
        })
        .collect()
}

/// Stores `results` on the `qualifying` session when present and non-empty.
pub fn apply_qualifying(event: &mut Event, results: Vec<RacingResult>) {
    if results.is_empty() {
        return;
    }
    if let Some(session) = event.sessions.iter_mut().find(|session| session.code == "qualifying") {
        session.results = results;
    }
}

/// Stores `results` on the `sprint` session when present and non-empty.
pub fn apply_sprint(event: &mut Event, results: Vec<RacingResult>) {
    if results.is_empty() {
        return;
    }
    if let Some(session) = event.sessions.iter_mut().find(|session| session.code == "sprint") {
        session.results = results;
    }
}

/// Stores finished Grand Prix classification on the `race` session, sets
/// `race_laps`, and marks the event [`StatusState::Final`].
pub fn apply_race_results(event: &mut Event, results: Vec<RacingResult>, laps: Option<i64>) {
    if results.is_empty() {
        return;
    }
    if let Some(session) = event.sessions.iter_mut().find(|session| session.code == "race") {
        session.results = results;
    }
    if laps.is_some() {
        event.race_laps = laps;
    }
    event.status.state = StatusState::Final;
}

/// Populates the `race` session from the `qualifying` grid in-place when `race`
/// has no results yet, returning `true` when qualifying supplied the roster.
pub fn apply_qualifying_pre_race_roster(event: &mut Event) -> bool {
    let Some(qualifying) = event.sessions.iter().find(|session| session.code == "qualifying") else {
        return false;
    };
    if qualifying.results.is_empty() {
        return false;
    }
    let roster: Vec<RacingResult> = qualifying
        .results
        .iter()
        .map(|entry| RacingResult {
            driver_name: entry.driver_name.clone(),
            team_name: entry.team_name.clone(),
            position: None,
            grid_position: entry.grid_position.or(entry.position),
            points: None,
            fastest_lap: false,
            status: None,
        })
        .collect();
    let Some(race_session) = event.sessions.iter_mut().find(|session| session.code == "race") else {
        return false;
    };
    if !race_session.results.is_empty() {
        return false;
    }
    race_session.results = roster;
    true
}

/// Populates the `race` session with a pre-race driver/constructor roster when it
/// has no results yet, clearing finishing fields so `{race_winner}`, `{podium}`,
/// `{results}` and `{fastest_lap_driver}` stay empty before the race finishes.
pub fn apply_pre_race_roster(event: &mut Event, roster: &[RacingResult]) {
    if roster.is_empty() {
        return;
    }
    let Some(race_session) = event.sessions.iter_mut().find(|session| session.code == "race") else {
        return;
    };
    if !race_session.results.is_empty() {
        return;
    }
    race_session.results = roster
        .iter()
        .map(|entry| RacingResult {
            driver_name: entry.driver_name.clone(),
            team_name: entry.team_name.clone(),
            position: None,
            grid_position: entry.grid_position,
            points: None,
            fastest_lap: false,
            status: None,
        })
        .collect();
}

fn parse_classified_results(list: &[Value]) -> (Vec<RacingResult>, Option<i64>) {
    let mut results = Vec::with_capacity(list.len());
    let mut max_laps: Option<i64> = None;
    for entry in list {
        let Some(driver) = entry.get("Driver") else {
            continue;
        };
        let Some(driver_name) = driver_name(driver) else {
            continue;
        };
        if let Some(laps) = parse_i64(entry.get("laps")).filter(|&count| count > 0) {
            max_laps = Some(max_laps.map_or(laps, |current| current.max(laps)));
        }
        let fastest_lap = entry.pointer("/FastestLap/rank").and_then(id_text).is_some_and(|rank| rank == "1");
        results.push(RacingResult {
            driver_name,
            team_name: entry.get("Constructor").and_then(|value| non_empty(value, "name")),
            position: parse_i64(entry.get("position")),
            grid_position: parse_i64(entry.get("grid")).filter(|&grid| grid > 0),
            points: entry.get("points").and_then(id_text),
            fastest_lap,
            status: non_empty(entry, "status"),
        });
    }
    (results, max_laps)
}

fn driver_name(driver: &Value) -> Option<String> {
    let given = text(driver, "givenName");
    let family = text(driver, "familyName");
    let full = match (given.is_empty(), family.is_empty()) {
        (false, false) => format!("{given} {family}"),
        (false, true) => given,
        (true, false) => family,
        (true, true) => non_empty(driver, "code")?,
    };
    Some(full)
}

fn parse_date_time(value: &Value) -> Option<(i64, bool)> {
    let date = non_empty(value, "date")?;
    match non_empty(value, "time") {
        Some(raw_time) => {
            let timestamp = format!("{date}T{raw_time}");
            time::rfc3339_unix(&timestamp).map(|unix| (unix, false))
        }
        None => {
            let timestamp = format!("{date}T12:00:00Z");
            time::rfc3339_unix(&timestamp).map(|unix| (unix, true))
        }
    }
}

fn parse_venue(circuit: Option<&Value>) -> Option<Venue> {
    let circuit = circuit?;
    let name = text(circuit, "circuitName");
    let location = circuit.get("Location");
    let city = location.and_then(|value| non_empty(value, "locality"));
    let country = location.and_then(|value| non_empty(value, "country"));
    if name.is_empty() && city.is_none() && country.is_none() {
        return None;
    }
    Some(Venue { name, city, state: None, country })
}

fn shorten_race_name(name: &str) -> String {
    name.strip_suffix(" Grand Prix").map_or_else(|| name.to_string(), |prefix| format!("{prefix} GP"))
}

fn parse_i32(value: Option<&Value>) -> Option<i32> {
    let value = value?;
    value.as_i64().and_then(|number| i32::try_from(number).ok()).or_else(|| value.as_str()?.trim().parse().ok())
}

fn parse_u32(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    value.as_u64().and_then(|number| u32::try_from(number).ok()).or_else(|| value.as_str()?.trim().parse().ok())
}

fn parse_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        variables::motorsports,
    };
    use serde_json::json;

    const RACES_2026: &str = include_str!("../../../tests/fixtures/jolpica_races_2026.json");
    const QUALIFYING_1: &str = include_str!("../../../tests/fixtures/jolpica_qualifying_2026_1.json");
    const RESULTS_1: &str = include_str!("../../../tests/fixtures/jolpica_results_2026_1.json");
    const SPRINT_2: &str = include_str!("../../../tests/fixtures/jolpica_sprint_2026_2.json");
    const STANDINGS_2026: &str = include_str!("../../../tests/fixtures/jolpica_driverstandings_2026.json");

    #[test]
    fn races_fixture_parses_sessions_venues_and_sprint_flag() {
        let payload: Value = serde_json::from_str(RACES_2026).expect("fixture parses");
        // Between Australian GP (2026-03-08) and Chinese GP (2026-03-15): 2026-03-10T12:00:00Z.
        let now = time::rfc3339_unix("2026-03-10T12:00:00Z").unwrap();
        let parsed = races(&payload, "f1-jolpica", "racing", now).expect("fixture parses");
        assert_eq!(parsed.len(), 3);

        let r1 = &parsed[0];
        assert_eq!(r1.season, 2026);
        assert_eq!(r1.round, 1);
        assert!(!r1.has_sprint);
        assert_eq!(r1.event.id, "jolpica-2026-1");
        assert_eq!(r1.event.league, "f1-jolpica");
        assert_eq!(r1.event.sport, "racing");
        assert_eq!(r1.event.name, "Australian Grand Prix");
        assert_eq!(r1.event.short_name, "Australian GP");
        assert_eq!(r1.event.circuit_name.as_deref(), Some("Albert Park Grand Prix Circuit"));
        assert_eq!(r1.event.round_name.as_deref(), Some("Round 1"));
        assert_eq!(r1.event.status.state, StatusState::Final);
        assert_eq!(r1.event.home.provider, "jolpica");
        assert_eq!(
            r1.event.venue,
            Some(Venue {
                name: "Albert Park Grand Prix Circuit".to_string(),
                city: Some("Melbourne".to_string()),
                state: None,
                country: Some("Australia".to_string()),
            })
        );
        let codes: Vec<&str> = r1.event.sessions.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(codes, ["fp1", "fp2", "fp3", "qualifying", "race"]);

        let r2 = &parsed[1];
        assert!(r2.has_sprint);
        assert_eq!(r2.event.status.state, StatusState::Scheduled);
        let sprint_codes: Vec<&str> = r2.event.sessions.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(sprint_codes, ["fp1", "sprint_qualifying", "sprint", "qualifying", "race"]);
    }

    #[test]
    fn qualifying_results_sprint_and_motorsports_templates_work_together() {
        let races_doc: Value = serde_json::from_str(RACES_2026).expect("races");
        let qual_doc: Value = serde_json::from_str(QUALIFYING_1).expect("qual");
        let res_doc: Value = serde_json::from_str(RESULTS_1).expect("results");
        let sprint_doc: Value = serde_json::from_str(SPRINT_2).expect("sprint");
        let standings_doc: Value = serde_json::from_str(STANDINGS_2026).expect("standings");

        let mut parsed = races(&races_doc, "f1-jolpica", "racing", 0).expect("fixture parses");
        let r1 = &mut parsed[0].event;
        assert_eq!(r1.status.state, StatusState::Scheduled);

        // Pre-race roster keeps winner/podium/results empty while providing drivers & teams.
        let roster = driver_standings_roster(&standings_doc);
        assert_eq!(roster.len(), 4);
        assert_eq!(roster[0].driver_name, "Andrea Kimi Antonelli");
        assert_eq!(roster[0].team_name.as_deref(), Some("Mercedes"));
        apply_pre_race_roster(r1, &roster);

        let s = RenderSettings::default();
        let ctx = TemplateContext::empty();
        let pre_game = Some(GameContext::event(r1.clone()));
        assert_eq!(motorsports::race_winner(&ctx, pre_game.as_ref(), &s), "");
        assert_eq!(motorsports::podium(&ctx, pre_game.as_ref(), &s), "");
        assert_eq!(motorsports::results(&ctx, pre_game.as_ref(), &s), "");
        assert_eq!(motorsports::fastest_lap_driver(&ctx, pre_game.as_ref(), &s), "");

        apply_qualifying(r1, qualifying_results(&qual_doc));
        let (race_res, laps) = race_results(&res_doc);
        assert_eq!(laps, Some(58));
        apply_race_results(r1, race_res, laps);
        assert_eq!(r1.status.state, StatusState::Final);

        let finished_game = Some(GameContext::event(r1.clone()));
        assert_eq!(motorsports::pole_position(&ctx, finished_game.as_ref(), &s), "George Russell");
        assert_eq!(motorsports::pole_team(&ctx, finished_game.as_ref(), &s), "Mercedes");
        assert_eq!(motorsports::race_winner(&ctx, finished_game.as_ref(), &s), "George Russell");
        assert_eq!(
            motorsports::podium(&ctx, finished_game.as_ref(), &s),
            "1. George Russell, 2. Andrea Kimi Antonelli, 3. Charles Leclerc"
        );
        assert_eq!(motorsports::fastest_lap_driver(&ctx, finished_game.as_ref(), &s), "Max Verstappen");
        assert_eq!(motorsports::race_laps(&ctx, finished_game.as_ref(), &s), "58");
        assert!(motorsports::grid(&ctx, finished_game.as_ref(), &s).contains("1. George Russell (Mercedes)"));

        let sprint_res = sprint_results(&sprint_doc);
        assert_eq!(sprint_res.len(), 3);
        assert_eq!(sprint_res[0].driver_name, "George Russell");
        apply_sprint(&mut parsed[1].event, sprint_res);
        let sprint_session = parsed[1].event.sessions.iter().find(|session| session.code == "sprint").unwrap();
        assert_eq!(sprint_session.results.len(), 3);
    }

    #[test]
    fn missing_time_marks_time_tbd_and_pitlane_grid_zero_maps_to_none() {
        let payload = json!({
            "MRData": {
                "RaceTable": {
                    "Races": [{
                        "season": "2026",
                        "round": "5",
                        "raceName": "Miami Grand Prix",
                        "date": "2026-05-03",
                        "Results": [{
                            "position": "10",
                            "grid": "0",
                            "laps": "57",
                            "points": "1",
                            "status": "Finished",
                            "Driver": { "givenName": "Alex", "familyName": "Albon" },
                            "Constructor": { "name": "Williams" },
                            "FastestLap": { "rank": 1 }
                        }]
                    }]
                }
            }
        });
        let parsed = races(&payload, "f1-jolpica", "racing", 0).expect("fixture parses");
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].event.time_tbd);
        assert_eq!(parsed[0].event.start_unix, time::rfc3339_unix("2026-05-03T12:00:00Z").unwrap());
        let (res, laps) = race_results(&payload);
        assert_eq!(laps, Some(57));
        assert_eq!(res[0].grid_position, None);
        assert!(res[0].fastest_lap);
    }

    #[test]
    fn races_rejects_missing_or_non_array_and_accepts_empty_array() {
        assert!(races(&json!({}), "f1-jolpica", "racing", 0).is_err());
        assert!(races(&json!({"MRData": {"RaceTable": {}}}), "f1-jolpica", "racing", 0).is_err());
        assert!(races(&json!({"MRData": {"RaceTable": {"Races": null}}}), "f1-jolpica", "racing", 0).is_err());
        assert!(races(&json!({"MRData": {"RaceTable": {"Races": {}}}}), "f1-jolpica", "racing", 0).is_err());
        assert_eq!(races(&json!({"MRData": {"RaceTable": {"Races": []}}}), "f1-jolpica", "racing", 0), Ok(Vec::new()));
    }
}
