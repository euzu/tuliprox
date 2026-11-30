//! Racing event matching: name, country, year and instant gates.

use crate::{
    matching::{
        classifier::{classify_stream, ClassifyOptions},
        normalizer::normalize_stream,
        racing_matcher::{
            augment_compounds, covers_date, covers_instant, gate_date, match_racing, match_to_event,
            single_event_evidence, years_in_text, RacingMatchOptions, RacingQuery, RacingSettings,
        },
        result::{FailedReason, MatchMethod},
        tests::{
            reference_day,
            support::{day, unix},
        },
    },
    model::{Event, EventType, RacingSession, Venue},
};
use chrono::NaiveDate;
use std::collections::BTreeMap;

fn racing_event(id: &str, name: &str, league: &str, start_unix: i64) -> Event {
    Event {
        id: id.to_string(),
        league: league.to_string(),
        sport: "racing".to_string(),
        name: name.to_string(),
        short_name: name.to_string(),
        start_unix,
        ..Event::default()
    }
}

fn country_event(id: &str, name: &str, circuit: &str, country: &str, league: &str) -> Event {
    let mut event = racing_event(id, name, league, 0);
    event.circuit_name = Some(circuit.to_string());
    event.venue = Some(Venue { name: circuit.to_string(), country: Some(country.to_string()), ..Venue::default() });
    event
}

fn query<'a>(
    stream_name: &'a str,
    normalized: &'a crate::matching::normalizer::NormalizedStream,
    target: NaiveDate,
    durations: &'a BTreeMap<String, f64>,
) -> RacingQuery<'a> {
    RacingQuery {
        stream_name,
        normalized,
        target_date: target,
        user_tz: chrono_tz::UTC,
        stream_tz: None,
        anchor_unix: None,
        sport_durations: durations,
    }
}

#[test]
fn a_name_match_beats_a_country_on_another_event() {
    let today = day(2026, 6, 14);
    let a = country_event("a", "Viva Mexico 250", "Autodromo Hermanos Rodriguez", "Mexico", "nascar-cup");
    let b = country_event("b", "Firekeepers Casino 400", "Michigan Intl Speedway", "USA", "nascar-cup");
    let name = "NASCAR Cup: Viva Mexico 250";
    let normalized = normalize_stream(name, today);
    let durations = BTreeMap::new();
    let outcome = match_to_event(
        &query(name, &normalized, today, &durations),
        &[&a, &b],
        "nascar-cup",
        &RacingSettings::default(),
    );
    assert!(outcome.is_matched());
    assert_eq!(outcome.event.map(|event| event.id), Some("a".to_string()));
}

#[test]
fn a_unique_country_fallback_matches() {
    let today = day(2026, 6, 14);
    let a = country_event("a", "Viva Mexico 250", "Autodromo Hermanos Rodriguez", "Mexico", "nascar-cup");
    let b = country_event("b", "Firekeepers Casino 400", "Michigan Intl Speedway", "USA", "nascar-cup");
    let name = "NASCAR Cup Series at Mexico";
    let normalized = normalize_stream(name, today);
    let durations = BTreeMap::new();
    let outcome = match_to_event(
        &query(name, &normalized, today, &durations),
        &[&a, &b],
        "nascar-cup",
        &RacingSettings::default(),
    );
    assert!(outcome.is_matched());
    assert_eq!(outcome.event.map(|event| event.id), Some("a".to_string()));
}

#[test]
fn an_ambiguous_country_does_not_match() {
    let today = day(2026, 6, 14);
    let a = country_event("a", "Race One GP", "Track One", "USA", "nascar-cup");
    let b = country_event("b", "Race Two GP", "Track Two", "USA", "nascar-cup");
    let name = "Cup Series live from USA";
    let normalized = normalize_stream(name, today);
    let durations = BTreeMap::new();
    let outcome = match_to_event(
        &query(name, &normalized, today, &durations),
        &[&a, &b],
        "nascar-cup",
        &RacingSettings::default(),
    );
    assert!(!outcome.is_matched());
}

#[test]
fn a_single_event_passes_sanity_through_its_country() {
    let today = day(2026, 6, 14);
    let a = country_event("a", "Viva 250", "Autodromo Hermanos Rodriguez", "Mexico", "nascar-cup");
    let name = "NASCAR at Mexico";
    let normalized = normalize_stream(name, today);
    let durations = BTreeMap::new();
    let outcome =
        match_to_event(&query(name, &normalized, today, &durations), &[&a], "nascar-cup", &RacingSettings::default());
    assert!(outcome.is_matched());
    assert_eq!(outcome.event.map(|event| event.id), Some("a".to_string()));
}

#[test]
fn covers_instant_requires_a_real_session_near_the_instant() {
    let today = day(2026, 7, 12);
    let race_start = unix(today, 18, 0);
    let mut event = racing_event("imsa", "Chevrolet Grand Prix", "imsa", race_start);
    event.sessions = vec![RacingSession {
        code: "race".to_string(),
        name: "Race".to_string(),
        start_unix: race_start,
        results: Vec::new(),
    }];
    let durations = BTreeMap::new();
    let settings = RacingSettings::default();
    assert!(covers_instant(&event, race_start, &durations, &settings));
    assert!(covers_instant(&event, race_start - 30 * 60, &durations, &settings));
    assert!(!covers_instant(&event, unix(today, 3, 15), &durations, &settings));
}

#[test]
fn covers_instant_checks_every_session() {
    let today = day(2026, 7, 12);
    let fp1 = unix(today, 9, 0);
    let race = unix(today, 18, 0);
    let mut event = racing_event("imsa", "Chevrolet Grand Prix", "imsa", fp1);
    event.sessions = vec![
        RacingSession { code: "fp1".to_string(), name: "Practice 1".to_string(), start_unix: fp1, results: Vec::new() },
        RacingSession { code: "race".to_string(), name: "Race".to_string(), start_unix: race, results: Vec::new() },
    ];
    let durations = BTreeMap::new();
    let settings = RacingSettings::default();
    assert!(covers_instant(&event, fp1, &durations, &settings));
    assert!(covers_instant(&event, race, &durations, &settings));
    assert!(!covers_instant(&event, fp1 + 6 * 3600, &durations, &settings));
}

#[test]
fn years_in_text_only_reads_plausible_seasons() {
    assert_eq!(years_in_text("2008 Belgian Grand Prix"), [2008]);
    assert_eq!(years_in_text("Formula 1 2026: Belgian Grand Prix Race"), [2026]);
    assert!(years_in_text("BELGIAN GRAND PRIX RACE 2160P").is_empty());
    assert!(years_in_text("Monaco Grand Prix").is_empty());
}

#[test]
fn a_grand_prix_alone_is_not_single_event_evidence() {
    assert!(!single_event_evidence("Grand Prix Cycliste de Quebec"));
    assert!(single_event_evidence("Sky Sports F1 coverage"));
    assert!(single_event_evidence("NASCAR Cup Series at Bristol"));
    assert!(single_event_evidence("Grand Prix Weekend - Qualifying"));
}

#[test]
fn compound_spelling_tolerance_helps_without_rescuing_unrelated_names() {
    let today = day(2026, 6, 14);
    let a = country_event(
        "a",
        "FaithFest 250 presented by Mercer Transportation",
        "North Wilkesboro Speedway",
        "USA",
        "nascar-truck",
    );
    let name = "NASCAR Craftsman Truck Series | Faith Fest 250, Qualifying";
    let normalized = normalize_stream(name, today);
    let durations = BTreeMap::new();
    let outcome =
        match_to_event(&query(name, &normalized, today, &durations), &[&a], "nascar-truck", &RacingSettings::default());
    assert!(outcome.is_matched());
    assert_eq!(outcome.event.map(|event| event.id), Some("a".to_string()));

    let b = country_event("a", "Focused Health 250", "Atlanta Motor Speedway", "USA", "nascar-xfinity");
    let name = "HBO UK 047 | Malilla - FIM Speedway GP | Round 6 | Malilla";
    let normalized = normalize_stream(name, today);
    let outcome = match_to_event(
        &query(name, &normalized, today, &durations),
        &[&b],
        "nascar-xfinity",
        &RacingSettings::default(),
    );
    assert!(!outcome.is_matched());
}

fn belgian_event() -> Event {
    let fp1 = unix(day(2026, 7, 17), 11, 30);
    let race = unix(day(2026, 7, 19), 13, 0);
    let mut event = racing_event("espn_f1_belgium_2026", "Belgian Grand Prix", "f1", fp1);
    event.short_name = "Belgian Grand Prix".to_string();
    event.circuit_name = Some("Circuit de Spa-Francorchamps".to_string());
    event.venue = Some(Venue {
        name: "Spa".to_string(),
        city: Some("Stavelot".to_string()),
        country: Some("Belgium".to_string()),
        ..Venue::default()
    });
    event.sessions = vec![
        RacingSession { code: "fp1".to_string(), name: "Practice 1".to_string(), start_unix: fp1, results: Vec::new() },
        RacingSession { code: "race".to_string(), name: "Race".to_string(), start_unix: race, results: Vec::new() },
    ];
    event
}

fn classified(name: &str) -> crate::matching::classifier::ClassifiedStream {
    classify_stream(
        name,
        &ClassifyOptions::new(day(2026, 7, 19)).with_event_type(EventType::Event).with_event_league_sport("racing"),
    )
}

fn match_one(name: &str, target: NaiveDate, anchor: Option<i64>) -> crate::matching::result::MatchOutcome {
    let event = belgian_event();
    let events = [&event];
    let durations = BTreeMap::new();
    let settings = RacingSettings::default();
    let classified = classified(name);
    match_racing(
        &classified,
        "f1",
        target,
        &events,
        &RacingMatchOptions {
            user_tz: chrono_tz::America::New_York,
            stream_tz: None,
            anchor_unix: anchor,
            sport_durations: &durations,
            settings: &settings,
        },
    )
}

#[test]
fn an_archival_replay_naming_an_old_year_is_rejected() {
    let outcome = match_one("2008 Belgian Grand Prix", day(2026, 7, 19), Some(unix(day(2026, 7, 19), 13, 33)));
    assert_eq!(outcome.failed_reason, Some(FailedReason::NoRacingMatch));
    assert!(outcome.detail.unwrap_or_default().contains("archival"));
}

#[test]
fn the_current_year_in_the_text_still_matches() {
    let outcome =
        match_one("Formula 1 2026: Belgian Grand Prix Race", day(2026, 7, 19), Some(unix(day(2026, 7, 19), 13, 0)));
    assert!(outcome.is_matched());
}

#[test]
fn a_resolution_token_does_not_read_as_a_year() {
    let outcome =
        match_one("NOW: BELGIAN GRAND PRIX RACE 2160P", day(2026, 7, 19), Some(unix(day(2026, 7, 19), 13, 0)));
    assert!(outcome.is_matched());
}

fn timed_event() -> Event {
    let fp3 = unix(day(2026, 9, 12), 10, 30);
    let race = unix(day(2026, 9, 13), 13, 0);
    let mut event = racing_event("espn_f1_spain_2026", "Tag Heuer Spanish Grand Prix", "f1", fp3);
    event.short_name = "Spanish GP".to_string();
    event.circuit_name = Some("Madring".to_string());
    event.venue = Some(Venue {
        name: "Madring".to_string(),
        city: Some("Madrid".to_string()),
        country: Some("Spain".to_string()),
        ..Venue::default()
    });
    event.sessions = vec![
        RacingSession { code: "fp3".to_string(), name: "Practice 3".to_string(), start_unix: fp3, results: Vec::new() },
        RacingSession {
            code: "qualifying".to_string(),
            name: "Qualifying".to_string(),
            start_unix: unix(day(2026, 9, 12), 14, 0),
            results: Vec::new(),
        },
        RacingSession { code: "race".to_string(), name: "Race".to_string(), start_unix: race, results: Vec::new() },
    ];
    event
}

fn timed_match(name: &str) -> crate::matching::result::MatchOutcome {
    let event = timed_event();
    let events = [&event];
    let durations = BTreeMap::new();
    let settings = RacingSettings::default();
    let classified = classify_stream(
        name,
        &ClassifyOptions::new(day(2026, 9, 12)).with_event_type(EventType::Event).with_event_league_sport("racing"),
    );
    match_racing(
        &classified,
        "f1",
        day(2026, 9, 12),
        &events,
        &RacingMatchOptions {
            user_tz: chrono_tz::America::New_York,
            stream_tz: None,
            anchor_unix: None,
            sport_durations: &durations,
            settings: &settings,
        },
    )
}

#[test]
fn a_clock_in_a_session_carries_a_series_only_stream() {
    let outcome = timed_match("F1 TV 05: F1 LIVE @ 13 Sep 09:00 AM");
    assert!(outcome.is_matched());
    assert_eq!(outcome.match_method, Some(MatchMethod::Direct));
    assert!(outcome.time_only);
}

#[test]
fn a_series_stream_with_no_clock_in_a_session_fails() {
    let outcome = timed_match("F1 TV 05: F1 LIVE @ 13 Sep 02:00 AM");
    assert!(!outcome.is_matched());
}

#[test]
fn the_spanish_gp_name_scores_directly() {
    let outcome = timed_match("TSN+ 02: Formula 1 Pit Lane - Spanish Grand Prix Practice #3 @ 12 Sep 06:20 AM ET");
    assert!(outcome.is_matched());
    assert!(!outcome.time_only);
}

#[test]
fn a_covered_day_is_the_race_or_a_session_day() {
    let event = belgian_event();
    assert!(covers_date(&event, day(2026, 7, 17), chrono_tz::UTC));
    assert!(covers_date(&event, day(2026, 7, 19), chrono_tz::UTC));
    assert!(!covers_date(&event, day(2026, 7, 18), chrono_tz::UTC));
}

#[test]
fn compound_augmentation_fuses_adjacent_tokens() {
    assert_eq!(augment_compounds("faith fest 250"), "faith fest 250 faithfest fest250");
}

#[test]
fn the_gate_date_shifts_a_written_clock_into_the_user_calendar() {
    let normalized = normalize_stream("Race @ 22 Nov 02:50 UTC", reference_day());
    let shifted = gate_date(&normalized, Some(chrono_tz::UTC), chrono_tz::America::New_York);
    assert_eq!(shifted, Some(day(2026, 11, 21)));
    let written = gate_date(&normalized, None, chrono_tz::America::New_York);
    assert_eq!(written, Some(day(2026, 11, 22)));
}
