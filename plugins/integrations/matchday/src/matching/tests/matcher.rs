//! Stream matcher tests: fingerprints, the caches, routing and end-to-end
//! matching over an event pool.

use super::support::{day, event, identity_index, team, unix};
use crate::matching::{
    detection::DetectionKeywords,
    matcher::{compute_fingerprint, MatcherConfig, StreamMatchCache, StreamMatcher, FAILED_MATCH_EVENT_ID},
    result::{FailedReason, FilteredReason, MatchMethod, ResultCategory},
};
use std::collections::BTreeMap;

fn events_map(events: Vec<(&str, crate::model::Event)>) -> BTreeMap<String, Vec<crate::model::Event>> {
    let mut map: BTreeMap<String, Vec<crate::model::Event>> = BTreeMap::new();
    for (league, event) in events {
        map.entry(league.to_string()).or_default().push(event);
    }
    map
}

fn config(leagues: &[&str]) -> MatcherConfig {
    MatcherConfig {
        search_leagues: leagues.iter().map(|league| (*league).to_string()).collect(),
        user_tz: chrono_tz::UTC,
        ..MatcherConfig::default()
    }
}

fn matcher<'a>(
    config: MatcherConfig,
    events: BTreeMap<String, Vec<crate::model::Event>>,
    aliases: &'a [crate::matching::team_matcher::UserAlias],
) -> StreamMatcher<'a> {
    StreamMatcher::new(
        config,
        Some(identity_index()),
        aliases,
        DetectionKeywords::builtin(),
        events,
        StreamMatchCache::new(),
    )
}

fn giants_mariners(today: chrono::NaiveDate) -> crate::model::Event {
    event(
        "mlb-1",
        team("San Francisco Giants", "Giants", "SF", "mlb", "baseball"),
        team("Seattle Mariners", "Mariners", "SEA", "mlb", "baseball"),
        unix(today, 19, 0),
        "mlb",
        "baseball",
    )
}

#[test]
fn the_fingerprint_is_the_first_16_hex_digits_of_the_sha256() {
    assert_eq!(compute_fingerprint(1, 1, "Test Stream"), "397a8f9cbddde21f");
    assert_eq!(compute_fingerprint(7, 42, "NFL: Bills vs Chiefs"), "929e59b3ff782d94");
    assert_ne!(compute_fingerprint(1, 1, "Test Stream"), compute_fingerprint(1, 1, "Test Stream "));
    assert_eq!(compute_fingerprint(1, 2, "Test Stream").len(), 16);
}

#[test]
fn a_match_is_remembered_and_a_user_correction_is_pinned() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut cache = StreamMatchCache::new();
    cache.set_match("abc", &game, "mlb", MatchMethod::Fuzzy, 3);
    let entry = cache.get("abc").expect("a stored match");
    assert_eq!(entry.event_id, "mlb-1");
    assert_eq!(entry.match_method.as_deref(), Some("fuzzy"));
    assert_eq!(entry.last_seen_generation, 3);

    cache.set_user_correction("abc", Some(&game), Some("mlb"));
    cache.set_match("abc", &game, "nba", MatchMethod::Cache, 9);
    let entry = cache.get("abc").expect("the pinned entry");
    assert!(entry.user_corrected);
    assert_eq!(entry.league, "mlb");
}

#[test]
fn a_user_skip_is_recognised() {
    let mut cache = StreamMatchCache::new();
    cache.set_user_correction("skip-me", None, None);
    assert!(cache.is_user_skipped("skip-me"));
    assert!(!cache.is_user_skipped("other"));
}

#[test]
fn failures_expire_before_matches_and_pins_never_expire() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut cache = StreamMatchCache::new();
    cache.set_match("match", &game, "mlb", MatchMethod::Fuzzy, 1);
    cache.set_failed("failed", FailedReason::NoEventFound, None, 1, "");
    cache.set_user_correction("pinned", Some(&game), Some("mlb"));
    assert_eq!(cache.purge_stale(3), 0, "nothing is older than the failed TTL yet");
    assert_eq!(cache.purge_stale(4), 1, "the failure expired");
    assert!(cache.get("failed").is_none());
    assert!(cache.get("match").is_some());
    assert_eq!(cache.purge_stale(7), 1, "the match expired");
    assert!(cache.get("pinned").is_some());
    assert_eq!(cache.len(), 1);
}

#[test]
fn clearing_failures_keeps_matches_and_pins() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut cache = StreamMatchCache::new();
    cache.set_match("match", &game, "mlb", MatchMethod::Fuzzy, 1);
    cache.set_failed("failed", FailedReason::Team1NotFound, None, 1, "");
    cache.set_user_correction("pinned", Some(&game), Some("mlb"));
    assert_eq!(cache.clear_failed(), 1);
    assert!(cache.get("failed").is_none());
    assert!(cache.get("match").is_some());
    assert!(cache.get("pinned").is_some());
}

#[test]
fn the_cache_round_trips_through_json() {
    let today = day(2026, 9, 27);
    let mut cache = StreamMatchCache::new();
    cache.set_match("abc", &giants_mariners(today), "mlb", MatchMethod::Fuzzy, 2);
    let json = serde_json::to_string(&cache).expect("the cache serializes");
    let restored: StreamMatchCache = serde_json::from_str(&json).expect("the cache deserializes");
    assert_eq!(restored, cache);
}

#[test]
fn a_team_vs_team_stream_matches_through_the_full_pipeline() {
    let today = day(2026, 9, 27);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", giants_mariners(today))]), &[]);
    let outcomes = matcher.match_stream(1, "San Francisco Giants vs Seattle Mariners", today);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].category, ResultCategory::Matched);
    assert_eq!(outcomes[0].match_method, Some(MatchMethod::Fuzzy));
    assert_eq!(outcomes[0].detected_league.as_deref(), Some("mlb"));
    assert_eq!(outcomes[0].stream_name.as_deref(), Some("San Francisco Giants vs Seattle Mariners"));
}

#[test]
fn a_second_run_answers_from_the_positive_cache() {
    let today = day(2026, 9, 27);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", giants_mariners(today))]), &[]);
    let _ = matcher.match_stream(1, "Giants vs Mariners", today);
    let outcomes = matcher.match_stream(1, "Giants vs Mariners", today);
    assert_eq!(outcomes[0].category, ResultCategory::Matched);
    assert_eq!(outcomes[0].match_method, Some(MatchMethod::Cache));
    assert_eq!(outcomes[0].origin_match_method.as_deref(), Some("fuzzy"));
}

#[test]
fn an_upcoming_cached_event_is_served_only_on_the_streams_own_day() {
    let today = day(2026, 11, 27);
    let tomorrow = day(2026, 11, 28);
    let game = event(
        "mlb-2",
        team("San Francisco Giants", "Giants", "SF", "mlb", "baseball"),
        team("Seattle Mariners", "Mariners", "SEA", "mlb", "baseball"),
        unix(tomorrow, 19, 0),
        "mlb",
        "baseball",
    );
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", game)]), &[]);
    let stream = "Giants vs Mariners Nov 28";
    assert_eq!(matcher.match_stream(1, stream, today)[0].match_method, Some(MatchMethod::Fuzzy));
    let cached = matcher.match_stream(1, stream, today);
    assert_eq!(cached[0].match_method, Some(MatchMethod::Cache));

    // A dateless stream cannot pin an upcoming event to the day it names.
    let dateless = "Giants vs Mariners";
    let _ = matcher.match_stream(2, dateless, today);
    let again = matcher.match_stream(2, dateless, today);
    assert_eq!(again[0].match_method, Some(MatchMethod::Fuzzy));
}

#[test]
fn a_stable_failure_is_replayed_from_the_negative_cache() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", game)]), &[]);
    // Two real NHL teams offered to an MLB-only run.
    let stream = "Tampa Bay Lightning vs Detroit Red Wings";
    let first = matcher.match_stream(1, stream, today);
    assert_eq!(first[0].failed_reason, Some(FailedReason::FixtureNotInLeague), "{:?}", first[0].detail);
    let second = matcher.match_stream(1, stream, today);
    assert_eq!(second[0].failed_reason, Some(FailedReason::FixtureNotInLeague));
    assert_eq!(second[0].detail.as_deref(), Some("replayed from the negative cache"));
}

#[test]
fn a_match_clears_the_negative_verdict_for_that_stream() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", game)]), &[]);
    let _ = matcher.match_stream(1, "Giants vs Mariners", today);
    let again = matcher.match_stream(1, "Giants vs Mariners", today);
    assert!(again[0].is_matched());
    assert!(matcher
        .cache()
        .get(&compute_fingerprint(1, 1, "Giants vs Mariners"))
        .is_some_and(|entry| entry.event_id != FAILED_MATCH_EVENT_ID));
}

#[test]
fn a_cached_failure_from_another_schedule_fingerprint_is_discarded() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut cache = StreamMatchCache::new();
    let fingerprint = compute_fingerprint(1, 1, "Giants vs Mariners");
    cache.set_failed(&fingerprint, FailedReason::Team1NotFound, None, 1, "schedule-old");
    let settings = MatcherConfig { data_fingerprint: "schedule-new".to_string(), ..config(&["mlb"]) };
    let mut matcher = StreamMatcher::new(
        settings,
        Some(identity_index()),
        &[],
        DetectionKeywords::builtin(),
        events_map(vec![("mlb", game)]),
        cache,
    );
    let outcomes = matcher.match_stream(1, "Giants vs Mariners", today);
    assert_eq!(outcomes[0].category, ResultCategory::Matched, "{:?}", outcomes[0].failed_reason);
}

#[test]
fn a_league_hint_outside_the_group_is_filtered() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut matcher = matcher(config(&["mlb", "nba"]), events_map(vec![("mlb", game)]), &[]);
    let outcomes = matcher.match_stream(1, "NFL: Bills vs Chiefs", today);
    assert_eq!(outcomes[0].category, ResultCategory::Filtered);
    assert_eq!(outcomes[0].filtered_reason, Some(FilteredReason::LeagueNotIncluded));
}

#[test]
fn event_card_and_racing_streams_filter_without_a_matching_league() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", game)]), &[]);
    for stream in ["UFC 310: Jones vs Miocic", "UFC Fight Night: Main Card"] {
        let outcomes = matcher.match_stream(1, stream, today);
        assert_eq!(outcomes[0].category, ResultCategory::Filtered, "{stream}");
        assert_eq!(outcomes[0].filtered_reason, Some(FilteredReason::LeagueNotIncluded), "{stream}");
    }
}

#[test]
fn a_placeholder_is_filtered_not_failed() {
    let today = day(2026, 9, 27);
    let mut matcher = matcher(config(&["mlb"]), BTreeMap::new(), &[]);
    let outcomes = matcher.match_stream(1, "ESPN+ 45", today);
    assert_eq!(outcomes[0].category, ResultCategory::Filtered);
    assert_eq!(outcomes[0].filtered_reason, Some(FilteredReason::NotEvent));
}

#[test]
fn team_only_streams_are_gated_by_the_team_streams_switch() {
    let target = day(2026, 3, 1);
    let game = event(
        "401",
        team("Milwaukee Brewers", "Milwaukee", "MIL", "mlb", "baseball"),
        team("Chicago Cubs", "Chicago", "CHC", "mlb", "baseball"),
        unix(target, 20, 0),
        "mlb",
        "baseball",
    );
    let mut disabled = matcher(config(&["mlb"]), events_map(vec![("mlb", game.clone())]), &[]);
    let outcomes = disabled.match_stream(1, "MLB | Milwaukee Brewers", target);
    assert_eq!(outcomes[0].filtered_reason, Some(FilteredReason::NotEvent));

    let mut enabled_config = config(&["mlb"]);
    enabled_config.team_streams_enabled = true;
    let mut enabled = matcher(enabled_config, events_map(vec![("mlb", game)]), &[]);
    let outcomes = enabled.match_stream(1, "MLB | Milwaukee Brewers", target);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].is_matched());
    assert_eq!(outcomes[0].matched_side.as_deref(), Some("home"));
}

#[test]
fn a_batch_keeps_input_order_and_stream_ids() {
    let today = day(2026, 9, 27);
    let game = giants_mariners(today);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", game)]), &[]);
    let streams = vec![(7, "Giants vs Mariners".to_string()), (9, "ESPN+ 45".to_string())];
    let results = matcher.match_streams(&streams, today);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].0, 7);
    assert!(results[0].1[0].is_matched());
    assert_eq!(results[1].0, 9);
    assert_eq!(results[1].1[0].stream_id, Some(9));
}

#[test]
fn an_event_card_stream_routes_to_the_card_matcher() {
    let today = day(2026, 9, 27);
    let mut card = event(
        "ufc-315",
        team("Belal Muhammad", "Muhammad", "BM", "ufc", "mma"),
        team("Jack Della Maddalena", "Maddalena", "JDM", "ufc", "mma"),
        unix(today, 22, 0),
        "ufc",
        "mma",
    );
    card.name = "UFC 315: Muhammad vs Della Maddalena".to_string();
    let mut matcher = matcher(config(&["ufc"]), events_map(vec![("ufc", card)]), &[]);
    let outcomes = matcher.match_stream(1, "UFC 315: Main Card", today);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].is_matched());
    assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("ufc-315"));
    let cached = matcher.cache().get(&compute_fingerprint(1, 1, "UFC 315: Main Card"));
    assert!(cached.is_some_and(|entry| entry.event_id == "ufc-315"));
}

#[test]
fn a_racing_stream_routes_to_the_racing_matcher() {
    let today = day(2026, 9, 27);
    let mut race = event(
        "monaco",
        team("Race", "Race", "R", "f1", "racing"),
        team("Race", "Race", "R", "f1", "racing"),
        unix(today, 13, 0),
        "f1",
        "racing",
    );
    race.name = "Monaco Grand Prix".to_string();
    race.short_name = "Monaco Grand Prix".to_string();
    race.circuit_name = Some("Circuit de Monaco".to_string());
    let mut matcher = matcher(config(&["f1"]), events_map(vec![("f1", race)]), &[]);
    let outcomes = matcher.match_stream(1, "F1: Monaco Grand Prix", today);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].is_matched(), "{:?}", outcomes[0].detail);
    assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("monaco"));
}

#[test]
fn a_tennis_stream_routes_to_the_tennis_matcher() {
    let today = day(2026, 9, 27);
    let home = crate::model::Team {
        id: "norrie".to_string(),
        provider: "espn".to_string(),
        name: "Cameron Norrie".to_string(),
        abbreviation: "Norrie".to_string(),
        league: "atp".to_string(),
        sport: "tennis".to_string(),
        ..crate::model::Team::default()
    };
    let away = crate::model::Team {
        id: "zheng".to_string(),
        provider: "espn".to_string(),
        name: "Qinwen Zheng".to_string(),
        abbreviation: "Zheng".to_string(),
        league: "atp".to_string(),
        sport: "tennis".to_string(),
        ..crate::model::Team::default()
    };
    let mut tennis = event("188-1", home, away, unix(today, 12, 30), "atp", "tennis");
    tennis.tournament_name = Some("Wimbledon".to_string());
    let mut matcher = matcher(config(&["atp"]), events_map(vec![("atp", tennis)]), &[]);
    let outcomes = matcher.match_stream(1, "Wimbledon: Zheng vs Norrie", today);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].is_matched(), "{:?}", outcomes[0].detail);
}

#[test]
fn an_all_star_stream_routes_to_the_all_star_matcher() {
    let today = day(2026, 9, 27);
    let all_star = event(
        "as",
        team("National All-Stars", "National", "NAT", "mlb", "baseball"),
        team("American All-Stars", "American", "AMR", "mlb", "baseball"),
        unix(today, 23, 0),
        "mlb",
        "baseball",
    );
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", all_star)]), &[]);
    let outcomes = matcher.match_stream(1, "MLB All-Star Game", today);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].is_matched(), "{:?}", outcomes[0].detail);
    assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("as"));
}

#[test]
fn a_custom_date_regex_is_learned_and_trusted() {
    use crate::matching::classifier::CustomRegexConfig;
    let mut custom = CustomRegexConfig::default().with_date(r"(?P<date>\d{1,2}/\d{1,2}/\d{4})");
    let names = vec!["Giants vs Mariners 16/07/2026".to_string(), "Giants vs Mariners 03/08/2026".to_string()];
    custom.learn_date_format(&names, day(2026, 7, 20));
    assert_eq!(custom.learned_date_formats(), Some(&["%d/%m/%Y".to_string()][..]));

    let mut matcher = matcher(config(&["mlb"]), events_map(Vec::new()), &[]).with_custom_regex(custom);
    let (_, classified) = matcher.match_stream_classified(1, "Giants vs Mariners 16/07/2026", day(2026, 7, 20));
    assert_eq!(classified.normalized.extracted_date, Some(day(2026, 7, 16)));
    assert!(classified.normalized.extracted_date_trusted);
}

#[test]
fn the_returned_classification_is_the_one_the_outcome_used() {
    let today = day(2026, 9, 27);
    let mut matcher = matcher(config(&["mlb"]), events_map(vec![("mlb", giants_mariners(today))]), &[]);
    let (outcomes, classified) = matcher.match_stream_classified(1, "Giants vs Mariners", today);
    assert_eq!(classified.category, crate::matching::classifier::StreamCategory::TeamVsTeam);
    assert_eq!(outcomes[0].category, ResultCategory::Matched);
    assert_eq!(outcomes[0].parsed_team1.as_deref(), classified.team1.as_deref());
    assert_eq!(outcomes[0].parsed_team2.as_deref(), classified.team2.as_deref());
}
