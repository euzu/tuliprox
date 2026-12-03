//! Parsing of OpenLigaDB match and team JSON payloads into the plugin's model.

use crate::{
    model::{Event, Status, StatusState, Team, Venue},
    providers::{id_text, non_empty, openligadb::PROVIDER, text},
    time,
};
use serde_json::Value;
use std::collections::HashSet;

/// OpenLigaDB `resultTypeID` for the full-time result.
const RESULT_TYPE_FINAL: i64 = 2;
/// Seconds after kickoff after which an unfinished OpenLigaDB match counts as
/// final, because the community feed can lag or omit `matchIsFinished`.
pub const STALE_LIVE_AFTER_SECS: i64 = 3 * 3600;

/// Every match of a `getmatchdata/{shortcut}/{season}` payload, in payload order
/// and deduplicated by match id.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str, now_unix: i64) -> Vec<Event> {
    let Some(list) = payload.as_array() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| event(entry, league, sport, now_unix))
        .filter(|event| seen.insert(event.id.clone()))
        .collect()
}

/// One match of a `getmatchdata` array, or `None` when required fields are absent.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str, now_unix: i64) -> Option<Event> {
    let raw_id = payload.get("matchID").and_then(id_text)?;
    let id = format!("oldb-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;
    let date = non_empty(payload, "matchDateTimeUTC")?;
    let start_unix = time::rfc3339_unix(&date)?;
    let home = team(payload.get("team1")?, league, sport)?;
    let away = team(payload.get("team2")?, league, sport)?;

    let finished = payload.get("matchIsFinished").and_then(Value::as_bool).unwrap_or(false);
    let stale_live = now_unix >= start_unix.saturating_add(STALE_LIVE_AFTER_SECS);
    let state = if finished || stale_live {
        StatusState::Final
    } else if now_unix >= start_unix {
        StatusState::Live
    } else {
        StatusState::Scheduled
    };

    let (home_score, away_score) = scores(payload.get("matchResults"));
    let round = payload.get("group").and_then(|group| non_empty(group, "groupName"));
    let note = round.clone().unwrap_or_default();
    let name = if home.name.is_empty() || away.name.is_empty() {
        String::new()
    } else {
        format!("{} vs {}", home.name, away.name)
    };

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name,
        start_unix,
        home,
        away,
        status: Status { state, ..Status::default() },
        venue: venue(payload.get("location")),
        home_score,
        away_score,
        game_event_note: note.clone(),
        soccer_match_note: note,
        round_name: round,
        ..Event::default()
    })
}

/// Every team of a `getavailableteams/{shortcut}/{season}` payload.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str) -> Vec<Team> {
    let Some(list) = payload.as_array() else {
        return Vec::new();
    };
    list.iter().filter_map(|entry| team(entry, league, sport)).collect()
}

fn team(data: &Value, league: &str, sport: &str) -> Option<Team> {
    let id = data.get("teamId").and_then(id_text)?;
    let name = text(data, "teamName");
    let short = non_empty(data, "shortName").unwrap_or_else(|| name.clone());
    Some(Team {
        id,
        provider: PROVIDER.to_string(),
        name,
        short_name: short.clone(),
        abbreviation: short,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: non_empty(data, "teamIconUrl"),
        ..Team::default()
    })
}

fn scores(results: Option<&Value>) -> (Option<i64>, Option<i64>) {
    let Some(list) = results.and_then(Value::as_array) else {
        return (None, None);
    };
    if list.is_empty() {
        return (None, None);
    }
    let chosen = list
        .iter()
        .filter(|entry| entry.get("resultTypeID").and_then(Value::as_i64) == Some(RESULT_TYPE_FINAL))
        .max_by_key(|entry| entry.get("resultOrderID").and_then(Value::as_i64).unwrap_or(i64::MIN))
        .or_else(|| {
            list.iter().max_by_key(|entry| entry.get("resultOrderID").and_then(Value::as_i64).unwrap_or(i64::MIN))
        });
    let Some(entry) = chosen else {
        return (None, None);
    };
    (entry.get("pointsTeam1").and_then(Value::as_i64), entry.get("pointsTeam2").and_then(Value::as_i64))
}

fn venue(location: Option<&Value>) -> Option<Venue> {
    let location = location?;
    if !location.is_object() {
        return None;
    }
    let name = text(location, "locationStadium");
    let city = non_empty(location, "locationCity");
    if name.is_empty() && city.is_none() {
        return None;
    }
    Some(Venue { name, city, state: None, country: None })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MATCHDATA_BL3: &str = include_str!("../../../tests/fixtures/openligadb_matchdata_bl3_2026.json");
    const TEAMS_BL3: &str = include_str!("../../../tests/fixtures/openligadb_teams_bl3_2026.json");

    #[test]
    fn matchdata_fixture_parses_events_scores_venues_and_fallbacks() {
        let payload: Value = serde_json::from_str(MATCHDATA_BL3).expect("fixture parses");
        // One hour after 2026-12-04T18:00:00Z (84895), before 2026-12-05T13:00:00Z (84897).
        let now_unix = 1_796_410_800; // 2026-12-04T19:00:00Z
        let parsed = events(&payload, "ger.3", "soccer", now_unix);
        assert_eq!(parsed.len(), 8);

        let ids: Vec<&str> = parsed.iter().map(|event| event.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "oldb-84745",
                "oldb-84746",
                "oldb-84892",
                "oldb-84895",
                "oldb-84897",
                "oldb-85126",
                "oldb-84874",
                "oldb-84752",
            ]
        );

        let m0 = &parsed[0];
        assert_eq!(m0.id, "oldb-84745");
        assert_eq!(m0.league, "ger.3");
        assert_eq!(m0.sport, "soccer");
        assert_eq!(m0.start_unix, 1_786_122_000, "2026-08-07T17:00:00Z");
        assert_eq!(m0.status.state, StatusState::Final);
        assert_eq!(m0.home_score, Some(2));
        assert_eq!(m0.away_score, Some(1));
        assert_eq!(m0.home.provider, "openligadb");
        assert_eq!(m0.home.id, "553");
        assert_eq!(m0.home.name, "SV Waldhof Mannheim");
        assert_eq!(m0.home.short_name, "Mannheim");
        assert_eq!(m0.home.abbreviation, "Mannheim");
        assert_eq!(
            m0.home.logo_url.as_deref(),
            Some("https://upload.wikimedia.org/wikipedia/commons/thumb/1/17/Svwaldhof.svg/960px-Svwaldhof.svg.png")
        );
        assert_eq!(m0.away.id, "185");
        assert_eq!(m0.away.name, "Fortuna Düsseldorf");
        assert_eq!(m0.away.short_name, "Düsseldorf");
        assert_eq!(m0.away.abbreviation, "Düsseldorf");
        assert_eq!(m0.game_event_note, "1. Spieltag");
        assert_eq!(m0.soccer_match_note, "1. Spieltag");
        assert_eq!(m0.round_name.as_deref(), Some("1. Spieltag"));
        assert_eq!(m0.venue, None);

        // Status transitions: finished -> Final; started & unfinished -> Live; future -> Scheduled.
        let statuses: Vec<StatusState> = parsed.iter().map(|event| event.status.state).collect();
        assert_eq!(
            statuses,
            [
                StatusState::Final,
                StatusState::Final,
                StatusState::Final,
                StatusState::Live,
                StatusState::Scheduled,
                StatusState::Scheduled,
                StatusState::Final,
                StatusState::Final,
            ]
        );
        assert_eq!(parsed[3].start_unix, 1_796_407_200, "2026-12-04T18:00:00Z");
        assert_eq!(parsed[3].home_score, None);
        assert_eq!(parsed[3].away_score, None);
        assert_eq!(parsed[3].game_event_note, "16. Spieltag");
        assert_eq!(parsed[5].start_unix, 1_810_985_400, "2027-05-22T11:30:00Z");
        assert_eq!(parsed[5].game_event_note, "38. Spieltag");

        // Venue is set only on 84874.
        for (index, event) in parsed.iter().enumerate() {
            if index == 6 {
                assert_eq!(event.id, "oldb-84874");
                assert_eq!(
                    event.venue,
                    Some(Venue {
                        name: "AKON Arena".to_string(),
                        city: Some("Würzburg".to_string()),
                        state: None,
                        country: None,
                    })
                );
            } else {
                assert_eq!(event.venue, None, "match {} has no location", event.id);
            }
        }

        // Empty shortName falls back to teamName (84752, TSV Havelse).
        let havelse = &parsed[7];
        assert_eq!(havelse.id, "oldb-84752");
        assert_eq!(havelse.home.id, "126");
        assert_eq!(havelse.home.name, "TSV Havelse");
        assert_eq!(havelse.home.short_name, "TSV Havelse");
        assert_eq!(havelse.home.abbreviation, "TSV Havelse");
        assert_eq!(havelse.home_score, Some(2));
        assert_eq!(havelse.away_score, Some(3));
    }

    #[test]
    fn teams_fixture_parses_all_teams_and_short_name_fallback() {
        let payload: Value = serde_json::from_str(TEAMS_BL3).expect("teams fixture parses");
        let parsed = teams(&payload, "ger.3", "soccer");
        assert_eq!(parsed.len(), 7);
        assert_eq!(
            parsed.iter().map(|team| team.id.as_str()).collect::<Vec<_>>(),
            ["417", "23", "171", "185", "1718", "102", "126"]
        );
        assert_eq!(parsed[0].provider, "openligadb");
        assert_eq!(parsed[0].league, "ger.3");
        assert_eq!(parsed[0].sport, "soccer");
        assert_eq!(parsed[0].name, "1. FC Saarbrücken");
        assert_eq!(parsed[0].short_name, "Saarbrücken");
        assert_eq!(parsed[0].abbreviation, "Saarbrücken");

        let havelse = &parsed[6];
        assert_eq!(havelse.id, "126");
        assert_eq!(havelse.name, "TSV Havelse");
        assert_eq!(havelse.short_name, "TSV Havelse");
        assert_eq!(havelse.abbreviation, "TSV Havelse");
    }

    #[test]
    fn score_falls_back_to_highest_result_order_and_empty_array_gives_empty() {
        assert_eq!(events(&json!([]), "ger.3", "soccer", 0), Vec::<Event>::new());

        let live_halftime = json!([{
            "matchID": 1,
            "matchDateTimeUTC": "2026-12-01T18:00:00Z",
            "matchIsFinished": false,
            "team1": { "teamId": 10, "teamName": "A", "shortName": "A" },
            "team2": { "teamId": 20, "teamName": "B", "shortName": "B" },
            "matchResults": [
                { "resultTypeID": 1, "resultOrderID": 1, "pointsTeam1": 1, "pointsTeam2": 0 },
                { "resultTypeID": 99, "resultOrderID": 3, "pointsTeam1": 2, "pointsTeam2": 1 }
            ]
        }]);
        let parsed = events(&live_halftime, "ger.3", "soccer", 1_796_148_000);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].status.state, StatusState::Live);
        assert_eq!(parsed[0].home_score, Some(2));
        assert_eq!(parsed[0].away_score, Some(1));
    }

    #[test]
    fn unfinished_match_transitions_from_scheduled_to_live_to_final_after_three_hours() {
        let start = 1_796_407_200; // 2026-12-04T18:00:00Z
        let three_hours = 3 * 3600;
        let payload = json!([
            {
                "matchID": 84895,
                "matchDateTimeUTC": "2026-12-04T18:00:00Z",
                "matchIsFinished": false,
                "team1": { "teamId": 107, "teamName": "MSV Duisburg", "shortName": "Duisburg" },
                "team2": { "teamId": 553, "teamName": "SV Waldhof Mannheim", "shortName": "Mannheim" },
                "matchResults": []
            },
            {
                "matchID": 84896,
                "matchDateTimeUTC": "2026-12-04T18:00:00Z",
                "matchIsFinished": false,
                "team1": { "teamId": 107, "teamName": "MSV Duisburg", "shortName": "Duisburg" },
                "team2": { "teamId": 553, "teamName": "SV Waldhof Mannheim", "shortName": "Mannheim" },
                "matchResults": [
                    { "resultTypeID": 2, "resultOrderID": 2, "pointsTeam1": 2, "pointsTeam2": 1 }
                ]
            }
        ]);

        let before = events(&payload, "ger.3", "soccer", start - 1);
        assert_eq!(before[0].status.state, StatusState::Scheduled);

        let just_before_cutoff = events(&payload, "ger.3", "soccer", start + three_hours - 1);
        assert_eq!(just_before_cutoff[0].status.state, StatusState::Live);

        let at_cutoff = events(&payload, "ger.3", "soccer", start + three_hours);
        assert_eq!(at_cutoff[0].status.state, StatusState::Final);
        assert_eq!(at_cutoff[0].home_score, None);
        assert_eq!(at_cutoff[0].away_score, None);
        assert_eq!(at_cutoff[1].status.state, StatusState::Final);
        assert_eq!(at_cutoff[1].home_score, Some(2));
        assert_eq!(at_cutoff[1].away_score, Some(1));
    }
}
