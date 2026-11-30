//! All-Star classification, the both-sides predicate and the name-agnostic match.

use crate::{
    matching::{
        classifier::{classify_stream, ClassifyOptions, StreamCategory},
        result::{FilteredReason, MatchMethod, ResultCategory},
        team_matcher::{is_all_star_event, match_all_star},
        tests::support::{day, team, unix},
    },
    model::Event,
};
use std::collections::BTreeMap;

fn all_star_event(id: &str, home: &str, away: &str, start_unix: i64) -> Event {
    Event {
        id: id.to_string(),
        league: "mlb".to_string(),
        sport: "baseball".to_string(),
        name: format!("{away} at {home}"),
        short_name: String::new(),
        start_unix,
        home: team(home, home, "", "mlb", "baseball"),
        away: team(away, away, "", "mlb", "baseball"),
        ..Event::default()
    }
}

fn classified(name: &str) -> crate::matching::classifier::ClassifiedStream {
    classify_stream(name, &ClassifyOptions::new(day(2026, 7, 14)))
}

fn events_map(events: Vec<(&str, Event)>) -> BTreeMap<String, Vec<Event>> {
    let mut map: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for (league, event) in events {
        map.entry(league.to_string()).or_default().push(event);
    }
    map
}

#[test]
fn generic_all_star_streams_classify_all_star_with_their_league() {
    let mlb = classified("MLB All-Star Game");
    assert_eq!(mlb.category, StreamCategory::AllStar);
    assert!(mlb.league_hint.as_ref().is_some_and(|hint| hint.eq_ignore_case("mlb")));
    assert_eq!(classified("MLS All-Star Game").category, StreamCategory::AllStar);
    assert_eq!(classified("MLS All-Stars vs Liga MX All-Stars").category, StreamCategory::AllStar);
    assert_eq!(classified("Yankees vs Red Sox").category, StreamCategory::TeamVsTeam);
}

#[test]
fn only_both_sides_make_an_all_star_event() {
    let today = day(2026, 7, 14);
    assert!(is_all_star_event(&all_star_event("as", "National All-Stars", "American All-Stars", unix(today, 23, 0))));
    assert!(!is_all_star_event(&all_star_event("reg", "New York Yankees", "Boston Red Sox", unix(today, 23, 0))));
    assert!(!is_all_star_event(&all_star_event("one", "MLS All-Stars", "LA Galaxy", unix(today, 23, 0))));
}

#[test]
fn the_all_star_stream_resolves_to_the_matching_event() {
    let today = day(2026, 7, 14);
    let events = events_map(vec![
        ("mlb", all_star_event("reg", "New York Yankees", "Boston Red Sox", unix(today, 23, 0))),
        ("mlb", all_star_event("as", "National All-Stars", "American All-Stars", unix(today, 23, 0))),
    ]);
    let stream = classified("MLB All-Star Game");
    let outcomes = match_all_star(&stream, &["mlb".to_string()], today, &events, chrono_tz::UTC, None);
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].is_matched());
    assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("as"));
    assert_eq!(outcomes[0].match_method, Some(MatchMethod::Fuzzy));
}

#[test]
fn an_all_star_stream_for_an_unconfigured_league_is_filtered() {
    let today = day(2026, 7, 14);
    let stream = classified("MLB All-Star Game");
    let outcomes = match_all_star(&stream, &["nba".to_string()], today, &BTreeMap::new(), chrono_tz::UTC, None);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].category, ResultCategory::Filtered);
    assert_eq!(outcomes[0].filtered_reason, Some(FilteredReason::LeagueNotIncluded));
}

#[test]
fn a_guide_anchor_gates_to_the_live_occurrence() {
    let today = day(2026, 7, 14);
    let event = all_star_event("as", "National All-Stars", "American All-Stars", unix(today, 23, 0));
    let events = events_map(vec![("mlb", event)]);
    let stream = classified("MLB All-Star Game");
    let inside = match_all_star(
        &stream,
        &["mlb".to_string()],
        today,
        &events,
        chrono_tz::UTC,
        Some(unix(today, 23, 0) + 30 * 60),
    );
    assert!(inside[0].is_matched());
    let outside = match_all_star(
        &stream,
        &["mlb".to_string()],
        today,
        &events,
        chrono_tz::UTC,
        Some(unix(today, 23, 0) + 4 * 3600),
    );
    assert!(!outside[0].is_matched());
}
