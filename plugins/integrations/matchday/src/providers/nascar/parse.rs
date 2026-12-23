//! Parsing of NASCAR `race_list_basic.json` payloads into racing events.

use crate::{
    model::{Broadcast, Event, RacingSession, Status, StatusState, Venue},
    providers::{id_text, nascar::PROVIDER, non_empty, placeholder_team, text},
    time,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Seconds after the start of the last session after which a NASCAR weekend
/// counts as final; the feed has no results that would say so.
pub const STALE_LIVE_AFTER_SECS: i64 = 3 * 3600;

const RUN_PRACTICE: i64 = 1;
const RUN_QUALIFYING: i64 = 2;
const RUN_RACE: i64 = 3;

/// Every race of one season payload, in payload order and deduplicated by
/// race id. The Cup payload is a plain list; the other series answer an
/// object keyed by `series_2` / `series_3`.
#[must_use]
pub fn events(payload: &Value, series: &str, league: &str, sport: &str, now_unix: i64) -> Vec<Event> {
    let Some(list) = payload.pointer(list_pointer(payload, series)).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| event(entry, league, sport, now_unix))
        .filter(|item| seen.insert(item.id.clone()))
        .collect()
}

/// One race of a race-list array, or `None` when required fields are absent.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str, now_unix: i64) -> Option<Event> {
    if !payload.is_object() {
        return None;
    }
    let raw_id = payload.get("race_id").and_then(id_text)?;
    let id = format!("nascar-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;
    let name = non_empty(payload, "race_name")?;
    let track = text(payload, "track_name");

    let mut sessions = Vec::new();
    if let Some(schedule) = payload.get("schedule").and_then(Value::as_array) {
        for entry in schedule {
            let Some(session) = session(entry) else {
                continue;
            };
            sessions.push(session);
        }
    }
    if sessions.is_empty() {
        return None;
    }
    sessions.sort_by_key(|session| session.start_unix);
    // Two sessions can carry the same generic code (two unnamed practices);
    // the later ones get a numbered code so each session stays its own segment.
    let mut code_counts: HashMap<String, usize> = HashMap::new();
    for session in &mut sessions {
        let count = code_counts.entry(session.code.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            session.code = format!("{}{}", session.code, *count);
        }
    }
    let start_unix = sessions.first().map_or(0, |session| session.start_unix);
    let last_start_unix = sessions.last().map_or(start_unix, |session| session.start_unix);

    let placeholder = placeholder_team(&format!("event_{id}"), PROVIDER, &name, &name, league, sport);
    let venue = (!track.is_empty()).then(|| Venue { name: track.clone(), ..Venue::default() });
    let broadcaster = non_empty(payload, "television_broadcaster");
    let state = if now_unix >= last_start_unix.saturating_add(STALE_LIVE_AFTER_SECS) {
        StatusState::Final
    } else if now_unix >= start_unix {
        StatusState::Live
    } else {
        StatusState::Scheduled
    };

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name: name.clone(),
        short_name: name,
        start_unix,
        home: placeholder.clone(),
        away: placeholder,
        status: Status { state, ..Status::default() },
        venue,
        broadcasts: broadcaster.map(|name| Broadcast { name, market: None }).into_iter().collect(),
        circuit_name: (!track.is_empty()).then_some(track),
        sessions,
        race_laps: parse_i64(payload.get("scheduled_laps")).filter(|&laps| laps > 0),
        race_distance_miles: distance_text(payload.get("scheduled_distance")),
        stage_laps: stage_laps(payload),
        ..Event::default()
    })
}

/// Where the race list of `series` stands in `payload`; the empty pointer is
/// the payload itself.
pub fn list_pointer(payload: &Value, series: &str) -> &'static str {
    match series.trim() {
        "2" => "/series_2",
        "3" => "/series_3",
        _ if payload.is_object() => "/series_1",
        _ => "",
    }
}

/// One session of a race weekend. A called-off one gives none: its new date
/// is an entry of its own.
fn session(entry: &Value) -> Option<RacingSession> {
    if !entry.is_object() {
        return None;
    }
    let notes = text(entry, "notes").to_ascii_lowercase();
    if ["postponed", "canceled", "cancelled"].iter().any(|word| notes.starts_with(word)) {
        return None;
    }
    let run_type = parse_i64(entry.get("run_type"))?;
    if run_type != RUN_PRACTICE && run_type != RUN_QUALIFYING && run_type != RUN_RACE {
        return None;
    }
    let start_unix = time::rfc3339_unix(&non_empty(entry, "start_time_utc")?)?;
    let event_name = text(entry, "event_name");
    let (code, name) = session_code_and_name(&event_name, run_type);
    Some(RacingSession { code: code.to_string(), name, start_unix, results: Vec::new() })
}

fn session_code_and_name(event_name: &str, run_type: i64) -> (&'static str, String) {
    if run_type == RUN_RACE {
        return ("race", "Race".to_string());
    }
    if run_type == RUN_QUALIFYING {
        return ("qualifying", if event_name.is_empty() { "Qualifying".to_string() } else { event_name.to_string() });
    }
    let lower = event_name.to_ascii_lowercase();
    if lower.contains("practice 1") || lower.contains("first practice") {
        ("fp1", "Practice 1".to_string())
    } else if lower.contains("practice 2") || lower.contains("second practice") {
        ("fp2", "Practice 2".to_string())
    } else if lower.contains("practice 3") || lower.contains("third practice") {
        ("fp3", "Practice 3".to_string())
    } else if lower.contains("practice 4") {
        ("fp4", "Practice 4".to_string())
    } else {
        ("practice", if event_name.is_empty() { "Practice".to_string() } else { event_name.to_string() })
    }
}

fn stage_laps(payload: &Value) -> Vec<i64> {
    ["stage_1_laps", "stage_2_laps", "stage_3_laps"]
        .iter()
        .filter_map(|key| parse_i64(payload.get(*key)))
        .filter(|&laps| laps > 0)
        .collect()
}

fn distance_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    value.as_number().map(ToString::to_string)
}

fn parse_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUP: &str = include_str!("../../../tests/fixtures/nascar_cup.json");
    const SHARED: &str = include_str!("../../../tests/fixtures/nascar_shared.json");

    #[test]
    fn cup_fixture_parses_sessions_segments_and_race_facts() {
        let payload: Value = serde_json::from_str(CUP).expect("fixture parses");
        // Before the weekend starts.
        let now = time::rfc3339_unix("2026-01-01T00:00:00Z").unwrap();
        let parsed = events(&payload, "1", "nascar-cup", "racing", now);
        assert_eq!(parsed.len(), 1, "the nameless race and the session-less race are skipped");

        let race = &parsed[0];
        assert_eq!(race.id, "nascar-5593");
        assert_eq!(race.league, "nascar-cup");
        assert_eq!(race.sport, "racing");
        assert_eq!(race.name, "Cook Out Clash at Bowman Gray");
        assert_eq!(race.start_unix, time::rfc3339_unix("2026-02-01T19:00:00Z").unwrap());
        assert_eq!(race.status.state, StatusState::Scheduled);
        assert_eq!(race.home.provider, "nascar");
        assert_eq!(race.home.id, "event_nascar-5593");
        assert_eq!(race.circuit_name.as_deref(), Some("Bowman Gray Stadium"));
        assert_eq!(race.venue, Some(Venue { name: "Bowman Gray Stadium".to_string(), ..Venue::default() }));
        assert_eq!(race.broadcasts, [Broadcast { name: "FOX".to_string(), market: None }]);
        assert_eq!(race.race_laps, Some(200));
        assert_eq!(race.race_distance_miles.as_deref(), Some("50.6"));
        assert_eq!(race.stage_laps, [50, 50, 100]);

        let codes: Vec<&str> = race.sessions.iter().map(|session| session.code.as_str()).collect();
        assert_eq!(codes, ["fp1", "qualifying", "race"], "logistics and broken entries are skipped");
        assert_eq!(race.sessions[1].name, "Qualifying Race 1");
        assert!(race.sessions.iter().all(|session| session.results.is_empty()));
    }

    #[test]
    fn shared_fixture_reads_each_series_key() {
        let payload: Value = serde_json::from_str(SHARED).expect("fixture parses");
        let now = 0;
        let xfinity = events(&payload, "2", "nascar-xfinity", "racing", now);
        assert_eq!(xfinity.len(), 1);
        assert_eq!(xfinity[0].league, "nascar-xfinity");
        assert_eq!(xfinity[0].race_laps, Some(163));
        assert_eq!(xfinity[0].race_distance_miles.as_deref(), Some("251.5"));
        assert_eq!(xfinity[0].stage_laps, [163], "zero stages drop out");
        assert_eq!(xfinity[0].broadcasts, Vec::<Broadcast>::new());
        let codes: Vec<&str> = xfinity[0].sessions.iter().map(|session| session.code.as_str()).collect();
        assert_eq!(codes, ["practice", "qualifying", "race"]);

        let truck = events(&payload, "3", "nascar-truck", "racing", now);
        assert_eq!(truck.len(), 1);
        assert_eq!(truck[0].name, "Slim Jim 200");
        assert_eq!(truck[0].stage_laps, Vec::<i64>::new());
    }

    #[test]
    fn status_follows_the_clock_and_broken_payloads_give_no_events() {
        let payload: Value = serde_json::from_str(CUP).expect("fixture parses");
        let start = time::rfc3339_unix("2026-02-01T19:00:00Z").unwrap();
        let at_start = events(&payload, "1", "nascar-cup", "racing", start);
        assert_eq!(at_start[0].status.state, StatusState::Live);
        let race_start = time::rfc3339_unix("2026-02-02T01:00:00Z").unwrap();
        let before_race = events(&payload, "1", "nascar-cup", "racing", race_start - 1);
        assert_eq!(before_race[0].status.state, StatusState::Live, "practice is over, the race is still to come");
        let late = events(&payload, "1", "nascar-cup", "racing", race_start + STALE_LIVE_AFTER_SECS);
        assert_eq!(late[0].status.state, StatusState::Final);

        assert_eq!(events(&serde_json::json!({}), "1", "nascar-cup", "racing", 0), Vec::<Event>::new());
        assert_eq!(events(&serde_json::json!([]), "1", "nascar-cup", "racing", 0), Vec::<Event>::new());
        assert_eq!(
            events(&serde_json::json!({"series_2": null}), "2", "nascar-xfinity", "racing", 0),
            Vec::<Event>::new()
        );
        assert_eq!(events(&serde_json::json!("text"), "1", "nascar-cup", "racing", 0), Vec::<Event>::new());

        // Wrong-typed fields skip the race instead of panicking.
        let broken = serde_json::json!([{
            "race_id": "x/y", "race_name": "Slash Race",
            "schedule": [{ "event_name": "Race", "start_time_utc": "2026-02-01T19:00:00", "run_type": 3 }]
        }, null, 42]);
        assert_eq!(
            events(&broken, "1", "nascar-cup", "racing", 0),
            Vec::<Event>::new(),
            "an id with a slash is refused"
        );
    }

    #[test]
    fn a_postponed_race_counts_with_its_new_date_only() {
        let race = serde_json::json!({
            "race_id": 5677,
            "race_name": "Truck Race",
            "schedule": [
                { "event_name": "Practice", "notes": "Canceled", "start_time_utc": "2026-05-22T19:30:00", "run_type": 1 },
                { "event_name": "Race", "notes": "Postponed", "start_time_utc": "2026-05-22T23:00:00", "run_type": 3 },
                { "event_name": "Race", "notes": "Postponed", "start_time_utc": "2026-05-24T01:00:00", "run_type": 3 },
                { "event_name": "Race", "notes": "Stages 30/60", "start_time_utc": "2026-05-24T14:00:00", "run_type": 3 }
            ]
        });
        let parsed = event(&race, "nascar-truck", "racing", 0).expect("the race parses");
        let expected = time::rfc3339_unix("2026-05-24T14:00:00Z").expect("time");
        assert_eq!(parsed.sessions.len(), 1);
        assert_eq!((parsed.start_unix, parsed.sessions[0].start_unix), (expected, expected));
    }

    #[test]
    fn two_unnamed_practices_get_distinct_codes() {
        let race = serde_json::json!({
            "race_id": 5678,
            "race_name": "Cup Race",
            "schedule": [
                { "event_name": "Practice", "start_time_utc": "2026-05-22T19:30:00", "run_type": 1 },
                { "event_name": "Practice", "start_time_utc": "2026-05-23T19:30:00", "run_type": 1 },
                { "event_name": "Qualifying", "start_time_utc": "2026-05-23T21:00:00", "run_type": 2 },
                { "event_name": "Race", "start_time_utc": "2026-05-24T19:00:00", "run_type": 3 }
            ]
        });
        let parsed = event(&race, "nascar-cup", "racing", 0).expect("the race parses");
        let codes: Vec<&str> = parsed.sessions.iter().map(|session| session.code.as_str()).collect();
        assert_eq!(codes, ["practice", "practice2", "qualifying", "race"]);
    }
}
