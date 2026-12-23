//! Parsing of HockeyTech `SiteKit` schedule, teams and seasons payloads.

use crate::{
    model::{Broadcast, Event, SeasonType, Status, StatusState, Team, Venue},
    providers::{hockeytech::PROVIDER, id_text, non_empty, text},
    time,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Season metadata of one `seasons` row, keyed by season id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeasonInfo {
    pub name: String,
    pub playoff: bool,
}

/// Every season of a `view=seasons` payload, keyed by its string season id.
#[must_use]
pub fn seasons(payload: &Value) -> HashMap<String, SeasonInfo> {
    let Some(list) = payload.pointer("/SiteKit/Seasons").and_then(Value::as_array) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for entry in list {
        let Some(id) = entry.get("season_id").and_then(id_text) else {
            continue;
        };
        let playoff = entry.get("playoff").and_then(id_text).is_some_and(|flag| flag.trim() == "1");
        out.insert(id, SeasonInfo { name: text(entry, "season_name"), playoff });
    }
    out
}

/// Every game of a `view=schedule` payload, in payload order and deduplicated
/// by game id. `seasons` supplies the canonical season type of each game.
#[must_use]
pub fn events(
    payload: &Value,
    league: &str,
    sport: &str,
    client_code: &str,
    seasons: &HashMap<String, SeasonInfo>,
) -> Vec<Event> {
    let Some(list) = payload.pointer("/SiteKit/Schedule").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| event(entry, league, sport, client_code, seasons))
        .filter(|item| seen.insert(item.id.clone()))
        .collect()
}

/// One game of a `Schedule` array, or `None` when required fields are absent.
#[must_use]
pub fn event(
    payload: &Value,
    league: &str,
    sport: &str,
    client_code: &str,
    seasons: &HashMap<String, SeasonInfo>,
) -> Option<Event> {
    let raw_id = payload.get("game_id").and_then(id_text)?;
    let id = format!("hockeytech-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;
    let start_unix = start_unix(payload)?;
    let home = team_from_game(payload, "home", league, sport, client_code)?;
    let away = team_from_game(payload, "visiting", league, sport, client_code)?;

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name: format!("{} at {}", away.name, home.name),
        start_unix,
        home,
        away,
        status: parse_status(payload),
        venue: parse_venue(payload),
        broadcasts: parse_broadcasts(payload),
        home_score: parse_score(payload.get("home_goal_count")),
        away_score: parse_score(payload.get("visiting_goal_count")),
        season_type: season_type(payload.get("season_id").and_then(id_text).as_deref(), seasons),
        ..Event::default()
    })
}

/// Every team of a `view=teamsbyseason` payload, deduplicated by team id.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str, client_code: &str) -> Vec<Team> {
    let Some(list) = payload.pointer("/SiteKit/Teamsbyseason").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| team(entry, league, sport, client_code))
        .filter(|tm| seen.insert(tm.id.clone()))
        .collect()
}

fn team_from_game(game: &Value, side: &str, league: &str, sport: &str, client_code: &str) -> Option<Team> {
    let id = game.get(format!("{side}_team")).and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let city = text(game, &format!("{side}_team_city"));
    let nickname = text(game, &format!("{side}_team_nickname"));
    let code = text(game, &format!("{side}_team_code"));
    let named = text(game, &format!("{side}_team_name"));
    let name = join_name(&city, &nickname, &named);
    if name.is_empty() {
        return None;
    }
    let short_name = if nickname.is_empty() { name.clone() } else { nickname };
    let abbreviation = if code.is_empty() { make_abbrev(&name) } else { code };
    Some(Team {
        id: id.clone(),
        provider: PROVIDER.to_string(),
        name,
        short_name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: Some(logo_url(client_code, &id)),
        ..Team::default()
    })
}

fn team(data: &Value, league: &str, sport: &str, client_code: &str) -> Option<Team> {
    if !data.is_object() {
        return None;
    }
    let id = data.get("id").and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let city = text(data, "city");
    let nickname = text(data, "nickname");
    let code = text(data, "code");
    let name = join_name(&city, &nickname, &text(data, "name"));
    if name.is_empty() {
        return None;
    }
    let short_name = if nickname.is_empty() { name.clone() } else { nickname };
    let abbreviation = if code.is_empty() { make_abbrev(&name) } else { code };
    Some(Team {
        id: id.clone(),
        provider: PROVIDER.to_string(),
        name,
        short_name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: Some(logo_url(client_code, &id)),
        ..Team::default()
    })
}

fn join_name(city: &str, nickname: &str, fallback: &str) -> String {
    match (city.is_empty(), nickname.is_empty()) {
        (false, false) => format!("{city} {nickname}"),
        (false, true) => city.to_string(),
        (true, false) => nickname.to_string(),
        (true, true) => fallback.to_string(),
    }
}

fn logo_url(client_code: &str, team_id: &str) -> String {
    format!("https://assets.leaguestat.com/{client_code}/logos/{team_id}.png")
}

fn start_unix(game: &Value) -> Option<i64> {
    if let Some(unix) = non_empty(game, "GameDateISO8601").and_then(|text| time::rfc3339_unix(&text)) {
        return Some(unix);
    }
    let date = non_empty(game, "date_played")?;
    let time_text = non_empty(game, "game_time").or_else(|| non_empty(game, "scheduled_time"))?;
    time::rfc3339_unix(&format!("{date}T{time_text}"))
}

fn parse_status(game: &Value) -> Status {
    let raw = text(game, "game_status");
    if raw.is_empty() {
        return Status::default();
    }
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("final") {
        return Status { state: StatusState::Final, detail: Some(raw), ..Status::default() };
    }
    if lower == "ppd" || lower == "postponed" {
        return Status { state: StatusState::Postponed, detail: Some("Postponed".to_string()), ..Status::default() };
    }
    if lower == "cancelled" || lower == "canceled" {
        return Status { state: StatusState::Cancelled, detail: Some(raw), ..Status::default() };
    }
    // A scheduled start reads as a clock time ("7:00 pm EST"); only a clock
    // without an am/pm marker, or a period word, means the game runs.
    if has_ampm_time(&lower) {
        return Status { state: StatusState::Scheduled, detail: None, period: None, clock: None };
    }
    if has_period_marker(&lower) {
        return Status { state: StatusState::Live, detail: Some(raw), ..Status::default() };
    }
    Status { state: StatusState::Scheduled, detail: Some(raw), ..Status::default() }
}

fn has_ampm_time(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    bytes.iter().enumerate().any(|(index, byte)| {
        let after_clock = *byte == b':' && index > 0 && bytes[index - 1].is_ascii_digit();
        after_clock && (lower[index..].contains("am") || lower[index..].contains("pm"))
    })
}

fn has_period_marker(lower: &str) -> bool {
    ["1st", "2nd", "3rd"].iter().any(|marker| lower.contains(marker))
        || lower.split(|ch: char| !ch.is_ascii_alphanumeric()).any(|word| word == "ot" || word == "so")
        || has_clock(lower)
}

fn has_clock(lower: &str) -> bool {
    lower.as_bytes().windows(2).any(|pair| pair[0].is_ascii_digit() && pair[1] == b':')
}

fn parse_venue(game: &Value) -> Option<Venue> {
    let name = text(game, "venue_name");
    if name.is_empty() {
        return None;
    }
    let location = text(game, "venue_location");
    let (city, state) = match location.split_once(',') {
        Some((city, state)) => {
            let city = city.trim();
            let state = state.trim();
            ((!city.is_empty()).then(|| city.to_string()), (!state.is_empty()).then(|| state.to_string()))
        }
        None => ((!location.is_empty()).then(|| location.clone()), None),
    };
    Some(Venue { name, city, state, country: None })
}

fn parse_broadcasts(game: &Value) -> Vec<Broadcast> {
    // A missing or non-object `broadcasters` (often an empty list) means none.
    let Some(map) = game.get("broadcasters").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out: Vec<Broadcast> = Vec::new();
    for market in ["home", "away", "national"] {
        let Some(list) = map.get(market).and_then(Value::as_array) else {
            continue;
        };
        for entry in list {
            let name = match entry {
                Value::Object(_) => non_empty(entry, "name").or_else(|| non_empty(entry, "short_name")),
                Value::String(text) => {
                    let trimmed = text.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                }
                _ => None,
            };
            if let Some(name) = name {
                if !out.iter().any(|known| known.name == name) {
                    out.push(Broadcast { name, market: Some(market.to_string()) });
                }
            }
        }
    }
    out
}

fn parse_score(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn season_type(season_id: Option<&str>, seasons: &HashMap<String, SeasonInfo>) -> Option<SeasonType> {
    let info = seasons.get(season_id?)?;
    if info.playoff {
        return Some(SeasonType::Postseason);
    }
    let name = info.name.to_ascii_lowercase();
    if ["preseason", "pre-season", "exhibition"].iter().any(|keyword| name.contains(keyword)) {
        return Some(SeasonType::Preseason);
    }
    Some(SeasonType::Regular)
}

fn make_abbrev(name: &str) -> String {
    name.split_whitespace()
        .last()
        .map(|word| word.chars().filter(|ch| ch.is_alphanumeric()).take(3).flat_map(char::to_uppercase).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEDULE: &str = include_str!("../../../tests/fixtures/hockeytech_schedule.json");
    const TEAMS: &str = include_str!("../../../tests/fixtures/hockeytech_teams.json");
    const SEASONS: &str = include_str!("../../../tests/fixtures/hockeytech_seasons.json");

    fn season_map() -> HashMap<String, SeasonInfo> { seasons(&serde_json::from_str(SEASONS).expect("fixture parses")) }

    #[test]
    fn schedule_fixture_parses_final_scheduled_and_postponed_games() {
        let payload: Value = serde_json::from_str(SCHEDULE).expect("fixture parses");
        let parsed = events(&payload, "echl", "hockey", "echl", &season_map());
        assert_eq!(parsed.len(), 3, "the game without a usable start time is skipped");

        let final_game = &parsed[0];
        assert_eq!(final_game.id, "hockeytech-25493");
        assert_eq!(final_game.league, "echl");
        assert_eq!(final_game.sport, "hockey");
        // 19:00 at UTC-4 is 23:00 UTC.
        assert_eq!(final_game.start_unix, time::rfc3339_unix("2026-10-16T23:00:00Z").unwrap());
        assert_eq!(final_game.status.state, StatusState::Final);
        assert_eq!(final_game.home_score, Some(7));
        assert_eq!(final_game.away_score, Some(4));
        assert_eq!(final_game.season_type, Some(SeasonType::Regular));
        assert_eq!(final_game.name, "Trenton Ironhawks at Trois-Rivieres Lions");
        assert_eq!(final_game.home.provider, "hockeytech");
        assert_eq!(final_game.home.name, "Trois-Rivieres Lions");
        assert_eq!(final_game.home.short_name, "Lions");
        assert_eq!(final_game.home.abbreviation, "TR");
        assert_eq!(final_game.home.logo_url.as_deref(), Some("https://assets.leaguestat.com/echl/logos/99.png"));
        assert_eq!(
            final_game.venue,
            Some(Venue {
                name: "Colisee Videotron".to_string(),
                city: Some("Trois-Rivieres".to_string()),
                state: Some("Quebec".to_string()),
                country: None,
            })
        );
        assert_eq!(
            final_game.broadcasts,
            [
                Broadcast { name: "FM 106.9".to_string(), market: Some("home".to_string()) },
                Broadcast { name: "League TV".to_string(), market: Some("national".to_string()) },
            ]
        );

        let scheduled = &parsed[1];
        assert_eq!(scheduled.status.state, StatusState::Scheduled, "an am/pm start time is not live");
        assert_eq!(scheduled.status.detail, None);
        assert_eq!(scheduled.home_score, None);
        assert_eq!(scheduled.away_score, None);
        assert_eq!(scheduled.season_type, Some(SeasonType::Postseason));
        assert_eq!(scheduled.home.abbreviation, "THU", "an empty code falls back to the last word");
        assert_eq!(scheduled.broadcasts, Vec::<Broadcast>::new(), "a list shape means no broadcasters");

        let postponed = &parsed[2];
        assert_eq!(postponed.status.state, StatusState::Postponed);
        assert_eq!(postponed.away_score, None, "a non-numeric score reads as empty");
        assert_eq!(postponed.away.short_name, "Thunder");
        assert_eq!(postponed.away.abbreviation, "THU");
    }

    #[test]
    fn teams_and_seasons_fixtures_parse() {
        let payload: Value = serde_json::from_str(TEAMS).expect("fixture parses");
        let parsed = teams(&payload, "echl", "hockey", "echl");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "Adirondack Thunder");
        assert_eq!(parsed[0].abbreviation, "ADK");
        assert_eq!(parsed[1].name, "Trois-Rivieres Lions");

        let map = season_map();
        assert_eq!(map.len(), 3);
        assert!(!map["78"].playoff);
        assert!(map["79"].playoff);
        assert_eq!(
            season_type(Some("80"), &map),
            Some(SeasonType::Preseason),
            "a preseason name wins over the playoff flag"
        );
        assert_eq!(season_type(Some("missing"), &map), None);
        assert_eq!(season_type(None, &map), None);
    }

    #[test]
    fn empty_and_broken_payloads_give_no_events_and_live_status_reads() {
        let empty = seasons(&serde_json::json!({}));
        assert_eq!(events(&serde_json::json!({}), "echl", "hockey", "echl", &empty), Vec::<Event>::new());
        assert_eq!(
            events(&serde_json::json!({"SiteKit": {"Schedule": null}}), "echl", "hockey", "echl", &empty),
            Vec::<Event>::new()
        );
        assert_eq!(teams(&serde_json::json!({"SiteKit": {}}), "echl", "hockey", "echl"), Vec::<Team>::new());

        for (status_text, expected) in [
            ("15:23 1st", StatusState::Live),
            ("2nd", StatusState::Live),
            ("Final OT", StatusState::Final),
            ("Cancelled", StatusState::Cancelled),
            ("", StatusState::Scheduled),
        ] {
            let game = serde_json::json!({
                "game_id": "1", "GameDateISO8601": "2026-10-16T23:00:00Z", "game_status": status_text,
                "home_team": "1", "home_team_city": "Home", "visiting_team": "2", "visiting_team_city": "Away"
            });
            let parsed = event(&game, "echl", "hockey", "echl", &empty).expect("game parses");
            assert_eq!(parsed.status.state, expected, "status `{status_text}`");
        }
    }
}
