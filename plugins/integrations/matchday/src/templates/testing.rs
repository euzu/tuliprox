//! Builders for unit tests.
//!
//! Events and teams are built through their JSON shape, so a new optional
//! model field needs no edit here and the builders exercise deserialization.

use crate::model::{Bout, Event, RacingResult, RacingSession, Team, TeamStats, Venue};
use serde_json::json;

/// A team from its display fields.
pub(crate) fn team(id: &str, name: &str, short: &str, abbrev: &str, league: &str, sport: &str) -> Team {
    serde_json::from_value(json!({
        "id": id,
        "provider": "espn",
        "name": name,
        "short_name": short,
        "abbreviation": abbrev,
        "league": league,
        "sport": sport,
    }))
    .expect("a team fixture is valid")
}

/// A team with a logo.
pub(crate) fn team_with_logo(
    id: &str,
    name: &str,
    short: &str,
    abbrev: &str,
    league: &str,
    sport: &str,
    logo_url: &str,
) -> Team {
    let mut team = team(id, name, short, abbrev, league, sport);
    team.logo_url = Some(logo_url.to_string());
    team
}

/// An event with the two sides and a place to start from.
pub(crate) fn event(home: Team, away: Team, league: &str, sport: &str, start_unix: i64) -> Event {
    serde_json::from_value(json!({
        "id": "e1",
        "league": league,
        "sport": sport,
        "name": format!("{} at {}", away.name, home.name),
        "short_name": format!("{} @ {}", away.abbreviation, home.abbreviation),
        "start_unix": start_unix,
        "home": home,
        "away": away,
        "status": { "state": "scheduled" },
    }))
    .expect("an event fixture is valid")
}

/// The venue/tournament/racing extras an event fixture carries.
pub(crate) fn with_venue(event: &mut Event, name: &str, city: &str, state: &str) {
    event.venue = Some(Venue {
        name: name.to_string(),
        city: Some(city.to_string()),
        state: Some(state.to_string()),
        country: None,
    });
}

/// A finished game with scores.
pub(crate) fn final_event(mut event: Event, home_score: i64, away_score: i64) -> Event {
    event.status.state = crate::model::StatusState::Final;
    event.home_score = Some(home_score);
    event.away_score = Some(away_score);
    event
}

/// Team statistics from a record.
pub(crate) fn stats(record: &str) -> TeamStats {
    let parts: Vec<i64> = record.split('-').filter_map(|part| part.parse().ok()).collect();
    let mut stats = TeamStats { record: record.to_string(), ..TeamStats::default() };
    if let Some(wins) = parts.first() {
        stats.wins = *wins;
    }
    if let Some(losses) = parts.get(1) {
        stats.losses = *losses;
    }
    if let Some(ties) = parts.get(2) {
        stats.ties = *ties;
    }
    stats
}

/// A bout on a combat card.
pub(crate) fn bout(fighter1: &str, fighter2: &str, segment: &str, order: i64) -> Bout {
    Bout { fighter1: fighter1.to_string(), fighter2: fighter2.to_string(), segment: segment.to_string(), order }
}

/// A racing result.
pub(crate) fn racing_result(
    driver: &str,
    team: Option<&str>,
    position: Option<i64>,
    fastest_lap: bool,
) -> RacingResult {
    RacingResult {
        driver_name: driver.to_string(),
        team_name: team.map(str::to_string),
        position,
        grid_position: None,
        points: None,
        fastest_lap,
        status: None,
    }
}

/// A racing session.
pub(crate) fn racing_session(code: &str, name: &str, start_unix: i64, results: Vec<RacingResult>) -> RacingSession {
    RacingSession { code: code.to_string(), name: name.to_string(), start_unix, results }
}
