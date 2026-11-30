//! Event-card matching: card number, fighter names and distinctive card name.

use crate::{
    matching::{
        event_matcher::{
            distinctive_card_name, extract_event_number, match_event_card, match_to_event_card, EventCardQuery,
        },
        result::{FailedReason, MatchMethod},
        tests::support::{day, event, team, unix},
    },
    model::Event,
};

fn card_event(id: &str, name: &str, start_unix: i64) -> Event {
    let mut value = event(
        id,
        team("Fighter One", "One", "F1", "ufc", "mma"),
        team("Fighter Two", "Two", "F2", "ufc", "mma"),
        start_unix,
        "ufc",
        "mma",
    );
    value.name = name.to_string();
    value
}

fn query<'a>(stream_name: &'a str, event_hint: Option<&'a str>) -> EventCardQuery<'a> {
    EventCardQuery { stream_name, event_hint, fighter1: None, fighter2: None }
}

#[test]
fn a_named_card_without_a_number_fuzzy_matches() {
    let today = day(2026, 6, 14);
    let events = [
        card_event("ufc-fn", "UFC Fight Night: Smith vs Jones", unix(today, 22, 0)),
        card_event("ufc-wh", "UFC at the White House: Topuria vs Gaethje", unix(today, 23, 0)),
    ];
    let refs: Vec<&Event> = events.iter().collect();
    let outcome = match_to_event_card(&query("LIVE | UFC at the White House | Main Card", None), &refs, "ufc");
    assert!(outcome.is_matched());
    assert_eq!(outcome.match_method, Some(MatchMethod::Fuzzy));
    assert_eq!(outcome.event.map(|event| event.id), Some("ufc-wh".to_string()));
}

#[test]
fn a_generic_card_stream_does_not_fuzzy_match() {
    let today = day(2026, 6, 14);
    let events = [card_event("ufc-300", "UFC 300: Pereira vs Hill", unix(today, 22, 0))];
    let refs: Vec<&Event> = events.iter().collect();
    let outcome = match_to_event_card(&query("LIVE | UFC | Main Card", None), &refs, "ufc");
    assert!(!outcome.is_matched());
}

#[test]
fn the_card_number_selects_by_word_boundary() {
    let today = day(2026, 6, 14);
    let events = [
        card_event("ufc-314", "UFC 314: Volkanovski vs Lopes", unix(today, 22, 0)),
        card_event("ufc-315", "UFC 315: Muhammad vs Della Maddalena", unix(today, 23, 0)),
    ];
    let refs: Vec<&Event> = events.iter().collect();
    let outcome = match_to_event_card(&query("UFC 315: Main Card", Some("UFC 315")), &refs, "ufc");
    assert!(outcome.is_matched());
    assert_eq!(outcome.match_method, Some(MatchMethod::Keyword));
    assert_eq!(outcome.event.map(|event| event.id), Some("ufc-315".to_string()));

    let short = [card_event("ufc-325", "UFC 325: Main Event", unix(today, 22, 0))];
    let short_refs: Vec<&Event> = short.iter().collect();
    let outcome = match_to_event_card(&query("UFC 32: Prelims", Some("UFC 32")), &short_refs, "ufc");
    assert!(!outcome.is_matched(), "UFC 32 must not match UFC 325");
}

#[test]
fn a_fighter_name_matches_above_the_threshold() {
    let today = day(2026, 6, 14);
    let events = [card_event("ufc-315", "UFC 315: Muhammad vs Della Maddalena", unix(today, 22, 0))];
    let refs: Vec<&Event> = events.iter().collect();
    let outcome = match_to_event_card(
        &EventCardQuery {
            stream_name: "UFC 315: Belal Muhammad vs Jack Della Maddalena",
            event_hint: Some("UFC 315"),
            fighter1: Some("Belal Muhammad"),
            fighter2: Some("Jack Della Maddalena"),
        },
        &refs,
        "ufc",
    );
    assert!(outcome.is_matched());
}

#[test]
fn extract_event_number_reads_each_promotion() {
    assert_eq!(extract_event_number("UFC 315"), Some("UFC 315".to_string()));
    assert_eq!(extract_event_number("UFC FN 45"), Some("UFC FN 45".to_string()));
    assert_eq!(extract_event_number("PFL 5"), Some("PFL 5".to_string()));
    assert_eq!(extract_event_number("LFA 235"), Some("LFA 235".to_string()));
    assert_eq!(extract_event_number("BOXING_EVENT"), None);
}

#[test]
fn the_promotion_token_is_stripped_from_the_distinctive_name() {
    assert_eq!(distinctive_card_name("PFL Dubai Prelims"), "dubai");
    assert_eq!(distinctive_card_name("LFA 235 Main Card"), "235");
    assert_eq!(distinctive_card_name("UFC at the White House"), "at the white house");
}

#[test]
fn a_card_is_only_matched_on_its_target_day() {
    let today = day(2026, 6, 14);
    let next_day = day(2026, 6, 15);
    let events = [card_event("ufc-315", "UFC 315: Main Card", unix(next_day, 22, 0))];
    let refs: Vec<&Event> = events.iter().collect();
    let classified = crate::matching::classifier::classify_stream(
        "UFC 315: Main Card",
        &crate::matching::classifier::ClassifyOptions::new(today),
    );
    let outcome = match_event_card(&classified, "ufc", today, &refs, chrono_tz::UTC);
    assert_eq!(outcome.failed_reason, Some(FailedReason::NoEventCardMatch));
}
