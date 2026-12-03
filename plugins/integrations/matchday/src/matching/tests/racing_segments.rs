//! Racing session scoping and expansion.

use crate::{
    matching::{
        racing_segments::{
            expand_racing_segments, get_session_times, is_practice_session, nearest_session,
            session_category_from_stream_name, session_in_category, strip_stream_metadata, RacingMatch,
            RacingSegmentOptions,
        },
        result::MatchMethod,
        tests::support::{day, unix},
    },
    model::{Event, RacingSession},
};
use chrono::NaiveDate;
use std::collections::BTreeMap;

fn wec_sessions() -> Vec<RacingSession> {
    let base = unix(day(2026, 7, 11), 9, 0);
    vec![
        RacingSession {
            code: "fp1".to_string(),
            name: "Free Practice 1".to_string(),
            start_unix: base,
            results: Vec::new(),
        },
        RacingSession {
            code: "fp2".to_string(),
            name: "Free Practice 2".to_string(),
            start_unix: base + 4 * 3600,
            results: Vec::new(),
        },
        RacingSession {
            code: "fp3".to_string(),
            name: "Free Practice 3".to_string(),
            start_unix: base + 8 * 3600,
            results: Vec::new(),
        },
        RacingSession {
            code: "qualifying_lmgt3".to_string(),
            name: "Qualifying - LMGT3".to_string(),
            start_unix: base + 12 * 3600,
            results: Vec::new(),
        },
        RacingSession {
            code: "qualifying_hypercar".to_string(),
            name: "Qualifying - Hypercar".to_string(),
            start_unix: base + 13 * 3600,
            results: Vec::new(),
        },
        RacingSession {
            code: "race".to_string(),
            name: "Race".to_string(),
            start_unix: base + 24 * 3600,
            results: Vec::new(),
        },
    ]
}

fn wec_event(sessions: Vec<RacingSession>) -> Event {
    Event {
        id: "wec-1".to_string(),
        league: "wec".to_string(),
        sport: "racing".to_string(),
        name: "6 Hours of Sao Paulo".to_string(),
        start_unix: sessions.first().map_or(0, |session| session.start_unix),
        sessions,
        ..Event::default()
    }
}

fn segments_for(stream_name: &str, event: &Event) -> Vec<String> {
    let matched = RacingMatch::named(stream_name, 1, event);
    expand_racing_segments(&[matched], &RacingSegmentOptions::default())
        .into_iter()
        .map(|entry| entry.segment)
        .collect()
}

#[test]
fn a_session_word_in_the_label_scopes_the_stream() {
    assert_eq!(
        session_category_from_stream_name(
            "AU (STAN 36) | Free Practice 3: 6 Hours of Sao Paulo WEC 2026 (2026-07-11 23:00:44)"
        )
        .as_deref(),
        Some("fp3")
    );
    assert_eq!(
        session_category_from_stream_name(
            "AU (STAN 39) | Qualifying: 6 Hours of Sao Paulo WEC 2026 (2026-07-12 03:20:29)"
        )
        .as_deref(),
        Some("qualifying")
    );
    assert_eq!(session_category_from_stream_name("AU (STAN) | Race: 6 Hours of Sao Paulo").as_deref(), Some("race"));
}

#[test]
fn a_generic_channel_name_has_no_session_hint() {
    assert_eq!(
        session_category_from_stream_name(
            "HBO UK 065|  6 HOURS OF SAO PAULO - FIA WEC | Round 5 | 6 Hours of Sao Paulo (2026-07-11 13:00:00)"
        ),
        None
    );
    assert_eq!(session_category_from_stream_name("Sky | Race Week Live: WEC coverage"), None);
    assert_eq!(session_category_from_stream_name("ESPN 2 (US)"), None);
    assert_eq!(session_category_from_stream_name("US | Malpractice: Medical Drama Marathon"), None);
    assert_eq!(session_category_from_stream_name("2026 NASCAR CRAFTSMAN Truck Series: LiUNA 150"), None);
}

#[test]
fn trailing_session_words_scope_nascar_feeds() {
    assert_eq!(
        session_category_from_stream_name("CA (TSN+ 021) | NASCAR Cup Series Qualifying: Quaker State 400").as_deref(),
        Some("qualifying")
    );
    assert_eq!(
        session_category_from_stream_name("CA (TSN+ 021) | NASCAR Cup Series Practice: Quaker State 400").as_deref(),
        Some("practice")
    );
}

#[test]
fn a_session_word_mid_name_counts() {
    assert_eq!(
        session_category_from_stream_name(
            "TSN+ 04: Formula 1 On-Board Camera: Charles Leclerc - Spanish Grand Prix Practice #3 @ 12 Sep 06:20 AM ET"
        )
        .as_deref(),
        Some("fp3")
    );
    assert_eq!(
        session_category_from_stream_name(
            "Apple TV F1 3: AppleTV 3 | Formula 1: Spain: Qualifying - Charles Leclerc (English) @ 12 Sep 10:00AM ET"
        )
        .as_deref(),
        Some("qualifying")
    );
    assert_eq!(
        session_category_from_stream_name("NEXT: SINGAPORE: SPRINT: Sat 3 Oct 4:00 EDT (US)").as_deref(),
        Some("sprint")
    );
    assert_eq!(
        session_category_from_stream_name("Formula 1 Sprint Qualifying - Qatar Grand Prix").as_deref(),
        Some("sprint_qualifying")
    );
    assert_eq!(session_category_from_stream_name("F1 TV 26: [4K] Ferrari: Charles Leclerc @ 13 Sep 09:00 AM"), None);
}

#[test]
fn session_metadata_is_stripped_for_detection_only() {
    assert_eq!(strip_stream_metadata("X - Practice #3 @ 12 Sep 06:20 AM ET [1080p] (English)"), "X - Practice #3");
}

#[test]
fn a_category_covers_its_class_variants() {
    assert!(session_in_category("fp3", "fp3"));
    assert!(!session_in_category("fp1", "fp3"));
    assert!(session_in_category("qualifying_lmgt3", "qualifying"));
    assert!(session_in_category("hyperpole_hypercar", "qualifying"));
    assert!(session_in_category("hyperpole", "qualifying"));
    assert!(!session_in_category("qualifying_lmgt3", "hyperpole"));
    assert!(is_practice_session("fp1"));
    assert!(is_practice_session("practice"));
    assert!(!is_practice_session("qualifying"));
}

#[test]
fn a_dedicated_practice_stream_scopes_to_that_practice() {
    let event = wec_event(wec_sessions());
    assert_eq!(segments_for("AU (STAN) | Free Practice 3: 6 Hours of Sao Paulo", &event), ["fp3"]);
    assert_eq!(segments_for("AU (STAN) | Free Practice 2: 6 Hours of Sao Paulo", &event), ["fp2"]);
}

#[test]
fn a_bare_qualifying_stream_covers_both_classes() {
    let event = wec_event(wec_sessions());
    let segments = segments_for("AU (STAN) | Qualifying: 6 Hours of Sao Paulo", &event);
    let expected = ["qualifying_lmgt3", "qualifying_hypercar"];
    assert_eq!(segments, expected);
}

#[test]
fn a_generic_channel_fans_out_across_non_practice_sessions() {
    let event = wec_event(wec_sessions());
    let segments = segments_for("HBO UK 065|  6 HOURS OF SAO PAULO - FIA WEC | Round 5", &event);
    let expected = ["qualifying_lmgt3", "qualifying_hypercar", "race"];
    assert_eq!(segments, expected);
}

#[test]
fn a_named_category_the_event_lacks_drops_the_stream() {
    let mut sessions = wec_sessions();
    sessions.retain(|session| session.code != "fp3");
    let event = wec_event(sessions);
    assert!(segments_for("AU (STAN) | Free Practice 3: 6 Hours of Sao Paulo", &event).is_empty());
}

#[test]
fn practice_only_sessions_produce_no_channel() {
    let base = unix(day(2026, 7, 11), 9, 0);
    let event = wec_event(vec![RacingSession {
        code: "practice".to_string(),
        name: "Practice".to_string(),
        start_unix: base,
        results: Vec::new(),
    }]);
    assert!(segments_for("TSN+ 016", &event).is_empty());
}

#[test]
fn an_epg_slot_scopes_to_the_session_it_airs() {
    let sessions = vec![
        RacingSession {
            code: "fp1".to_string(),
            name: "Practice 1".to_string(),
            start_unix: unix(day(2026, 7, 17), 11, 30),
            results: Vec::new(),
        },
        RacingSession {
            code: "race".to_string(),
            name: "Race".to_string(),
            start_unix: unix(day(2026, 7, 19), 13, 0),
            results: Vec::new(),
        },
    ];
    let event = wec_event(sessions);
    let matched = |start: i64, end: i64| RacingMatch {
        stream_name: "Sky Sports F1 HD",
        stream_id: 1,
        event: &event,
        match_method: Some(MatchMethod::Epg),
        epg_program_start: Some(start),
        epg_program_end: Some(end),
        stream_time: None,
        stream_date: None,
        stream_tz: None,
    };
    let practice_slot = [matched(unix(day(2026, 7, 17), 11, 0), unix(day(2026, 7, 17), 12, 55))];
    let practice = expand_racing_segments(&practice_slot, &RacingSegmentOptions::default());
    assert_eq!(practice.iter().map(|entry| entry.segment.as_str()).collect::<Vec<_>>(), ["fp1"]);

    let race_slot = [matched(unix(day(2026, 7, 19), 12, 30), unix(day(2026, 7, 19), 15, 30))];
    let race = expand_racing_segments(&race_slot, &RacingSegmentOptions::default());
    assert_eq!(race.iter().map(|entry| entry.segment.as_str()).collect::<Vec<_>>(), ["race"]);

    let build_up_slot = [matched(unix(day(2026, 7, 19), 11, 30), unix(day(2026, 7, 19), 12, 50))];
    let build_up = expand_racing_segments(&build_up_slot, &RacingSegmentOptions::default());
    assert_eq!(build_up.iter().map(|entry| entry.segment.as_str()).collect::<Vec<_>>(), ["race"]);
}

#[test]
fn nearest_session_measures_the_gap_to_each_window() {
    let sessions = vec![
        RacingSession {
            code: "fp1".to_string(),
            name: "Practice 1".to_string(),
            start_unix: unix(day(2026, 7, 17), 11, 30),
            results: Vec::new(),
        },
        RacingSession {
            code: "fp2".to_string(),
            name: "Practice 2".to_string(),
            start_unix: unix(day(2026, 7, 17), 15, 0),
            results: Vec::new(),
        },
    ];
    let event = wec_event(sessions);
    let durations = BTreeMap::new();
    let (code, distance) = nearest_session(&event, unix(day(2026, 7, 17), 11, 45), &durations);
    assert_eq!(code.as_deref(), Some("fp1"));
    assert_eq!(distance, 0);
    let (code, distance) = nearest_session(&event, unix(day(2026, 7, 17), 14, 40), &durations);
    assert_eq!(code.as_deref(), Some("fp2"));
    assert_eq!(distance, 1200);
    let empty = Event { id: "e".to_string(), sport: "racing".to_string(), start_unix: 0, ..Event::default() };
    assert_eq!(nearest_session(&empty, 0, &durations), (None, i64::MAX));
}

#[test]
fn a_race_session_ends_after_its_configured_duration() {
    let event = wec_event(wec_sessions());
    let durations = BTreeMap::new();
    let (start, end) = get_session_times(&event, "race", &durations);
    assert_eq!(start, unix(day(2026, 7, 12), 9, 0));
    assert_eq!(end, start + 6 * 3600);
}

#[test]
fn a_clock_with_no_session_word_lands_on_the_session_it_names() {
    let sessions = vec![
        RacingSession {
            code: "fp3".to_string(),
            name: "Practice 3".to_string(),
            start_unix: unix(day(2026, 9, 12), 10, 30),
            results: Vec::new(),
        },
        RacingSession {
            code: "qualifying".to_string(),
            name: "Qualifying".to_string(),
            start_unix: unix(day(2026, 9, 12), 14, 0),
            results: Vec::new(),
        },
        RacingSession {
            code: "race".to_string(),
            name: "Race".to_string(),
            start_unix: unix(day(2026, 9, 13), 13, 0),
            results: Vec::new(),
        },
    ];
    let event = wec_event(sessions);
    let matched = RacingMatch {
        stream_name: "F1 TV 26: [4K] Ferrari: Charles Leclerc @ 13 Sep 09:00 AM",
        stream_id: 1,
        event: &event,
        match_method: None,
        epg_program_start: None,
        epg_program_end: None,
        stream_time: Some(chrono::NaiveTime::from_hms_opt(9, 0, 0).expect("a valid time")),
        stream_date: Some(NaiveDate::from_ymd_opt(2026, 9, 13).expect("a valid date")),
        stream_tz: Some(chrono_tz::America::New_York),
    };
    let inputs = [matched];
    let expanded = expand_racing_segments(&inputs, &RacingSegmentOptions::default());
    assert_eq!(expanded.iter().map(|entry| entry.segment.as_str()).collect::<Vec<_>>(), ["race"]);
}
