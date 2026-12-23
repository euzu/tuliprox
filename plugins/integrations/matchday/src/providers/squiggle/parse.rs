//! Parsing of Squiggle `games` and `teams` JSON into the plugin's model.

use crate::{
    model::{Event, SeasonType, Status, StatusState, Team, Venue},
    providers::{
        id_text,
        squiggle::{client::logo_url, PROVIDER},
        text,
    },
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Every game of a `?q=games` payload, in payload order and deduplicated by
/// game id. Team names, abbreviations and logos come from `teams_by_id`;
/// a team missing there falls back to the names the game itself carries.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str, teams_by_id: &HashMap<String, Team>) -> Vec<Event> {
    let Some(list) = payload.get("games").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| event(entry, league, sport, teams_by_id))
        .filter(|item| seen.insert(item.id.clone()))
        .collect()
}

/// One game of a `games` array, or `None` when required fields are absent.
/// The `unixtime` field is authoritative for the start; without it the game
/// has no usable start time.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str, teams_by_id: &HashMap<String, Team>) -> Option<Event> {
    let raw_id = payload.get("id").and_then(id_text)?;
    let id = format!("squiggle-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;
    let start_unix = parse_i64(payload.get("unixtime"))?;
    let home = game_team(payload, "hteamid", "hteam", league, sport, teams_by_id)?;
    let away = game_team(payload, "ateamid", "ateam", league, sport, teams_by_id)?;

    let complete = parse_i64(payload.get("complete")).unwrap_or_default();
    let (home_score, away_score) =
        if complete > 0 { (parse_i64(payload.get("hscore")), parse_i64(payload.get("ascore"))) } else { (None, None) };
    let state = if complete >= 100 {
        StatusState::Final
    } else if complete > 0 {
        StatusState::Live
    } else {
        StatusState::Scheduled
    };
    let detail = if complete >= 100 {
        Some("Full Time".to_string())
    } else if complete > 0 {
        Some(format!("{complete}% complete"))
    } else {
        None
    };

    let venue_name = text(payload, "venue");
    let venue = (!venue_name.is_empty()).then_some(Venue { name: venue_name, ..Venue::default() });
    let is_final = payload.get("is_final").and_then(Value::as_i64).is_some_and(|flag| flag != 0);

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name: format!("{} at {}", away.name, home.name),
        start_unix,
        home,
        away,
        status: Status { state, detail, ..Status::default() },
        venue,
        home_score,
        away_score,
        season_type: Some(if is_final { SeasonType::Postseason } else { SeasonType::Regular }),
        ..Event::default()
    })
}

/// Every team of a `?q=teams` payload, deduplicated by team id.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str) -> Vec<Team> {
    let Some(list) = payload.get("teams").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter().filter_map(|entry| team(entry, league, sport)).filter(|tm| seen.insert(tm.id.clone())).collect()
}

/// The `teams` payload as a lookup by team id, for [`events`].
#[must_use]
pub fn teams_by_id(payload: &Value, league: &str, sport: &str) -> HashMap<String, Team> {
    teams(payload, league, sport).into_iter().map(|tm| (tm.id.clone(), tm)).collect()
}

fn game_team(
    payload: &Value,
    id_key: &str,
    name_key: &str,
    league: &str,
    sport: &str,
    teams_by_id: &HashMap<String, Team>,
) -> Option<Team> {
    let id = payload.get(id_key).and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    if let Some(tm) = teams_by_id.get(&id) {
        return Some(tm.clone());
    }
    let name = text(payload, name_key);
    if name.is_empty() {
        return None;
    }
    Some(Team {
        id: id.clone(),
        provider: PROVIDER.to_string(),
        name: name.clone(),
        short_name: name.clone(),
        abbreviation: id,
        league: league.to_string(),
        sport: sport.to_string(),
        ..Team::default()
    })
}

fn team(data: &Value, league: &str, sport: &str) -> Option<Team> {
    if !data.is_object() {
        return None;
    }
    let id = data.get("id").and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let name = text(data, "name");
    if name.is_empty() {
        return None;
    }
    let abbreviation = {
        let given = text(data, "abbrev");
        if given.is_empty() {
            name.chars().take(3).flat_map(char::to_uppercase).collect()
        } else {
            given
        }
    };
    let logo = text(data, "logo");
    Some(Team {
        id,
        provider: PROVIDER.to_string(),
        name: name.clone(),
        short_name: name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: (!logo.is_empty()).then(|| logo_url(&logo)),
        ..Team::default()
    })
}

fn parse_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAMES: &str = include_str!("../../../tests/fixtures/squiggle_games.json");
    const TEAMS: &str = include_str!("../../../tests/fixtures/squiggle_teams.json");

    fn team_map() -> HashMap<String, Team> {
        teams_by_id(&serde_json::from_str(TEAMS).expect("fixture parses"), "afl", "australian-football")
    }

    #[test]
    fn games_fixture_parses_final_live_and_scheduled_games() {
        let payload: Value = serde_json::from_str(GAMES).expect("fixture parses");
        let parsed = events(&payload, "afl", "australian-football", &team_map());
        assert_eq!(parsed.len(), 3, "the game without a unixtime is skipped");

        let final_game = &parsed[0];
        assert_eq!(final_game.id, "squiggle-38494");
        assert_eq!(final_game.league, "afl");
        assert_eq!(final_game.sport, "australian-football");
        assert_eq!(final_game.start_unix, 1_772_699_400, "the unixtime field is authoritative");
        assert_eq!(final_game.status.state, StatusState::Final);
        assert_eq!(final_game.status.detail.as_deref(), Some("Full Time"));
        assert_eq!(final_game.home_score, Some(132));
        assert_eq!(final_game.away_score, Some(69));
        assert_eq!(final_game.season_type, Some(SeasonType::Regular));
        assert_eq!(final_game.name, "Carlton at Sydney");
        assert_eq!(final_game.home.provider, "squiggle");
        assert_eq!(
            final_game.home.logo_url.as_deref(),
            Some("https://squiggle.com.au/wp-content/themes/squiggle/assets/images/Sydney.png")
        );
        assert_eq!(final_game.away.abbreviation, "CAR", "an empty abbrev falls back to the name");
        assert_eq!(final_game.venue, Some(Venue { name: "S.C.G.".to_string(), ..Venue::default() }));

        let live = &parsed[1];
        assert_eq!(live.status.state, StatusState::Live);
        assert_eq!(live.status.detail.as_deref(), Some("42% complete"));
        assert_eq!(live.home_score, Some(40));
        assert_eq!(live.home.abbreviation, "ADE");

        let scheduled = &parsed[2];
        assert_eq!(scheduled.status.state, StatusState::Scheduled);
        assert_eq!(scheduled.home_score, None, "a scheduled game shows no score");
        assert_eq!(scheduled.away_score, None);
        assert_eq!(scheduled.season_type, Some(SeasonType::Postseason), "is_final marks the finals");
    }

    #[test]
    fn teams_fixture_parses_logos_and_skips_the_id_less_row() {
        let payload: Value = serde_json::from_str(TEAMS).expect("fixture parses");
        let parsed = teams(&payload, "afl", "australian-football");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].abbreviation, "ADE");
        assert_eq!(
            parsed[0].logo_url.as_deref(),
            Some("https://squiggle.com.au/wp-content/themes/squiggle/assets/images/Adelaide.png")
        );
        assert_eq!(parsed[1].abbreviation, "SYD");
        assert_eq!(
            parsed[1].logo_url.as_deref(),
            Some("https://squiggle.com.au/wp-content/themes/squiggle/assets/images/Sydney.png")
        );
        assert_eq!(parsed[2].logo_url.as_deref(), Some("https://example.test/carlton.png"));
        assert_eq!(parsed[2].provider, "squiggle");
    }

    #[test]
    fn empty_and_broken_payloads_give_no_events_and_fallback_teams_work() {
        assert_eq!(events(&serde_json::json!({}), "afl", "australian-football", &HashMap::new()), Vec::<Event>::new());
        assert_eq!(
            events(&serde_json::json!({"games": null}), "afl", "australian-football", &HashMap::new()),
            Vec::<Event>::new()
        );
        assert_eq!(teams(&serde_json::json!({}), "afl", "australian-football"), Vec::<Team>::new());

        // Without the teams lookup the names on the game itself carry the event.
        let payload: Value = serde_json::from_str(GAMES).expect("fixture parses");
        let parsed = events(&payload, "afl", "australian-football", &HashMap::new());
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].home.name, "Sydney");
        assert_eq!(parsed[0].home.logo_url, None);
        assert_eq!(parsed[0].home.abbreviation, "16");

        // Wrong-typed unixtime skips the game instead of panicking.
        let broken = serde_json::json!({"games": [
            { "id": 1, "unixtime": "tomorrow", "hteamid": 1, "hteam": "Home", "ateamid": 2, "ateam": "Away" },
            { "id": 2, "unixtime": 1772699400, "hteamid": null, "ateamid": 2, "ateam": "Away" },
            null
        ]});
        assert_eq!(events(&broken, "afl", "australian-football", &HashMap::new()), Vec::<Event>::new());
    }
}
