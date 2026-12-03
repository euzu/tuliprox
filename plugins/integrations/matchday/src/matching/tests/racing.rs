//! Racing classification tests: an `event`-typed league routes to the racing
//! matcher, a team stream in the same group does not, and a stream naming a
//! series is scoped to that series' league(s).

use crate::{
    matching::{
        classifier::{
            classify_stream, detect_nascar_series, detect_racing_series_leagues, has_racing_text_evidence, is_racing,
            is_tennis, ClassifyOptions, StreamCategory,
        },
        tests::reference_day,
    },
    model::EventType,
};

fn racing(name: &str) -> crate::matching::classifier::ClassifiedStream {
    classify_stream(name, &ClassifyOptions::new(reference_day()).with_event_type(EventType::Event))
}

#[test]
fn genuine_racing_streams_classify_as_racing() {
    for name in [
        "F1: Monaco Grand Prix",
        "NASCAR Cup Series - Daytona 500",
        "NASCAR Cup Series at San Diego",
        "NASCAR O'Reilly Auto Parts Series at San Diego",
    ] {
        let result = racing(name);
        assert_eq!(result.category, StreamCategory::RacingEvent, "{name}");
        assert!(result.event_hint.is_some(), "{name}");
    }
}

#[test]
fn a_single_word_series_before_a_venue_is_still_racing() {
    for name in ["NASCAR @ Daytona", "NASCAR at Daytona", "F1 at Monaco", "IndyCar at Long Beach", "MotoGP at Mugello"]
    {
        assert_eq!(racing(name).category, StreamCategory::RacingEvent, "{name}");
    }
}

#[test]
fn racing_routing_requires_an_event_typed_league() {
    let result = classify_stream("F1: Monaco Grand Prix", &ClassifyOptions::new(reference_day()));
    assert_ne!(result.category, StreamCategory::RacingEvent);
}

#[test]
fn a_leaked_team_stream_is_not_hijacked() {
    let result = racing("SD at BAL");
    assert_eq!(result.category, StreamCategory::TeamVsTeam);
    for name in ["NHL | Ice Hockey: Maple Leafs", "US | Ice Hockey: Maple Leafs"] {
        assert_ne!(racing(name).category, StreamCategory::RacingEvent, "{name}");
    }
}

#[test]
fn the_racing_league_hint_list_covers_every_racing_league() {
    let hints = crate::matching::classifier::racing_league_hints();
    let missing: Vec<&str> = crate::leagues::all()
        .iter()
        .filter(|league| league.sport == "racing")
        .map(|league| league.league_code.as_str())
        .filter(|code| !hints.contains(code))
        .collect();
    assert!(missing.is_empty(), "racing leagues missing from the name list: {missing:?}");
}

#[test]
fn a_named_series_scopes_the_stream_to_its_leagues() {
    let cases: Vec<(&str, Option<Vec<&str>>)> = vec![
        ("CA (SN+ 017) | MotoGP _ Grand Prix of Germany (2026-07-12 07:15:00)", Some(vec!["motogp"])),
        ("NASCAR Cup Series at San Diego", Some(vec!["nascar-cup", "nascar-xfinity", "nascar-truck"])),
        ("FIA WEC | ROUND 5", Some(vec!["wec"])),
        ("World Endurance Championship", Some(vec!["wec"])),
        ("Formula 2 - Monaco - Sprint Race", Some(vec!["formula-feeder"])),
        ("F3: Feature Race", Some(vec!["formula-feeder"])),
        ("Formula E - Berlin ePrix", Some(vec!["formula-feeder"])),
        ("F1 | Monaco Grand Prix", Some(vec!["f1", "f1-jolpica"])),
        ("F1 TV 05: 2618 United States GP - Qualifying @ 24 Oct 05:00 PM", Some(vec!["f1", "f1-jolpica"])),
        ("F1 TV 05: F1 LIVE @ 6 Sep 01:00 PM", Some(vec!["f1", "f1-jolpica"])),
        ("MotoGP | Moto2 Race - Germany", Some(vec!["moto-feeder"])),
        ("MotoGP | Race - Germany", Some(vec!["motogp"])),
        ("Monaco Grand Prix", None),
        ("", None),
        ("ESPN 2 (US)", None),
    ];
    for (text, expected) in cases {
        let expected = expected.map(|leagues| leagues.into_iter().map(str::to_string).collect::<Vec<_>>());
        assert_eq!(detect_racing_series_leagues(text), expected, "{text}");
    }
}

#[test]
fn a_feeder_series_drops_the_parent_scope() {
    for text in [
        "CA (TSN+ 034): F1 Academy: United States   Race 2 (2026-10-24 18:55:00) [1080p]",
        "F1 TV 53: [4K] 2618 United States GP - F1A Race 1 @ 23 Oct 10:50 PM",
        "F1 TV 54: 2618 United States GP - F1A Race 1 @ 23 Oct 10:50 PM",
    ] {
        assert_eq!(detect_racing_series_leagues(text), Some(vec!["formula-feeder".to_string()]), "{text}");
    }
}

#[test]
fn motorsport_names_are_text_evidence() {
    for text in
        ["WEC | Qualifying: 6 Hours of Sao Paulo", "FIA World Endurance Championship - Race", "FIA WEC Sao Paulo"]
    {
        assert!(has_racing_text_evidence(text), "{text}");
    }
    assert!(!has_racing_text_evidence("Random Movie Channel"));
    assert!(!has_racing_text_evidence(""));
}

#[test]
fn nascar_series_words_name_exactly_one_series_when_they_are_specific() {
    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("NASCAR O'Reilly Auto Parts Series: Race", vec!["nascar-xfinity"]),
        ("NASCAR O’Reilly Auto Parts Series: Race", vec!["nascar-xfinity"]),
        ("NASCAR OReilly Series Qualifying", vec!["nascar-xfinity"]),
        ("NASCAR Xfinity Series: The Progress Group 250", vec!["nascar-xfinity"]),
        ("NASCAR ORAP | Talladega", vec!["nascar-xfinity"]),
        ("NASCAR Cup Qualifying @ 24 Oct 1:00 PM ET", vec!["nascar-cup"]),
        ("NASCAR Craftsman Truck Series: Slim Jim 200", vec!["nascar-truck"]),
        ("NASCAR Trucks Qualifying", vec!["nascar-truck"]),
        ("NASCAR Truck Series Race", vec!["nascar-truck"]),
        ("NASCAR Race Talladega", vec![]),
        ("NASCAR Cup Series: Xfinity 500", vec!["nascar-cup"]),
        ("NASCAR: Xfinity 500 (2026-10-31 14:45:00)", vec![]),
        ("NASCAR O'Reilly Auto Parts 500", vec![]),
        ("NASCAR Craftsman 150", vec![]),
        ("NASCAR Craftsman Truck Series: Craftsman 150", vec!["nascar-truck"]),
        // A Cup broadcast that names the other series mentions both.
        ("NASCAR Cup Series after the Xfinity Series race", vec!["nascar-cup", "nascar-xfinity"]),
    ];
    for (text, expected) in cases {
        let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
        assert_eq!(detect_nascar_series(text), expected, "{text}");
    }
    assert!(detect_nascar_series("").is_empty());
}

#[test]
fn tennis_is_recognized_by_league_hint_or_sport_hint() {
    assert!(is_tennis(Some(EventType::Event), None, None, Some("tennis")));
    assert!(!is_tennis(Some(EventType::Event), None, None, Some("racing")));
    assert!(is_tennis(None, Some(&crate::matching::Hint::One("atp".to_string())), None, None));
    assert!(is_tennis(None, None, Some(&crate::matching::Hint::One("Tennis".to_string())), None));
    assert!(!is_tennis(None, Some(&crate::matching::Hint::Many(vec!["atp".to_string()])), None, None));
    assert!(is_racing(None, None, Some(&crate::matching::Hint::One("racing".to_string())), None));
    assert!(is_racing(None, Some(&crate::matching::Hint::One("indycar".to_string())), None, None));
    assert!(!is_racing(None, None, None, None));
}

#[test]
fn a_tennis_group_extracts_the_players() {
    let options =
        ClassifyOptions::new(reference_day()).with_event_type(EventType::Event).with_event_league_sport("tennis");
    let result = classify_stream("Wimbledon: Zheng vs Norrie", &options);
    assert_eq!(result.category, StreamCategory::TennisMatch);
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Zheng"), Some("Norrie")));

    let result = classify_stream("Tennis 06: Live & Upcoming: Stefanini, Lucrezia - Paolini, Jasmine", &options);
    assert_eq!(result.category, StreamCategory::TennisMatch);
    assert_eq!(result.team1.as_deref(), Some("Stefanini, Lucrezia"));
    assert_eq!(result.team2.as_deref(), Some("Paolini, Jasmine"));

    let result = classify_stream("Wimbledon Day #6 No 1 Court", &options);
    assert_eq!(result.category, StreamCategory::TennisMatch);
    assert_eq!(result.team1, None);
    assert!(result.event_hint.is_some());

    // A tournament label before `@` is not a player pair.
    let result = classify_stream("Wimbledon Second Round @ Jul 2", &options);
    assert_eq!(result.category, StreamCategory::TennisMatch);
    assert_eq!(result.team1, None);
}
