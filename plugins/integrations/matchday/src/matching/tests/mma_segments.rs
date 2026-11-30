//! MMA card segments: canonicalisation, clock disambiguation and expansion.

use crate::{
    matching::{
        mma_segments::{
            canonicalize_segment, disambiguate_prelims_by_time, expand_mma_segments, extract_time_and_tz_from_stream,
            is_mma_event, segment_display_name, CardMatch, MmaSegmentOptions,
        },
        tests::support::{day, unix},
    },
    model::Event,
};
use chrono::NaiveTime;
use std::collections::BTreeMap;

fn card(id: &str, name: &str, sport: &str, start_unix: i64, segment_times: &[(&str, i64)]) -> Event {
    Event {
        id: id.to_string(),
        league: if sport == "mma" { "ufc".to_string() } else { "boxing".to_string() },
        sport: sport.to_string(),
        name: name.to_string(),
        start_unix,
        segment_times: segment_times.iter().map(|(code, unix)| ((*code).to_string(), *unix)).collect(),
        ..Event::default()
    }
}

fn no_data_event() -> Event {
    card("tsdb-2620139", "ONE Friday Fights 176", "mma", unix(day(2026, 10, 30), 13, 30), &[])
}

fn matched<'a>(stream_name: &'a str, event: &'a Event, card_segment: Option<&'a str>) -> CardMatch<'a> {
    CardMatch { stream_name, stream_id: 1, event, card_segment }
}

fn durations(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
    pairs.iter().map(|(sport, hours)| ((*sport).to_string(), *hours)).collect()
}

#[test]
fn the_sport_decides_whether_a_card_is_segmented() {
    let today = day(2026, 2, 7);
    assert!(is_mma_event(&card("1", "Card", "mma", unix(today, 17, 0), &[])));
    assert!(!is_mma_event(&card("2", "Card", "boxing", unix(today, 17, 0), &[])));
}

#[test]
fn a_segment_the_card_lacks_moves_to_the_nearest_it_has() {
    let today = day(2026, 7, 11);
    let event = card(
        "ufc",
        "UFC 329",
        "mma",
        unix(today, 20, 0),
        &[("prelims", unix(today, 20, 0)), ("main_card", unix(today, 22, 0))],
    );
    assert_eq!(canonicalize_segment("early_prelims", &event), "prelims");
    assert_eq!(canonicalize_segment("main_card", &event), "main_card");
    assert_eq!(
        canonicalize_segment("early_prelims", &card("b", "Card", "mma", unix(today, 20, 0), &[])),
        "early_prelims"
    );
}

#[test]
fn a_clock_and_zone_are_read_from_the_stream_name() {
    let (time, zone) = extract_time_and_tz_from_stream("UFC 315 Main Card 9PM ET");
    assert_eq!(time, NaiveTime::from_hms_opt(21, 0, 0));
    assert_eq!(zone.as_deref(), Some("America/New_York"));

    let (time, zone) = extract_time_and_tz_from_stream("UFC 315 22:30");
    assert_eq!(time, NaiveTime::from_hms_opt(22, 30, 0));
    assert_eq!(zone, None);

    assert_eq!(extract_time_and_tz_from_stream("UFC 324").0, None);
    assert_eq!(extract_time_and_tz_from_stream("UFC 5:30 PM EST Prelims").0, NaiveTime::from_hms_opt(17, 30, 0));
}

#[test]
fn prelims_with_an_early_clock_become_early_prelims() {
    let today = day(2026, 7, 11);
    let event = card(
        "ufc",
        "UFC 329",
        "mma",
        unix(today, 20, 0),
        &[("early_prelims", unix(today, 20, 0)), ("prelims", unix(today, 22, 0)), ("main_card", unix(today, 23, 0))],
    );
    let early = disambiguate_prelims_by_time(
        "prelims",
        Some(NaiveTime::from_hms_opt(20, 30, 0).expect("a valid time")),
        &event,
        Some("UTC"),
        None,
        chrono_tz::UTC,
    );
    assert_eq!(early, "early_prelims");
    let prelims = disambiguate_prelims_by_time(
        "prelims",
        Some(NaiveTime::from_hms_opt(21, 45, 0).expect("a valid time")),
        &event,
        Some("UTC"),
        None,
        chrono_tz::UTC,
    );
    assert_eq!(prelims, "prelims");
}

#[test]
fn segment_display_names_add_a_suffix_only_for_the_prelims() {
    assert_eq!(segment_display_name("early_prelims"), "Early Prelims");
    assert_eq!(segment_display_name("prelims"), "Prelims");
    assert_eq!(segment_display_name("main_card"), "");
}

#[test]
fn a_keyword_less_stream_on_a_card_without_bout_times_spans_the_whole_event() {
    let event = no_data_event();
    let matches = [matched("LIVE EVENT 01 - 9:30am ONE Friday Fights 176 Khunsuk v YodUdon", &event, None)];
    let expanded = expand_mma_segments(&matches, &MmaSegmentOptions::default());
    let [entry] = expanded.as_slice() else { panic!("one entry") };
    assert_eq!(entry.segment, "main_card");
    assert_eq!(entry.start_unix, unix(day(2026, 10, 30), 13, 30));
    assert_eq!(entry.end_unix, unix(day(2026, 10, 30), 18, 30));
}

#[test]
fn a_combined_stream_on_a_card_without_bout_times_spans_the_whole_event() {
    let event = no_data_event();
    let matches = [matched("ONE Friday Fights 176 (Combined)", &event, Some("combined"))];
    let expanded = expand_mma_segments(&matches, &MmaSegmentOptions::default());
    let [entry] = expanded.as_slice() else { panic!("one entry") };
    assert_eq!(entry.segment, "main_card");
    assert_eq!(entry.start_unix, event.start_unix);
    assert_eq!(entry.end_unix, event.start_unix + 5 * 3600);
}

#[test]
fn an_explicit_keyword_on_a_card_without_bout_times_keeps_the_estimate() {
    let event = no_data_event();
    let matches = [
        matched("ONE Friday Fights 176 Prelims", &event, Some("prelims")),
        matched("ONE Friday Fights 176 Main Card", &event, Some("main_card")),
    ];
    let sport = durations(&[("mma", 6.0)]);
    let expanded = expand_mma_segments(
        &matches,
        &MmaSegmentOptions { sport_durations: Some(&sport), ..MmaSegmentOptions::default() },
    );
    let by_segment: BTreeMap<_, _> = expanded.iter().map(|entry| (entry.segment.as_str(), entry)).collect();
    assert_eq!(by_segment["prelims"].start_unix, event.start_unix + 2 * 3600);
    assert_eq!(by_segment["main_card"].start_unix, event.start_unix + 4 * 3600);
}

#[test]
fn a_named_stream_keeps_the_estimate_for_a_defaulted_sibling() {
    let event = no_data_event();
    let matches = [
        matched("ONE Friday Fights 176", &event, None),
        matched("ONE Friday Fights 176 Main Card", &event, Some("main_card")),
    ];
    let sport = durations(&[("mma", 6.0)]);
    let expanded = expand_mma_segments(
        &matches,
        &MmaSegmentOptions { sport_durations: Some(&sport), ..MmaSegmentOptions::default() },
    );
    assert!(expanded.iter().all(|entry| entry.start_unix == event.start_unix + 4 * 3600));
}

#[test]
fn bout_times_place_each_segment_exactly() {
    let today = day(2026, 7, 11);
    let event = card(
        "ufc",
        "UFC 329",
        "mma",
        unix(today, 20, 0),
        &[("prelims", unix(today, 20, 0)), ("main_card", unix(today, 22, 0))],
    );
    let matches =
        [matched("UFC 329 Prelims", &event, Some("prelims")), matched("UFC 329 Main Card", &event, Some("main_card"))];
    let expanded = expand_mma_segments(&matches, &MmaSegmentOptions::default());
    let by_segment: BTreeMap<_, _> = expanded.iter().map(|entry| (entry.segment.as_str(), entry)).collect();
    assert_eq!(by_segment["prelims"].start_unix, unix(today, 20, 0));
    assert_eq!(by_segment["main_card"].start_unix, unix(today, 22, 0));
}

#[test]
fn the_full_card_defaults_to_main_card_with_bout_times() {
    let today = day(2026, 7, 11);
    let event = card(
        "ufc",
        "UFC 329",
        "mma",
        unix(today, 20, 0),
        &[("prelims", unix(today, 22, 0)), ("main_card", unix(today, 23, 0))],
    );
    let matches = [matched("UFC 329 Full Card", &event, None)];
    let expanded = expand_mma_segments(&matches, &MmaSegmentOptions::default());
    let [entry] = expanded.as_slice() else { panic!("one entry") };
    assert_eq!(entry.segment, "main_card");
    assert_eq!(entry.start_unix, unix(today, 23, 0));
}

#[test]
fn a_non_mma_match_passes_through() {
    let today = day(2026, 9, 27);
    let event = Event {
        id: "soccer-1".to_string(),
        league: "fifa.world".to_string(),
        sport: "soccer".to_string(),
        name: "A vs B".to_string(),
        start_unix: unix(today, 19, 0),
        ..Event::default()
    };
    let matches = [matched("TNT Sports 2", &event, None)];
    let expanded = expand_mma_segments(&matches, &MmaSegmentOptions::default());
    assert_eq!(expanded.len(), 1);
    assert_eq!(expanded[0].segment, "");
}
