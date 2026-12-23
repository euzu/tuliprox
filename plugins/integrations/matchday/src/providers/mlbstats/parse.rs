//! Parsing of MLB Stats API `schedule` and `teams` JSON into the model.

use crate::{
    model::{Event, SeasonType, Status, StatusState, Team, Venue},
    providers::{id_text, mlbstats::PROVIDER, non_empty, text},
    time,
};
use serde_json::Value;
use std::collections::HashSet;

/// Every game of a `schedule` payload, in payload order and deduplicated by
/// game id.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str) -> Vec<Event> {
    let Some(dates) = payload.get("dates").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for date in dates {
        let Some(games) = date.get("games").and_then(Value::as_array) else {
            continue;
        };
        for game in games {
            if let Some(event) = event(game, league, sport) {
                if seen.insert(event.id.clone()) {
                    out.push(event);
                }
            }
        }
    }
    out
}

/// One game of a `schedule` payload, or `None` when required fields are absent.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str) -> Option<Event> {
    let raw_id = payload.get("gamePk").and_then(id_text)?;
    let id = format!("mlbstats-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;
    let start_unix = time::rfc3339_unix(&non_empty(payload, "gameDate")?)?;
    let teams = payload.get("teams")?;
    let home_info = teams.get("home")?;
    let away_info = teams.get("away")?;
    let home = team(home_info.get("team")?, league, sport)?;
    let away = team(away_info.get("team")?, league, sport)?;

    let status_info = payload.get("status");
    let abstract_state =
        status_info.and_then(|info| non_empty(info, "abstractGameState")).unwrap_or_default().to_ascii_lowercase();
    let detailed = status_info.and_then(|info| non_empty(info, "detailedState"));
    let detailed_lower = detailed.as_deref().unwrap_or_default().to_ascii_lowercase();
    // A game that is called off is "Final" in the abstract state, so the detailed one is read first.
    let state = if detailed_lower.contains("postponed") {
        StatusState::Postponed
    } else if detailed_lower.contains("cancelled") || detailed_lower.contains("canceled") {
        StatusState::Cancelled
    } else if abstract_state.contains("final") {
        StatusState::Final
    } else if abstract_state == "live" {
        StatusState::Live
    } else {
        StatusState::Scheduled
    };

    let venue = payload.get("venue").and_then(|data| {
        let name = text(data, "name");
        (!name.is_empty()).then_some(Venue { name, ..Venue::default() })
    });
    let name = format!("{} at {}", away.name, home.name);

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name,
        start_unix,
        home,
        away,
        status: Status { state, detail: detailed, ..Status::default() },
        venue,
        home_score: score(home_info),
        away_score: score(away_info),
        season_type: season_type(payload.get("gameType").and_then(id_text).as_deref()),
        ..Event::default()
    })
}

/// Every team of a `teams?sportId=` payload, deduplicated by team id.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str) -> Vec<Team> {
    let Some(list) = payload.get("teams").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter().filter_map(|entry| team(entry, league, sport)).filter(|tm| seen.insert(tm.id.clone())).collect()
}

fn team(data: &Value, league: &str, sport: &str) -> Option<Team> {
    if !data.is_object() {
        return None;
    }
    let id = data.get("id").and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let location = non_empty(data, "locationName").unwrap_or_default();
    let team_name = non_empty(data, "teamName").unwrap_or_default();
    let name = non_empty(data, "name").unwrap_or_else(|| format!("{location} {team_name}").trim().to_string());
    if name.is_empty() {
        return None;
    }
    let short_name = if team_name.is_empty() { name.clone() } else { team_name };
    let abbreviation = non_empty(data, "abbreviation").unwrap_or_else(|| abbrev_of(&short_name, &name));
    Some(Team {
        id: id.clone(),
        provider: PROVIDER.to_string(),
        name,
        short_name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: Some(format!("https://www.mlbstatic.com/team-logos/{id}.svg")),
        ..Team::default()
    })
}

fn abbrev_of(short_name: &str, name: &str) -> String {
    let words: Vec<&str> = short_name.split_whitespace().collect();
    if let Some(last) = words.last() {
        let letters: String = last.chars().filter(|ch| ch.is_alphanumeric()).collect();
        if !letters.is_empty() {
            return letters.chars().take(3).flat_map(char::to_uppercase).collect();
        }
    }
    name.chars().filter(|ch| ch.is_alphanumeric()).take(3).flat_map(char::to_uppercase).collect()
}

fn score(side: &Value) -> Option<i64> {
    side.get("score")
        .and_then(Value::as_i64)
        .or_else(|| side.get("score").and_then(id_text).and_then(|text| text.parse().ok()))
}

/// MLB Stats `gameType` mapped to the canonical season type. `A` (All-Star)
/// is not a season type and stays `None`.
fn season_type(game_type: Option<&str>) -> Option<SeasonType> {
    match game_type {
        Some("R") => Some(SeasonType::Regular),
        Some("S" | "E") => Some(SeasonType::Preseason),
        Some("F" | "D" | "L" | "W" | "P") => Some(SeasonType::Postseason),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SCHEDULE: &str = include_str!("../../../tests/fixtures/mlbstats_schedule.json");
    const TEAMS: &str = include_str!("../../../tests/fixtures/mlbstats_teams.json");

    #[test]
    fn schedule_fixture_parses_final_live_and_postponed_games() {
        let payload: Value = serde_json::from_str(SCHEDULE).expect("fixture parses");
        let parsed = events(&payload, "milb-aaa", "baseball");
        assert_eq!(parsed.len(), 3, "the game without a usable start time is skipped");

        let final_game = &parsed[0];
        assert_eq!(final_game.id, "mlbstats-823001");
        assert_eq!(final_game.league, "milb-aaa");
        assert_eq!(final_game.sport, "baseball");
        assert_eq!(final_game.start_unix, time::rfc3339_unix("2026-07-04T21:05:00Z").unwrap());
        assert_eq!(final_game.status.state, StatusState::Final);
        assert_eq!(final_game.status.detail.as_deref(), Some("Final"));
        assert_eq!(final_game.home_score, Some(5));
        assert_eq!(final_game.away_score, Some(3));
        assert_eq!(final_game.season_type, Some(SeasonType::Regular));
        assert_eq!(final_game.name, "Jacksonville Jumbo Shrimp at Toledo Mud Hens");
        assert_eq!(final_game.venue, Some(Venue { name: "First Horizon Park".to_string(), ..Venue::default() }));
        assert_eq!(final_game.home.provider, "mlbstats");
        assert_eq!(final_game.home.id, "512");
        assert_eq!(final_game.home.name, "Toledo Mud Hens");
        assert_eq!(final_game.home.short_name, "Toledo Mud Hens");
        assert_eq!(final_game.home.abbreviation, "HEN", "hydrated teams carry no abbreviation");
        assert_eq!(final_game.home.logo_url.as_deref(), Some("https://www.mlbstatic.com/team-logos/512.svg"));

        assert_eq!(parsed[1].status.state, StatusState::Live);
        assert_eq!(parsed[1].season_type, Some(SeasonType::Postseason));
        assert_eq!(parsed[1].home_score, Some(2));

        assert_eq!(parsed[2].status.state, StatusState::Postponed);
        assert_eq!(parsed[2].status.detail.as_deref(), Some("Postponed"));
        assert_eq!(parsed[2].home_score, None);
        assert_eq!(parsed[2].away_score, None);
    }

    #[test]
    fn teams_fixture_parses_full_teams_and_skips_the_id_less_row() {
        let payload: Value = serde_json::from_str(TEAMS).expect("fixture parses");
        let parsed = teams(&payload, "milb-aaa", "baseball");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "512");
        assert_eq!(parsed[0].name, "Toledo Mud Hens");
        assert_eq!(parsed[0].short_name, "Mud Hens");
        assert_eq!(parsed[0].abbreviation, "TOL");
        assert_eq!(parsed[1].short_name, "Jumbo Shrimp");
        assert_eq!(parsed[1].abbreviation, "JAX");
    }

    #[test]
    fn empty_and_broken_payloads_give_no_events() {
        assert_eq!(events(&json!({}), "milb-aaa", "baseball"), Vec::<Event>::new());
        assert_eq!(events(&json!({"dates": null}), "milb-aaa", "baseball"), Vec::<Event>::new());
        assert_eq!(events(&json!({"dates": []}), "milb-aaa", "baseball"), Vec::<Event>::new());
        assert_eq!(events(&json!({"dates": [{"games": "x"}]}), "milb-aaa", "baseball"), Vec::<Event>::new());
        assert_eq!(teams(&json!({"teams": null}), "milb-aaa", "baseball"), Vec::<Team>::new());

        // Wrong-typed fields skip the game instead of panicking.
        let broken = json!({"dates": [{"games": [
            { "gamePk": "x", "gameDate": 42, "teams": { "home": { "team": { "id": 1 } }, "away": { "team": { "id": 2 } } } },
            { "gamePk": 7, "gameDate": "2026-07-04T21:05:00Z", "teams": { "home": { "team": { "id": 1 } } } },
            null,
            "text"
        ]}]});
        assert_eq!(events(&broken, "milb-aaa", "baseball"), Vec::<Event>::new());

        // A known id with a numeric-string score still reads.
        let scored = json!({"dates": [{"games": [{
            "gamePk": 9, "gameDate": "2026-07-04T21:05:00Z", "gameType": "A",
            "status": { "abstractGameState": "Preview" },
            "teams": {
                "home": { "team": { "id": 1, "name": "Home Club" }, "score": "4" },
                "away": { "team": { "id": 2, "name": "Away Club" } }
            }
        }]}]});
        let parsed = events(&scored, "milb-aaa", "baseball");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].home_score, Some(4));
        assert_eq!(parsed[0].season_type, None, "All-Star has no season type");
    }

    #[test]
    fn cancelled_and_timezone_offsets_map_to_utc() {
        let payload = json!({"dates": [{"games": [{
            "gamePk": 11, "gameDate": "2026-07-04T23:05:00+02:00",
            "status": { "abstractGameState": "Final", "detailedState": "Cancelled" },
            "teams": {
                "home": { "team": { "id": 1, "name": "Home Club" } },
                "away": { "team": { "id": 2, "name": "Away Club" } }
            }
        }]}]});
        let parsed = events(&payload, "milb-aaa", "baseball");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status.state, StatusState::Cancelled);
        assert_eq!(parsed[0].start_unix, time::rfc3339_unix("2026-07-04T21:05:00Z").unwrap());
    }
}
