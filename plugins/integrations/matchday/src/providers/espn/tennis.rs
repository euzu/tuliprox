//! Tennis parsing: one event per match.
//!
//! ESPN's tennis scoreboard returns one event per tournament, with the matches
//! nested below `groupings[].competitions[]`. The plugin models one event per
//! match, so each match carries its own start time, its two players (or doubles
//! pairs), its round and its court.
//!
//! Grand slams appear verbatim on both the ATP and the WTA endpoint with every
//! grouping, so each league keeps only its own draw types. ESPN's competition
//! ids are unstable and would churn channels, so a match id is derived from the
//! tournament, the UTC date and the player pair instead.

use crate::{
    model::{Event, StatusState, Team, Venue},
    providers::espn::{parse, PROVIDER},
    templates::naming,
    time,
};
use chrono_tz::UTC;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, fmt::Write as _};

/// The draw types each league keeps: the two singles and doubles groupings, so
/// an ATP and a WTA subscription never double a slam match.
const ATP_GROUPINGS: [&str; 3] = ["mens-singles", "mens-doubles", "mixed-doubles"];
const WTA_GROUPINGS: [&str; 2] = ["womens-singles", "womens-doubles"];

/// Every match of a tennis scoreboard payload that starts on `day`, in payload
/// order.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str, day: i64) -> Vec<Event> {
    let Some(target_date) = time::date_of_key(day) else {
        return Vec::new();
    };
    let Some(tournaments) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    tournaments.iter().flat_map(|tournament| tournament_matches(tournament, league, sport, target_date)).collect()
}

/// Every match of one tournament that starts on `target_date`.
fn tournament_matches(payload: &Value, league: &str, sport: &str, target_date: chrono::NaiveDate) -> Vec<Event> {
    let Some(tournament_id) = parse::non_empty(payload, "id") else {
        return Vec::new();
    };
    let Some(tournament_name) = parse::non_empty(payload, "shortName").or_else(|| parse::non_empty(payload, "name"))
    else {
        return Vec::new();
    };
    let Some(groupings) = payload.get("groupings").and_then(Value::as_array) else {
        return Vec::new();
    };
    let tournament = Tournament {
        id: &tournament_id,
        name: &tournament_name,
        venue_name: payload.get("venue").and_then(|venue| parse::non_empty(venue, "displayName")),
        is_major: payload.get("major").and_then(Value::as_bool).unwrap_or(false),
        league,
        sport,
        target_date,
    };
    let allowed = allowed_groupings(league);

    let mut seen = HashSet::new();
    let mut events = Vec::new();
    for grouping in groupings {
        let info = grouping.get("grouping");
        let slug = info.map_or_else(String::new, |info| parse::text(info, "slug"));
        if allowed.is_some_and(|allowed| !allowed.contains(&slug.as_str())) {
            continue;
        }
        let draw_type = info.and_then(|info| parse::non_empty(info, "displayName")).unwrap_or_else(|| slug.clone());
        let Some(competitions) = grouping.get("competitions").and_then(Value::as_array) else {
            continue;
        };
        for competition in competitions {
            let Some(event) = tennis_match(competition, &draw_type, &tournament) else {
                continue;
            };
            if seen.insert(event.id.clone()) {
                events.push(event);
            }
        }
    }
    events
}

/// The context every match of one tournament shares.
struct Tournament<'a> {
    id: &'a str,
    name: &'a str,
    venue_name: Option<String>,
    is_major: bool,
    league: &'a str,
    sport: &'a str,
    target_date: chrono::NaiveDate,
}

/// The draw types a league subscribes to, or `None` for a league that keeps
/// every grouping.
fn allowed_groupings(league: &str) -> Option<&'static [&'static str]> {
    if league.eq_ignore_ascii_case("atp") {
        Some(&ATP_GROUPINGS)
    } else if league.eq_ignore_ascii_case("wta") {
        Some(&WTA_GROUPINGS)
    } else {
        None
    }
}

/// One match, or `None` when it starts on another day or lacks two players.
fn tennis_match(competition: &Value, draw_type: &str, tournament: &Tournament<'_>) -> Option<Event> {
    let start_unix = parse::non_empty(competition, "date").and_then(|date| time::rfc3339_unix(&date))?;
    if time::local_date(&UTC, start_unix) != Some(tournament.target_date) {
        return None;
    }
    let competitors = competition.get("competitors").and_then(Value::as_array)?;
    if competitors.len() != 2 {
        return None;
    }
    let mut competitors: Vec<&Value> = competitors.iter().collect();
    competitors.sort_by_key(|competitor| parse::number(competitor.get("order")).unwrap_or(0));
    let first = player(competitors.first()?, tournament.league, tournament.sport)?;
    let second = player(competitors.get(1)?, tournament.league, tournament.sport)?;
    let id = match_id(tournament.id, start_unix, &first, &second);
    let (home, away) = if competitors.first().is_some_and(|competitor| is_home(competitor)) {
        (first, second)
    } else {
        (second, first)
    };

    let status = parse::status(competition.get("status"));
    let venue = parse::venue(competition.get("venue")).or_else(|| {
        let name = tournament.venue_name.clone()?;
        Some(Venue { name, ..Venue::default() })
    });
    let court = competition.get("venue").and_then(|venue| parse::non_empty(venue, "court"));
    let round_name = competition.get("round").and_then(|round| parse::non_empty(round, "displayName"));
    let game_recap = if status.state == StatusState::Final {
        competition
            .get("notes")
            .and_then(Value::as_array)
            .and_then(|notes| notes.first())
            .map_or_else(String::new, |note| parse::text(note, "text"))
    } else {
        String::new()
    };
    let tournament_key = tournament.id.split('-').next().filter(|part| !part.is_empty());

    Some(Event {
        id,
        league: tournament.league.to_string(),
        sport: tournament.sport.to_string(),
        name: format!("{}: {} vs {}", tournament.name, away.name, home.name),
        short_name: format!("{} vs {}", away.short_name, home.short_name),
        start_unix,
        home,
        away,
        status,
        venue,
        broadcasts: parse::broadcasts(competition.get("broadcasts")),
        game_recap,
        tournament_id: tournament_key.map(str::to_string),
        tournament_name: Some(tournament.name.to_string()),
        round_name,
        court,
        draw_type: Some(draw_type.to_string()),
        is_major: tournament.is_major,
        ..Event::default()
    })
}

/// A deterministic match id: the tournament, the UTC date and the sorted player
/// pair. ESPN's own competition ids churn between fetches.
fn match_id(tournament_id: &str, start_unix: i64, first: &Team, second: &Team) -> String {
    let mut pair = [first.id.as_str(), second.id.as_str()];
    pair.sort_unstable();
    let key = time::local_date(&UTC, start_unix).map_or(0, time::key_of);
    let mut hasher = Sha256::new();
    hasher.update(pair.join("|").as_bytes());
    let digest = hasher.finalize();
    let mut suffix = String::with_capacity(10);
    for byte in digest.iter().take(5) {
        let _ = write!(suffix, "{byte:02x}");
    }
    format!("{tournament_id}-{key:08}-{suffix}")
}

/// Whether ESPN marks a competitor as the home slot.
fn is_home(competitor: &Value) -> bool {
    competitor.get("homeAway").and_then(Value::as_str).is_some_and(|side| side.eq_ignore_ascii_case("home"))
}

/// A player (or a doubles pair) as a team. The id is name-derived because ESPN
/// leaves tennis athlete ids null.
fn player(competitor: &Value, league: &str, sport: &str) -> Option<Team> {
    let athlete = competitor.get("athlete").unwrap_or(competitor);
    let name = parse::non_empty(athlete, "displayName")
        .or_else(|| competitor.get("roster").and_then(|roster| parse::non_empty(roster, "displayName")))?;
    let short_name = parse::non_empty(athlete, "shortName").unwrap_or_else(|| name.clone());
    let abbreviation = naming::surnames(&name);
    let slug: String =
        name.to_lowercase().chars().filter(|character| character.is_alphanumeric() || *character == ' ').collect();
    Some(Team {
        id: format!("player_{}", slug.replace(' ', "_")),
        provider: PROVIDER.to_string(),
        name,
        short_name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        ..Team::default()
    })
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
        model::Broadcast,
    };
    use chrono::NaiveDate;
    use serde_json::json;
    use std::collections::BTreeMap;

    const SCOREBOARD_ATP: &str = include_str!("../../../tests/fixtures/espn_scoreboard_atp.json");

    fn parsed(source: &str, league: &str, day: i64) -> Vec<Event> {
        let payload: Value = serde_json::from_str(source).expect("the fixture is json");
        events(&payload, league, "tennis", day)
    }

    #[test]
    fn a_singles_match_carries_its_players_round_court_and_recap() {
        let matches = parsed(SCOREBOARD_ATP, "atp", 20241103);
        assert_eq!(matches.len(), 2, "the atp draw keeps the men's singles and doubles finals");
        let event = &matches[0];
        assert_eq!(event.id, "352-2024-20241103-60ac75fed0");
        assert_eq!(event.league, "atp");
        assert_eq!(event.sport, "tennis");
        assert_eq!(event.name, "Paris Masters: Jannik Sinner vs Alexander Zverev");
        assert_eq!(event.short_name, "J. Sinner vs A. Zverev");
        assert_eq!(event.start_unix, 1_730_642_400, "2024-11-03T14:00Z");
        assert_eq!(event.home.id, "player_alexander_zverev");
        assert_eq!(event.home.name, "Alexander Zverev");
        assert_eq!(event.home.abbreviation, "Zverev");
        assert_eq!(event.away.id, "player_jannik_sinner");
        assert_eq!(event.away.name, "Jannik Sinner");
        assert_eq!(event.away.abbreviation, "Sinner");
        assert_eq!(event.status.state, StatusState::Final);
        assert_eq!(event.tournament_id.as_deref(), Some("352"));
        assert_eq!(event.tournament_name.as_deref(), Some("Paris Masters"));
        assert_eq!(event.round_name.as_deref(), Some("Final"));
        assert_eq!(event.court.as_deref(), Some("Court Central"));
        assert_eq!(event.draw_type.as_deref(), Some("Men's Singles"));
        assert!(!event.is_major);
        assert_eq!(event.venue.as_ref().map(|venue| venue.name.as_str()), Some("Paris, France"));
        assert_eq!(
            event.broadcasts,
            [Broadcast { name: "Tennis Channel".to_string(), market: Some("national".to_string()) }]
        );
        assert_eq!(event.game_recap, "Sinner (ITA) bt Zverev (GER) 6-4 7-5");
    }

    #[test]
    fn a_doubles_match_reads_its_roster_pairs() {
        let matches = parsed(SCOREBOARD_ATP, "atp", 20241103);
        let doubles = &matches[1];
        assert_eq!(doubles.id, "352-2024-20241103-c3c7f72592");
        assert_eq!(doubles.draw_type.as_deref(), Some("Men's Doubles"));
        assert_eq!(doubles.name, "Paris Masters: Hugo Nys / Edouard Roger-Vasselin vs Wesley Koolhof / Nikola Mektic");
        assert_eq!(doubles.home.name, "Wesley Koolhof / Nikola Mektic");
        assert_eq!(doubles.away.name, "Hugo Nys / Edouard Roger-Vasselin");
        assert_eq!(doubles.home.abbreviation, "Koolhof/Mektic");
        assert_eq!(doubles.away.abbreviation, "Nys/Roger-Vasselin");
        assert_eq!(doubles.court.as_deref(), Some("Court 1"));
        assert_eq!(doubles.status.state, StatusState::Scheduled);
        assert_eq!(doubles.game_recap, "", "a scheduled match has no result line");
        assert_eq!(doubles.venue.as_ref().map(|venue| venue.name.as_str()), Some("Paris, France"));
    }

    #[test]
    fn a_league_keeps_only_its_own_draw_types() {
        let atp = parsed(SCOREBOARD_ATP, "atp", 20241103);
        assert_eq!(
            atp.iter().map(|event| event.draw_type.as_deref().unwrap_or_default()).collect::<Vec<_>>(),
            ["Men's Singles", "Men's Doubles"]
        );
        let wta = parsed(SCOREBOARD_ATP, "wta", 20241103);
        assert_eq!(wta.len(), 1);
        assert_eq!(wta[0].draw_type.as_deref(), Some("Women's Singles"));
        assert_eq!(wta[0].name, "Paris Masters: Iga Swiatek vs Coco Gauff");
    }

    #[test]
    fn matches_of_another_day_are_sliced_off() {
        let day_one = parsed(SCOREBOARD_ATP, "atp", 20241102);
        assert_eq!(day_one.len(), 1);
        assert_eq!(day_one[0].id, "352-2024-20241102-85137552d7");
        assert_eq!(day_one[0].round_name.as_deref(), Some("Semifinals"));
        assert_eq!(day_one[0].home.name, "Carlos Alcaraz");
        assert_eq!(day_one[0].away.name, "Alex de Minaur");
    }

    #[test]
    fn an_unknown_league_keeps_every_grouping() {
        let all = parsed(SCOREBOARD_ATP, "itf", 20241103);
        assert_eq!(all.len(), 3, "the two men's finals and the women's final");
    }

    #[test]
    fn the_home_side_is_read_from_the_homeaway_field() {
        let payload = json!({"events": [{
            "id": "188-2026",
            "shortName": "Wimbledon",
            "groupings": [{"grouping": {"displayName": "Men's Singles", "slug": "mens-singles"}, "competitions": [{
                "id": "1",
                "date": "2026-06-29T12:30Z",
                "status": {"type": {"state": "pre", "description": "Scheduled"}},
                "competitors": [
                    {"homeAway": "home", "order": 1, "athlete": {"displayName": "Zhizhen Zhang", "shortName": "Z. Zhang"}},
                    {"homeAway": "away", "order": 2, "athlete": {"displayName": "Cameron Norrie", "shortName": "C. Norrie"}}
                ]
            }]}]
        }]});
        let matches = events(&payload, "atp", "tennis", 20260629);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].home.name, "Zhizhen Zhang");
        assert_eq!(matches[0].away.name, "Cameron Norrie");
        assert_eq!(matches[0].name, "Wimbledon: Cameron Norrie vs Zhizhen Zhang");
    }

    #[test]
    fn a_payload_without_matches_yields_nothing() {
        assert!(events(&json!({}), "atp", "tennis", 20241103).is_empty());
        assert!(events(&json!({"id": "352-2024", "shortName": "Paris"}), "atp", "tennis", 20241103).is_empty());
        let payload = json!({"events": [{"id": "352-2024", "shortName": "Paris", "groupings": [{"competitions": [
            {"date": "2024-11-03T14:00Z", "competitors": [{"athlete": {"displayName": "Only One"}}]},
            {"date": "2024-11-03T14:00Z", "competitors": [
                {"athlete": {"displayName": "A Player"}}, {"athlete": {"displayName": "B Player"}}, {"athlete": {"displayName": "C Player"}}]}
        ]}]}]});
        assert!(events(&payload, "atp", "tennis", 20241103).is_empty());
        assert!(events(&payload, "atp", "tennis", 20241199).is_empty(), "an impossible day has no matches");
    }

    #[test]
    fn a_parsed_match_reaches_the_tennis_matcher() {
        let day_matches = parsed(SCOREBOARD_ATP, "atp", 20241103);
        let pool = BTreeMap::from([("atp".to_string(), day_matches)]);
        let config =
            MatcherConfig { search_leagues: vec!["atp".to_string()], user_tz: UTC, ..MatcherConfig::default() };
        let mut matcher =
            StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), pool, StreamMatchCache::new());
        let target = NaiveDate::from_ymd_opt(2024, 11, 3).expect("the match day is a valid date");
        let outcomes = matcher.match_stream(1, "ATP Paris: Sinner vs Zverev", target);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].is_matched(), "{:?}", outcomes[0].failed_reason);
        assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("352-2024-20241103-60ac75fed0"));
        assert_eq!(outcomes[0].match_method, Some(MatchMethod::Direct), "surnames are the whole side");
    }
}
