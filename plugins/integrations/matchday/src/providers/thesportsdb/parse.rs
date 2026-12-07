//! Parsing of TheSportsDB `eventsday.php`, `eventsround.php` and
//! `search_all_teams.php` JSON payloads into the plugin's model.

use crate::{
    model::{Event, Status, StatusState, Team, Venue},
    providers::{id_text, non_empty, text, thesportsdb::PROVIDER},
    time,
};
use chrono::NaiveDate;
use chrono_tz::Tz;
use serde_json::Value;
use std::collections::HashSet;

/// One parsed TheSportsDB event paired with its raw `strSeason` and `dateEvent`
/// metadata, which [`Event`] does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEvent {
    pub event: Event,
    pub season: Option<String>,
    pub date_event: Option<NaiveDate>,
}

/// Every event of an `eventsday.php` or `eventsround.php` payload with its raw
/// `strSeason` and `dateEvent` metadata, in payload order and deduplicated by
/// event id. `{"events": null}` returns an empty list.
#[must_use]
pub fn events_with_meta(payload: &Value, league: &str, sport: &str, tz: &Tz) -> Vec<ParsedEvent> {
    let Some(list) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| event_with_meta(entry, league, sport, tz))
        .filter(|item| seen.insert(item.event.id.clone()))
        .collect()
}

/// Every event of an `eventsday.php` or `eventsround.php` payload, in payload
/// order and deduplicated by event id. `{"events": null}` returns an empty list.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str, tz: &Tz) -> Vec<Event> {
    events_with_meta(payload, league, sport, tz).into_iter().map(|item| item.event).collect()
}

/// One event of an `eventsday.php` or `eventsround.php` array with its raw
/// metadata, or `None` when required fields are absent.
#[must_use]
pub fn event_with_meta(payload: &Value, league: &str, sport: &str, tz: &Tz) -> Option<ParsedEvent> {
    let raw_id = payload.get("idEvent").and_then(id_text)?;
    let id = format!("tsdb-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;

    let (start_unix, time_tbd) = parse_start(payload, tz)?;
    let home = event_team(payload, "idHomeTeam", "strHomeTeam", "strHomeTeamBadge", league, sport)?;
    let away = event_team(payload, "idAwayTeam", "strAwayTeam", "strAwayTeamBadge", league, sport)?;
    let status = Status { state: parse_status(payload), ..Status::default() };
    let home_score = parse_i64(payload.get("intHomeScore"));
    let away_score = parse_i64(payload.get("intAwayScore"));
    let venue = parse_venue(payload);
    let (week, round_name) = parse_round(payload);
    let name = non_empty(payload, "strEvent").unwrap_or_else(|| format!("{} vs {}", home.name, away.name));
    let season = payload.get("strSeason").and_then(id_text);
    let date_event =
        non_empty(payload, "dateEvent").and_then(|value| NaiveDate::parse_from_str(&value, "%Y-%m-%d").ok());

    Some(ParsedEvent {
        event: Event {
            id,
            league: league.to_string(),
            sport: sport.to_string(),
            name,
            start_unix,
            home,
            away,
            status,
            venue,
            home_score,
            away_score,
            time_tbd,
            week,
            round_name,
            ..Event::default()
        },
        season,
        date_event,
    })
}

/// One event of an `eventsday.php` array, or `None` when required fields are
/// absent.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str, tz: &Tz) -> Option<Event> {
    event_with_meta(payload, league, sport, tz).map(|item| item.event)
}

/// Every team of a `search_all_teams.php` payload, deduplicated by team id.
/// `{"teams": null}` returns an empty list.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str) -> Vec<Team> {
    let Some(list) = payload.get("teams").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter().filter_map(|entry| team(entry, league, sport)).filter(|tm| seen.insert(tm.id.clone())).collect()
}

/// Merges `primary` (`search_all_teams.php`) with the home and away teams of
/// `events`, deduplicating by team id while preserving `primary` entries first.
#[must_use]
pub fn merge_teams(primary: Vec<Team>, events: &[Event]) -> Vec<Team> {
    let mut seen = HashSet::with_capacity(primary.len());
    let mut merged = Vec::with_capacity(primary.len());
    for tm in primary {
        if !tm.id.is_empty() && seen.insert(tm.id.clone()) {
            merged.push(tm);
        }
    }
    for ev in events {
        for side in [&ev.home, &ev.away] {
            if !side.id.is_empty() && !side.name.is_empty() && seen.insert(side.id.clone()) {
                merged.push(side.clone());
            }
        }
    }
    merged
}

fn team_abbreviation(name: &str, short_name: Option<&str>) -> String {
    if let Some(short) = short_name.map(str::trim).filter(|short| !short.is_empty() && short.chars().count() <= 5) {
        return short.to_uppercase();
    }
    let words: Vec<String> = name
        .split_whitespace()
        .map(|word| word.chars().filter(|ch| ch.is_alphabetic()).collect::<String>())
        .filter(|letters| letters.chars().count() >= 3)
        .collect();
    if words.len() >= 3 {
        return words.iter().filter_map(|word| word.chars().next()).flat_map(char::to_uppercase).collect();
    }
    if let Some(first) = words.first() {
        return first.chars().take(3).flat_map(char::to_uppercase).collect();
    }
    name.chars().filter(|ch| ch.is_alphanumeric()).take(3).flat_map(char::to_uppercase).collect()
}

fn event_team(
    payload: &Value,
    id_key: &str,
    name_key: &str,
    badge_key: &str,
    league: &str,
    sport: &str,
) -> Option<Team> {
    let id = payload.get(id_key).and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let name = non_empty(payload, name_key)?;
    let abbreviation = team_abbreviation(&name, None);
    Some(Team {
        id,
        provider: PROVIDER.to_string(),
        name: name.clone(),
        short_name: name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: non_empty(payload, badge_key),
        ..Team::default()
    })
}

fn team(data: &Value, league: &str, sport: &str) -> Option<Team> {
    let id = data.get("idTeam").and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let name = non_empty(data, "strTeam")?;
    let short = non_empty(data, "strTeamShort");
    let abbreviation = team_abbreviation(&name, short.as_deref());
    let short_name = short.unwrap_or_else(|| name.clone());
    Some(Team {
        id,
        provider: PROVIDER.to_string(),
        name,
        short_name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: non_empty(data, "strBadge"),
        ..Team::default()
    })
}

fn is_midnight_unknown(time_part: &str) -> bool {
    let trimmed = time_part.trim();
    trimmed.strip_prefix("00:00:00").is_some_and(|rest| rest.is_empty() || rest.starts_with(['Z', 'z', '+', '-', '.']))
}

fn parse_start(payload: &Value, tz: &Tz) -> Option<(i64, bool)> {
    let mut ts_date: Option<String> = None;
    if let Some(raw_ts) = non_empty(payload, "strTimestamp") {
        let normalized = raw_ts.replace(' ', "T");
        if let Some((date_part, time_part)) = normalized.split_once('T') {
            if is_midnight_unknown(time_part) {
                ts_date = Some(date_part.to_string());
            } else if let Some(unix) = time::rfc3339_unix(&normalized) {
                return Some((unix, false));
            }
        } else if let Some(unix) = time::rfc3339_unix(&normalized) {
            return Some((unix, false));
        }
    }
    let date_text = non_empty(payload, "dateEvent").or(ts_date)?;
    if let Some(unix) = non_empty(payload, "strTime")
        .filter(|time_text| !is_midnight_unknown(time_text))
        .and_then(|time_text| time::rfc3339_unix(&format!("{date_text}T{time_text}")))
    {
        return Some((unix, false));
    }
    let date = NaiveDate::parse_from_str(&date_text, "%Y-%m-%d").ok()?;
    let start_unix = time::day_start_unix(tz, date)?;
    Some((start_unix, true))
}

fn parse_status(payload: &Value) -> StatusState {
    if text(payload, "strPostponed").eq_ignore_ascii_case("yes") {
        return StatusState::Postponed;
    }
    let upper = text(payload, "strStatus").to_ascii_uppercase();
    match upper.as_str() {
        "NS" | "NOT STARTED" => StatusState::Scheduled,
        "FT" | "AET" | "AOT" | "AP" | "FINISHED" | "MATCH FINISHED" => StatusState::Final,
        "POSTPONED" | "PST" | "MATCH POSTPONED" => StatusState::Postponed,
        "CANC" | "CANCELED" | "CANCELLED" | "MATCH CANCELED" | "MATCH CANCELLED" | "ABANDONED" | "ABD" => {
            StatusState::Cancelled
        }
        _ if ["1H", "2H", "HT", "LIVE"].iter().any(|marker| upper.contains(marker)) => StatusState::Live,
        _ => StatusState::Scheduled,
    }
}

fn parse_venue(payload: &Value) -> Option<Venue> {
    let name = text(payload, "strVenue");
    let country = non_empty(payload, "strCountry");
    if name.is_empty() && country.is_none() {
        return None;
    }
    Some(Venue { name, city: None, state: None, country })
}

fn parse_round(payload: &Value) -> (Option<i64>, Option<String>) {
    let raw = non_empty(payload, "intRound").or_else(|| payload.get("intRound").and_then(id_text));
    let Some(raw) = raw else {
        return (None, None);
    };
    match raw.parse::<i64>() {
        Ok(round) if round > 0 => (Some(round), Some(format!("Round {round}"))),
        Ok(_) => (None, None),
        Err(_) => (None, Some(raw)),
    }
}

fn parse_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::UTC;
    use serde_json::json;

    const EVENTS_4415: &str = include_str!("../../../tests/fixtures/thesportsdb_eventsday_4415_2026_07_04.json");
    const EVENTS_4589: &str = include_str!("../../../tests/fixtures/thesportsdb_eventsday_4589_2026_03_01.json");
    const TEAMS_4589: &str = include_str!("../../../tests/fixtures/thesportsdb_teams_rfl_championship.json");

    #[test]
    fn super_league_eventsday_fixture_parses_exact_fields_and_utc_timestamps() {
        let payload: Value = serde_json::from_str(EVENTS_4415).expect("fixture parses");
        let parsed = events(&payload, "super-league", "rugby", &UTC);
        assert_eq!(parsed.len(), 3);
        assert_eq!(
            parsed.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(),
            ["tsdb-2395953", "tsdb-2395954", "tsdb-2395955"]
        );

        let e0 = &parsed[0];
        assert_eq!(e0.id, "tsdb-2395953");
        assert_eq!(e0.league, "super-league");
        assert_eq!(e0.sport, "rugby");
        assert_eq!(e0.name, "Catalans Dragons vs Toulouse Olympique");
        assert_eq!(e0.start_unix, 1_783_191_600, "2026-07-04T19:00:00Z");
        assert!(!e0.time_tbd);
        assert_eq!(e0.status.state, StatusState::Final);
        assert_eq!(e0.home_score, Some(18));
        assert_eq!(e0.away_score, Some(60));
        assert_eq!(e0.week, Some(17));
        assert_eq!(e0.round_name.as_deref(), Some("Round 17"));
        assert_eq!(e0.home.provider, "thesportsdb");
        assert_eq!(e0.home.id, "135212");
        assert_eq!(e0.home.name, "Catalans Dragons");
        assert_eq!(e0.home.short_name, "Catalans Dragons");
        assert_eq!(e0.home.abbreviation, "CAT");
        assert_eq!(
            e0.home.logo_url.as_deref(),
            Some("https://r2.thesportsdb.com/images/media/team/badge/trvxyx1426937245.png")
        );
        assert_eq!(e0.away.provider, "thesportsdb");
        assert_eq!(e0.away.id, "137395");
        assert_eq!(e0.away.name, "Toulouse Olympique");
        assert_eq!(e0.away.short_name, "Toulouse Olympique");
        assert_eq!(e0.away.abbreviation, "TOU");
        assert_eq!(
            e0.away.logo_url.as_deref(),
            Some("https://r2.thesportsdb.com/images/media/team/badge/hkg34j1641840692.png")
        );
        assert_eq!(
            e0.venue,
            Some(Venue {
                name: "Stade Pierre-Fabre".to_string(),
                city: None,
                state: None,
                country: Some("France".to_string()),
            })
        );

        assert_eq!(parsed[1].start_unix, 1_783_164_600, "2026-07-04T11:30:00Z");
        assert_eq!(parsed[1].home.abbreviation, "HUD");
        assert_eq!(parsed[1].away.abbreviation, "YCK");
        assert_eq!(parsed[1].home_score, Some(24));
        assert_eq!(parsed[1].away_score, Some(36));
        assert_eq!(parsed[2].start_unix, 1_783_173_600, "2026-07-04T14:00:00Z");
        assert_eq!(parsed[2].home.name, "Hull Kingston Rovers");
        assert_eq!(parsed[2].home.short_name, "Hull Kingston Rovers");
        assert_eq!(parsed[2].home.abbreviation, "HKR");
        assert_eq!(parsed[2].away.name, "Hull F.C.");
        assert_eq!(parsed[2].away.short_name, "Hull F.C.");
        assert_eq!(parsed[2].away.abbreviation, "HUL");
        assert_eq!(parsed[2].home_score, Some(26));
        assert_eq!(parsed[2].away_score, Some(12));
    }

    #[test]
    fn rfl_championship_fixture_parses_postponed_override_null_scores_and_empty_venue() {
        let payload: Value = serde_json::from_str(EVENTS_4589).expect("fixture parses");
        let parsed = events(&payload, "rfl-championship", "rugby", &UTC);
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].id, "tsdb-2396369");
        assert_eq!(parsed[0].start_unix, 1_772_373_600, "2026-03-01T14:00:00Z");
        assert_eq!(parsed[0].status.state, StatusState::Final);
        assert_eq!(parsed[0].home_score, Some(20));
        assert_eq!(parsed[0].away_score, Some(40));
        assert_eq!(parsed[0].week, Some(5));
        assert_eq!(parsed[0].round_name.as_deref(), Some("Round 5"));

        // Event 2396370 has strStatus = "NS" and strPostponed = "yes", with null scores.
        let postponed = &parsed[1];
        assert_eq!(postponed.id, "tsdb-2396370");
        assert_eq!(postponed.status.state, StatusState::Postponed);
        assert_eq!(postponed.home_score, None);
        assert_eq!(postponed.away_score, None);
        assert_eq!(
            postponed.venue,
            Some(Venue {
                name: "Northern Competitions Stadium".to_string(),
                city: None,
                state: None,
                country: Some("England".to_string()),
            })
        );

        // Event 2396371 has empty strVenue and strCountry = "England".
        assert_eq!(
            parsed[2].venue,
            Some(Venue { name: String::new(), city: None, state: None, country: Some("England".to_string()) })
        );
    }

    #[test]
    fn teams_fixture_handles_null_and_empty_short_names_and_merges_with_event_teams() {
        let teams_payload: Value = serde_json::from_str(TEAMS_4589).expect("teams fixture parses");
        let events_payload: Value = serde_json::from_str(EVENTS_4589).expect("events fixture parses");
        let parsed_teams = teams(&teams_payload, "rfl-championship", "rugby");
        assert_eq!(parsed_teams.len(), 10);
        assert_eq!(
            parsed_teams.iter().map(|tm| tm.id.as_str()).collect::<Vec<_>>(),
            ["140438", "137535", "154080", "137536", "140442", "137537", "154079", "137394", "140441", "140443"]
        );

        // Short code present ("BAR").
        assert_eq!(parsed_teams[0].provider, "thesportsdb");
        assert_eq!(parsed_teams[0].name, "Barrow Raiders");
        assert_eq!(parsed_teams[0].short_name, "BAR");
        assert_eq!(parsed_teams[0].abbreviation, "BAR");
        assert_eq!(
            parsed_teams[0].logo_url.as_deref(),
            Some("https://r2.thesportsdb.com/images/media/team/badge/o1kol71795726603.png")
        );

        // strTeamShort is null -> short_name falls back to strTeam; abbreviation derives from name.
        assert_eq!(parsed_teams[1].id, "137535");
        assert_eq!(parsed_teams[1].name, "Batley Bulldogs");
        assert_eq!(parsed_teams[1].short_name, "Batley Bulldogs");
        assert_eq!(parsed_teams[1].abbreviation, "BAT");

        // Trailing space in strTeam is trimmed.
        assert_eq!(parsed_teams[2].name, "Birmingham Hurricanes");
        assert_eq!(parsed_teams[2].short_name, "HUR");
        assert_eq!(parsed_teams[2].abbreviation, "HUR");

        // strTeamShort is "" -> short_name falls back to strTeam; abbreviation derives from name.
        assert_eq!(parsed_teams[3].id, "137536");
        assert_eq!(parsed_teams[3].name, "Dewsbury Rams");
        assert_eq!(parsed_teams[3].short_name, "Dewsbury Rams");
        assert_eq!(parsed_teams[3].abbreviation, "DEW");

        // Merge with cached events adds teams capped out of the 10-entry free-tier response.
        let parsed_events = events(&events_payload, "rfl-championship", "rugby", &UTC);
        let merged = merge_teams(parsed_teams, &parsed_events);
        assert_eq!(merged.len(), 12);
        assert_eq!(merged[0].short_name, "BAR", "primary search_all_teams metadata is preserved on duplicate id");
        assert_eq!(merged[10].id, "137538");
        assert_eq!(merged[10].name, "Oldham RLFC");
        assert_eq!(merged[10].abbreviation, "OLD");
        assert_eq!(merged[11].id, "137539");
        assert_eq!(merged[11].name, "Swinton Lions");
        assert_eq!(merged[11].abbreviation, "SWI");
    }

    #[test]
    fn null_lists_fallback_times_time_tbd_and_status_variants_parse_cleanly() {
        assert_eq!(events(&json!({"events": null}), "super-league", "rugby", &UTC), Vec::<Event>::new());
        assert_eq!(teams(&json!({"teams": null}), "super-league", "rugby"), Vec::<Team>::new());

        let london: Tz = "Europe/London".parse().expect("valid tz");
        let payload = json!({
            "events": [
                {
                    "idEvent": "100",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "dateEvent": "2026-07-04",
                    "strTime": "18:30:00",
                    "strStatus": "AET"
                },
                {
                    "idEvent": "101",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "dateEvent": "2026-07-04",
                    "strTime": null,
                    "strStatus": "CANC"
                },
                {
                    "idEvent": "102",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "2H"
                },
                {
                    "idEvent": "103",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "PST"
                },
                {
                    "idEvent": "104",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "HT"
                },
                {
                    "idEvent": "105",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "1H"
                },
                {
                    "idEvent": "106",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "LIVE"
                },
                {
                    "idEvent": "107",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "TBD_SOMETHING"
                },
                {
                    "idEvent": "108",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "Match Finished"
                },
                {
                    "idEvent": "109",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "finished"
                },
                {
                    "idEvent": "110",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "aot"
                },
                {
                    "idEvent": "111",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "ap"
                },
                {
                    "idEvent": "112",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "match postponed"
                },
                {
                    "idEvent": "113",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "not started"
                },
                {
                    "idEvent": "114",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "Match Cancelled"
                },
                {
                    "idEvent": "115",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "match canceled"
                },
                {
                    "idEvent": "116",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "Abandoned"
                },
                {
                    "idEvent": "117",
                    "idHomeTeam": "1",
                    "idAwayTeam": "2",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "strTimestamp": "2026-07-04T19:00:00",
                    "strStatus": "abd"
                }
            ]
        });

        let parsed = events(&payload, "super-league", "rugby", &london);
        assert_eq!(parsed.len(), 18);
        assert_eq!(parsed[0].start_unix, 1_783_189_800, "2026-07-04T18:30:00Z via dateEvent + strTime");
        assert!(!parsed[0].time_tbd);
        assert_eq!(parsed[0].status.state, StatusState::Final);
        assert_eq!(parsed[0].venue, None);

        // Missing strTimestamp and strTime sets time_tbd and anchors to local day start (2026-07-04 00:00 BST = 2026-07-03T23:00Z).
        assert!(parsed[1].time_tbd);
        assert_eq!(parsed[1].start_unix, 1_783_119_600);
        assert_eq!(parsed[1].status.state, StatusState::Cancelled);

        assert_eq!(parsed[2].status.state, StatusState::Live);
        assert_eq!(parsed[3].status.state, StatusState::Postponed);
        assert_eq!(parsed[4].status.state, StatusState::Live);
        assert_eq!(parsed[5].status.state, StatusState::Live);
        assert_eq!(parsed[6].status.state, StatusState::Live);
        assert_eq!(parsed[7].status.state, StatusState::Scheduled);
        assert_eq!(parsed[8].status.state, StatusState::Final);
        assert_eq!(parsed[9].status.state, StatusState::Final);
        assert_eq!(parsed[10].status.state, StatusState::Final);
        assert_eq!(parsed[11].status.state, StatusState::Final);
        assert_eq!(parsed[12].status.state, StatusState::Postponed);
        assert_eq!(parsed[13].status.state, StatusState::Scheduled);
        assert_eq!(parsed[14].status.state, StatusState::Cancelled);
        assert_eq!(parsed[15].status.state, StatusState::Cancelled);
        assert_eq!(parsed[16].status.state, StatusState::Cancelled);
        assert_eq!(parsed[17].status.state, StatusState::Cancelled);
    }

    #[test]
    fn midnight_zero_time_in_timestamp_or_str_time_sets_time_tbd_and_anchors_to_day_start() {
        let new_york: Tz = "America/New_York".parse().expect("valid tz");
        let london: Tz = "Europe/London".parse().expect("valid tz");

        let from_timestamp = json!({
            "events": [{
                "idEvent": "201",
                "idHomeTeam": "1",
                "idAwayTeam": "2",
                "strHomeTeam": "Wigan Warriors",
                "strAwayTeam": "St Helens",
                "strTimestamp": "2026-03-01T00:00:00",
                "dateEvent": "2026-03-01",
                "strTime": "00:00:00",
                "strStatus": "Not Started"
            }]
        });
        let parsed_ny = events(&from_timestamp, "super-league", "rugby", &new_york);
        assert_eq!(parsed_ny.len(), 1);
        assert!(parsed_ny[0].time_tbd);
        // 2026-03-01 00:00:00 EST (UTC-5) = 2026-03-01T05:00:00Z.
        assert_eq!(parsed_ny[0].start_unix, 1_772_341_200);

        let from_str_time = json!({
            "events": [{
                "idEvent": "202",
                "idHomeTeam": "1",
                "idAwayTeam": "2",
                "strHomeTeam": "Wigan Warriors",
                "strAwayTeam": "St Helens",
                "strTimestamp": null,
                "dateEvent": "2026-07-04",
                "strTime": "00:00:00",
                "strStatus": "NS"
            }]
        });
        let parsed_ldn = events(&from_str_time, "super-league", "rugby", &london);
        assert_eq!(parsed_ldn.len(), 1);
        assert!(parsed_ldn[0].time_tbd);
        // 2026-07-04 00:00:00 BST (UTC+1) = 2026-07-03T23:00:00Z.
        assert_eq!(parsed_ldn[0].start_unix, 1_783_119_600);
    }

    #[test]
    fn team_abbreviations_use_short_code_or_derive_from_name_for_events_and_teams() {
        let teams_payload = json!({
            "teams": [
                {"idTeam": "1", "strTeam": "Wigan Warriors", "strTeamShort": "wig"},
                {"idTeam": "2", "strTeam": "St Helens", "strTeamShort": "saint"},
                {"idTeam": "3", "strTeam": "St Helens", "strTeamShort": "saints"},
                {"idTeam": "4", "strTeam": "Hull Kingston Rovers", "strTeamShort": ""},
                {"idTeam": "5", "strTeam": "Hull F.C.", "strTeamShort": null}
            ]
        });
        let parsed_teams = teams(&teams_payload, "super-league", "rugby");
        assert_eq!(parsed_teams[0].abbreviation, "WIG");
        assert_eq!(parsed_teams[0].short_name, "wig");
        assert_eq!(parsed_teams[1].abbreviation, "SAINT");
        assert_eq!(parsed_teams[1].short_name, "saint");
        assert_eq!(parsed_teams[2].abbreviation, "HEL");
        assert_eq!(parsed_teams[2].short_name, "saints");
        assert_eq!(parsed_teams[3].abbreviation, "HKR");
        assert_eq!(parsed_teams[3].short_name, "Hull Kingston Rovers");
        assert_eq!(parsed_teams[4].abbreviation, "HUL");
        assert_eq!(parsed_teams[4].short_name, "Hull F.C.");

        let events_payload = json!({
            "events": [
                {
                    "idEvent": "301",
                    "idHomeTeam": "10",
                    "idAwayTeam": "11",
                    "strHomeTeam": "Wigan Warriors",
                    "strAwayTeam": "St Helens",
                    "dateEvent": "2026-07-04",
                    "strTime": "18:30:00"
                },
                {
                    "idEvent": "302",
                    "idHomeTeam": "12",
                    "idAwayTeam": "13",
                    "strHomeTeam": "Hull Kingston Rovers",
                    "strAwayTeam": "Hull F.C.",
                    "dateEvent": "2026-07-04",
                    "strTime": "18:30:00"
                }
            ]
        });
        let parsed_events = events(&events_payload, "super-league", "rugby", &UTC);
        assert_eq!(parsed_events[0].home.abbreviation, "WIG");
        assert_eq!(parsed_events[0].home.short_name, "Wigan Warriors");
        assert_eq!(parsed_events[0].away.abbreviation, "HEL");
        assert_eq!(parsed_events[0].away.short_name, "St Helens");
        assert_eq!(parsed_events[1].home.abbreviation, "HKR");
        assert_eq!(parsed_events[1].away.abbreviation, "HUL");
    }

    #[test]
    fn round_fixture_parses_all_seven_events_with_season_and_date_event_metadata() {
        const ROUND_4415: &str = include_str!("../../../tests/fixtures/thesportsdb_eventsround_4415_2026_17.json");
        let payload: Value = serde_json::from_str(ROUND_4415).expect("round fixture parses");
        let parsed = events_with_meta(&payload, "super-league", "rugby", &UTC);
        assert_eq!(parsed.len(), 7);
        assert_eq!(
            parsed.iter().map(|item| item.event.id.as_str()).collect::<Vec<_>>(),
            [
                "tsdb-2395953",
                "tsdb-2395954",
                "tsdb-2395955",
                "tsdb-2395956",
                "tsdb-2395957",
                "tsdb-2395958",
                "tsdb-2395959",
            ]
        );
        let jul4 = NaiveDate::from_ymd_opt(2026, 7, 4).expect("valid date");
        let jul5 = NaiveDate::from_ymd_opt(2026, 7, 5).expect("valid date");
        assert_eq!(parsed.iter().filter(|item| item.date_event == Some(jul4)).count(), 4);
        assert_eq!(parsed.iter().filter(|item| item.date_event == Some(jul5)).count(), 3);
        for item in &parsed {
            assert_eq!(item.season.as_deref(), Some("2026"));
            assert_eq!(item.event.week, Some(17));
        }
        assert_eq!(parsed[3].event.name, "Leigh Leopards vs Warrington Wolves");
    }
}
