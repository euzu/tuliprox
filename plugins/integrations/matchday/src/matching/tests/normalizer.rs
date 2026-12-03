//! Normalizer tests: quality tags, catch-up metadata, kick-off subtitles,
//! live-status prefixes, city translations, apostrophes, datetime masks and
//! the separator tail predicate.

use crate::matching::{
    classifier::{classify_stream, find_game_separator, ClassifyOptions, StreamCategory},
    normalizer::{
        extract_and_mask_datetime, fix_mojibake, is_datetime_tail, normalize_for_matching, normalize_stream,
        normalize_text, strip_kickoff_suffix, strip_live_status_prefix, strip_quality_tags, translate_cities,
    },
    tests::reference_day,
};
use chrono::{Datelike, NaiveDate, NaiveTime, Timelike};

fn date(year: i32, month: u32, day: u32) -> NaiveDate { NaiveDate::from_ymd_opt(year, month, day).expect("valid date") }

fn time(hour: u32, minute: u32) -> NaiveTime { NaiveTime::from_hms_opt(hour, minute, 0).expect("valid time") }

fn classify(name: &str) -> crate::matching::classifier::ClassifiedStream {
    classify_stream(name, &ClassifyOptions::new(reference_day()))
}

#[test]
fn mojibake_is_repaired_and_the_repair_is_idempotent() {
    assert_eq!(fix_mojibake("MÃ¼nchen"), "München");
    assert_eq!(fix_mojibake("MÃ¼nchen repaired"), "München repaired");
    let once = fix_mojibake("MÃ¼nchen");
    assert_eq!(fix_mojibake(&once), once);
}

#[test]
fn already_correct_text_is_left_alone() {
    for text in ["SÃO PAULO FC", "München", "plain ASCII", ""] {
        assert_eq!(fix_mojibake(text), text);
    }
}

#[test]
fn quality_tags_are_stripped_from_both_sides() {
    let cases = [
        "NCAAF 16: Robert Morris at Wagner 12pm [1080p]",
        "[1080p] NCAAF 16: Robert Morris at Wagner 12pm",
        "NCAAF 21: 3:30PM Robert Morris at Wagner [1080p]",
        "NCAAF 01: Robert Morris vs Wagner @ Oct 24 7:00 PM [1080p]",
        "Robert Morris at Wagner 1080p",
        "Robert Morris at Wagner 1080P",
        "Robert Morris at Wagner (1080i)",
        "Robert Morris at Wagner [720p]",
        "Robert Morris at Wagner [2160p]",
        "Robert Morris at Wagner (4K)",
        "Robert Morris at Wagner HD 1080p",
        "Robert Morris at Wagner | 1080p",
        "Robert Morris at Wagner FHD",
    ];
    for case in cases {
        let result = classify(case);
        assert_eq!(result.category, StreamCategory::TeamVsTeam, "{case}");
        assert_eq!(result.team1.as_deref(), Some("Robert Morris"), "{case}");
        assert_eq!(result.team2.as_deref(), Some("Wagner"), "{case}");
    }
}

#[test]
fn a_tagged_source_title_is_not_a_team_named_after_the_tag() {
    let result = classify("USA: NCAAF PACKAGE [1080p]");
    assert_eq!(result.team1.as_deref(), Some("PACKAGE"));
    assert_eq!(result.team2, None);
}

#[test]
fn a_tag_never_leaves_empty_brackets_behind() {
    let result = classify("Robert Morris at Wagner [1080p]");
    let team2 = result.team2.unwrap_or_default();
    assert!(!team2.contains('[') && !team2.contains('('));
}

#[test]
fn digit_bearing_names_are_untouched() {
    let cases = [
        ("San Francisco 49ers vs Philadelphia 76ers", "San Francisco 49ers", "Philadelphia 76ers"),
        ("France U20 vs Spain U-21", "France U20", "Spain U-21"),
    ];
    for (stream, team1, team2) in cases {
        let result = classify(stream);
        assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some(team1), Some(team2)), "{stream}");
    }
    for name in ["Daytona 500", "Formula 1 Grand Prix", "Coca-Cola 600"] {
        assert_eq!(classify(name).team1.as_deref(), Some(name), "{name}");
    }
    for text in ["Daytona 500", "Phoenix 1080", "Ipswich Town 1878", "Top 250", "1. FC Koln"] {
        assert_eq!(strip_quality_tags(text), text);
    }
}

#[test]
fn nfl_schedule_metadata_does_not_pollute_the_first_team() {
    let cases = [
        ("NFL | 02 - TNF 8:35pm 49ers at Rams", "49ers", "Rams"),
        ("NFL | 15 - SNF 8:20pm Cowboys at Giants", "Cowboys", "Giants"),
        ("US| NFL LIVE 02 - MNF 8:15pm Broncos at Chiefs", "Broncos", "Chiefs"),
        ("NFL : 01 - TNF 8:15pm Lions at Bills", "Lions", "Bills"),
    ];
    for (stream, team1, team2) in cases {
        let result = classify(stream);
        assert_eq!(result.category, StreamCategory::TeamVsTeam, "{stream}");
        assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some(team1), Some(team2)), "{stream}");
    }
}

#[test]
fn catchup_metadata_is_stripped_and_its_start_kept() {
    let (masked, extracted_date, extracted_time, zone) = extract_and_mask_datetime(
        "MLB 02 | Dodgers x Yankees start:2026-07-19 17:35:00 stop:2026-07-20 00:48:20",
        reference_day(),
    );
    assert_eq!(masked, "MLB 02 | Dodgers x Yankees");
    assert_eq!(extracted_date, Some(date(2026, 7, 19)));
    assert_eq!(extracted_time, Some(time(17, 35)));
    assert_eq!(zone, None);

    let (masked, extracted_date, extracted_time, _) =
        extract_and_mask_datetime("MLB 02 | Dodgers x Yankees start:2026-07-19 17:35:00 stop:20", reference_day());
    assert_eq!(masked, "MLB 02 | Dodgers x Yankees");
    assert_eq!(extracted_date, Some(date(2026, 7, 19)));
    assert_eq!(extracted_time, Some(time(17, 35)));

    let (masked, extracted_date, extracted_time, _) =
        extract_and_mask_datetime("NHL | Bruins vs Rangers start:2026-01-09 19:00:00", reference_day());
    assert_eq!(masked, "NHL | Bruins vs Rangers");
    assert_eq!(extracted_date, Some(date(2026, 1, 9)));
    assert_eq!(extracted_time, Some(time(19, 0)));
}

#[test]
fn a_catchup_stream_classifies_end_to_end() {
    let result = classify("MLB 02 | Dodgers x Yankees start:2026-07-19 17:35:00 stop:2026-07-20 00:48:20");
    assert_eq!(result.category, StreamCategory::TeamVsTeam);
    assert_eq!(result.team1.as_deref(), Some("Dodgers"));
    assert_eq!(result.team2.as_deref(), Some("Yankees"));
    assert_eq!(result.league_hint.and_then(|hint| hint.as_single().map(str::to_string)), Some("mlb".to_string()));
    assert_eq!(result.normalized.extracted_date, Some(date(2026, 7, 19)));
}

#[test]
fn an_invalid_catchup_timestamp_still_strips_the_tail() {
    let (masked, extracted_date, extracted_time, _) = extract_and_mask_datetime(
        "MLB | Dodgers x Yankees start:2026-13-40 17:35:00 stop:2026-07-20 00:48:20",
        reference_day(),
    );
    assert_eq!(masked, "MLB | Dodgers x Yankees");
    assert_eq!(extracted_date, None);
    assert_eq!(extracted_time, None);
}

#[test]
fn a_word_start_in_team_context_is_not_catchup_metadata() {
    let (masked, extracted_date, _, _) =
        extract_and_mask_datetime("NBA | Lakers vs Celtics start of season", reference_day());
    assert!(masked.contains("start of season"));
    assert_eq!(extracted_date, None);
}

#[test]
fn a_plain_time_stream_keeps_its_time_and_zone() {
    let normalized = normalize_stream("NHL | Bruins vs Rangers 7:00 PM ET", reference_day());
    assert_eq!(normalized.extracted_time, Some(time(19, 0)));
    assert_eq!(normalized.extracted_tz.as_deref(), Some("America/New_York"));
}

#[test]
fn a_standalone_timezone_suffix_needs_a_word_boundary() {
    for text in ["Sinner vs Gomez", "Honved vs Budapest", "Hoffenheim vs Stuttgart"] {
        let result = normalize_stream(text, reference_day());
        assert_eq!(result.normalized, text);
        assert_eq!(result.extracted_tz, None);
    }
    let result = normalize_stream("Lakers vs Celtics @ ET", reference_day());
    assert_eq!(result.normalized, "Lakers vs Celtics");
    assert_eq!(result.extracted_tz.as_deref(), Some("America/New_York"));
}

#[test]
fn a_live_status_prefix_is_removed() {
    let cases = [
        ("DIRECTO España - Inglaterra", "España - Inglaterra", "DIRECTO"),
        ("EN DIRECTO España vs Inglaterra", "España vs Inglaterra", "EN DIRECTO"),
        ("EN VIVO Boca vs River", "Boca vs River", "EN VIVO"),
        ("AO VIVO Flamengo x Palmeiras", "Flamengo x Palmeiras", "AO VIVO"),
        ("DIRETTA Juventus - Milan", "Juventus - Milan", "DIRETTA"),
        ("Direkt Malmö - AIK", "Malmö - AIK", "Direkt"),
        ("DIRECTO: España vs Inglaterra", "España vs Inglaterra", "DIRECTO:"),
    ];
    for (input, expected, removed) in cases {
        assert_eq!(strip_live_status_prefix(input), (expected.to_string(), Some(removed.to_string())), "{input}");
    }
    assert_eq!(strip_live_status_prefix(""), (String::new(), None));
    assert_eq!(strip_live_status_prefix("Real Madrid - Barcelona"), ("Real Madrid - Barcelona".to_string(), None));
    assert_eq!(strip_live_status_prefix("Directos United vs City"), ("Directos United vs City".to_string(), None));
    assert_eq!(strip_live_status_prefix("Live Oak FC vs Austin"), ("Live Oak FC vs Austin".to_string(), None));
}

#[test]
fn stacked_provider_and_live_prefixes_strip_in_either_order() {
    for stream in ["DAZN DIRECTO Real Madrid - Barcelona", "DIRECTO DAZN Real Madrid - Barcelona"] {
        let normalized = normalize_stream(stream, reference_day()).normalized;
        assert!(!normalized.to_lowercase().contains("directo"), "{stream}");
        assert!(!normalized.to_lowercase().contains("dazn"), "{stream}");
    }
}

#[test]
fn a_trailing_kick_off_clock_is_not_a_team() {
    let titles = [
        "Live UEFA Nations League|England v Spain: Kick-off 7.45pm",
        "England v Spain: Kick-off 7.45pm",
        "England v Spain (Kick-off 7.45pm)",
        "Live International Football|England v Spain. Kick-off 7.45pm",
        "England v Spain - Kickoff 19:45 BST",
    ];
    for title in titles {
        let result = classify(title);
        assert_eq!(result.category, StreamCategory::TeamVsTeam, "{title}");
        assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("England"), Some("Spain")), "{title}");
        assert!(!result.normalized.normalized.contains("Kick-off"), "{title}");
        assert_eq!(result.normalized.extracted_date, None, "{title}");
    }
}

#[test]
fn non_clock_kick_off_text_is_preserved() {
    let title = "Kick-Off FC v Spain: Kick-off coverage begins soon";
    assert_eq!(strip_kickoff_suffix(title), title);
    assert_eq!(classify(title).team1.as_deref(), Some("Kick-Off FC"));
    let only_trailing = "Kick-off 7.45pm special | England v Spain";
    assert_eq!(strip_kickoff_suffix(only_trailing), only_trailing);
}

#[test]
fn an_earlier_time_hint_survives_the_kick_off_strip() {
    let result = normalize_stream("England v Spain @ 19:00 GMT: Kick-off 7.45pm", reference_day());
    assert_eq!(result.extracted_time.map(|value| value.hour()), Some(19));
    assert!(!result.normalized.contains("Kick-off"));
}

#[test]
fn both_normalizers_agree_on_apostrophes() {
    for text in ["Hawai'i", "American Int'l", "G'town Col", "O'Reilly", "Ha'a"] {
        assert_eq!(normalize_for_matching(text), normalize_text(text), "{text}");
    }
    assert_eq!(normalize_for_matching("Hawai'i"), "hawaii");
    assert_eq!(normalize_for_matching("Hawai’i"), normalize_for_matching("Hawai'i"));
}

#[test]
fn native_city_spellings_translate_identically_on_both_sides() {
    for name in [
        "1. FC Nürnberg",
        "Hannover 96",
        "TSV Eintracht Braunschweig",
        "Sevilla",
        "Venezia",
        "F.C. København",
        "IFK Göteborg",
    ] {
        assert_eq!(normalize_for_matching(name), normalize_text(name), "{name}");
    }
    assert_eq!(normalize_for_matching("FC Bayern München"), "fc bayern munich");
    assert_eq!(normalize_for_matching("1. FC Nürnberg"), "1 fc nuremberg");
    assert_eq!(translate_cities("First Vienna Wiener SC"), "First Vienna Wiener SC");
    assert_eq!(translate_cities("Roman Reigns"), "Roman Reigns");
}

#[test]
fn city_translation_is_idempotent() {
    for (_, english) in crate::matching::constants::city_translations() {
        assert_eq!(&translate_cities(english), english);
    }
    for name in ["1. FC Nürnberg", "Sevilla", "F.C. København"] {
        let once = normalize_for_matching(name);
        assert_eq!(normalize_text(&once), once, "{name}");
    }
}

#[test]
fn a_pipe_tail_is_handed_to_the_matcher() {
    let result = classify("NCAAF 002: ROBERT MORRIS AT WAGNER | 8.29 12:00PM | NEC FRONT ROW");
    assert!(result.team2.unwrap_or_default().contains('|'));
}

#[test]
fn a_datetime_only_tail_is_recognized() {
    assert!(is_datetime_tail("DATE_MASK TIME_MASK"));
    for tail in ["Sep 10 10:00AM ET", "11 Sep 12:00 PM", "6 Sep 01:00 PM", "(2026-09-12 19:00:00)"] {
        assert!(is_datetime_tail(tail), "{tail}");
    }
    assert!(is_datetime_tail(""));
    assert!(is_datetime_tail("   "));
    for tail in ["9 Sep 07:30 PM London", "Celtics", "Wisconsin Fri DATE_MASK TIME_MASK"] {
        assert!(!is_datetime_tail(tail), "{tail}");
    }
}

#[test]
fn a_date_at_never_wins_the_separator_scan() {
    let normalized = normalize_stream("US Open 11: Court 8 @ Sep 10 10:00AM ET", reference_day());
    assert_eq!(
        find_game_separator(&normalized.normalized, crate::matching::detection::DetectionKeywords::builtin()),
        None
    );
    let normalized = normalize_stream("Sep 9 Final: Court 8 @ Sep 11 10:00AM ET", reference_day());
    assert_eq!(
        find_game_separator(&normalized.normalized, crate::matching::detection::DetectionKeywords::builtin()),
        None
    );
    let normalized =
        normalize_stream("BIG10+ 21: Soccer (M) Ohio State at Wisconsin Fri @ Sep 11 08:00PM ET", reference_day());
    assert_eq!(
        find_game_separator(&normalized.normalized, crate::matching::detection::DetectionKeywords::builtin())
            .map(|(separator, _)| separator),
        Some(" at ".to_string())
    );
    let normalized = normalize_stream("DAZN CA 16: MLTT - Week 1, Day 1 @ 11 Sep 03:00 PM ET", reference_day());
    assert_eq!(
        find_game_separator(&normalized.normalized, crate::matching::detection::DetectionKeywords::builtin()),
        None
    );
}

#[test]
fn a_datetime_only_tail_never_becomes_a_team() {
    for stream in [
        "US Open 11: Court 8 @ Sep 10 10:00AM ET",
        "TSN+ 19: US Open: Day #13 - Court 11 (ft. Wheelchair Doubles Finals) @ 11 Sep 12:00 PM ET",
        "TSN+ 03: Formula 1 Pit Lane - Spanish Grand Prix Practice #1 @ 11 Sep 07:20 AM ET",
    ] {
        let result = classify(stream);
        assert_ne!(result.category, StreamCategory::TeamVsTeam, "{stream}");
        assert_eq!(result.team1, None, "{stream}");
    }
    let result = classify("BIG10+ 21: Soccer (M) Ohio State at Wisconsin Fri @ Sep 11 08:00PM ET");
    assert_eq!(result.category, StreamCategory::TeamVsTeam);
    assert!(result.team1.unwrap_or_default().ends_with("Ohio State"));
    assert!(result.team2.unwrap_or_default().starts_with("Wisconsin"));
}

#[test]
fn genuine_separators_are_preserved() {
    let result = classify("NBA | Lakers @ Celtics");
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Lakers"), Some("Celtics")));

    let result = classify("Sky Sports + 01: EFL Championship Derby v West Brom @ 9 Sep 07:30 PM London");
    assert_eq!(result.separator_found.as_deref(), Some(" v "));
    assert!(result.team2.unwrap_or_default().starts_with("West Brom"));

    let result = classify("ESPN+ 95: Utah Valley vs. #20 Marshall @ Sep 11 7:10PM ET");
    assert_eq!(result.separator_found.as_deref(), Some(" vs. "));
    assert_eq!(result.team1.as_deref(), Some("Utah Valley"));
    assert_eq!(result.team2.as_deref(), Some("#20 Marshall"));
}

#[test]
fn a_reversed_day_at_month_tail_keeps_the_real_separator() {
    let result = classify("MiLB 08: MiLB A 05: Daytona Tortugas at Bradenton Marauders 30 @ Jun 06:30 PM ET");
    assert_eq!(result.category, StreamCategory::TeamVsTeam);
    assert!(result.team1.unwrap_or_default().ends_with("Daytona Tortugas"));
    assert_eq!(result.team2.as_deref(), Some("Bradenton Marauders"));
    assert_eq!(result.normalized.extracted_date, Some(date(2026, 6, 30)));
}

#[test]
fn a_month_named_team_is_not_eaten_by_the_date_pattern() {
    let result = normalize_stream("Daytona Tortugas at Bradenton Marauders 30 @ Jun 06:30 PM ET", reference_day());
    assert_eq!(result.extracted_date, Some(date(2026, 6, 30)));
    let result = classify("MiLB 17: MiLB AA 04: Erie SeaWolves at Akron RubberDucks 30 @ Jun 06:35 PM ET");
    assert_eq!(result.team2.as_deref(), Some("Akron RubberDucks"));
    assert_eq!(result.normalized.extracted_date, Some(date(2026, 6, 30)));
}

#[test]
fn ordinary_dates_still_parse() {
    let normalized = normalize_stream("Arsenal vs Chelsea 14 Jan 3:00 PM ET", reference_day());
    let extracted = normalized.extracted_date.expect("date");
    assert_eq!((extracted.month(), extracted.day()), (1, 14));

    let normalized = normalize_stream("Yankees vs Red Sox Dec 31", reference_day());
    let extracted = normalized.extracted_date.expect("date");
    assert_eq!((extracted.month(), extracted.day()), (12, 31));

    let normalized = normalize_stream("Game on June 30 tonight", reference_day());
    let extracted = normalized.extracted_date.expect("date");
    assert_eq!((extracted.month(), extracted.day()), (6, 30));
}

#[test]
fn a_number_before_at_is_not_a_day() {
    for name in [
        "ESPN+ 06: Court 12 @ Sep 01 11:00AM ET",
        "ESPN+ 07: Stadium 17 @ Sep 01 11:00AM ET",
        "NASCAR Cup Series Race 2 @ Sep 01 3:00PM ET",
    ] {
        let normalized = normalize_stream(name, reference_day());
        let extracted = normalized.extracted_date.expect("date");
        assert_eq!((extracted.month(), extracted.day()), (9, 1), "{name}");
    }
    let normalized = normalize_stream("ESPN+ 06: Court 12 @ Sep 01 11:00AM ET", reference_day());
    assert!(normalized.normalized.contains("Court 12"));

    let normalized = normalize_stream("Tortugas at Marauders 30 @ Jun 7 PM ET", reference_day());
    let extracted = normalized.extracted_date.expect("date");
    assert_eq!((extracted.month(), extracted.day()), (6, 30));
}

#[test]
fn a_leading_channel_brand_is_reported_and_removed() {
    let cases = [
        ("ESPN+ 45: Lakers vs Celtics", "45: Lakers vs Celtics", "espn+"),
        ("DAZN Real Madrid - Barcelona", "Real Madrid - Barcelona", "dazn"),
        ("Sky Sports 01: Arsenal vs Chelsea", "01: Arsenal vs Chelsea", "sky sports"),
        ("Bruins vs Rangers", "Bruins vs Rangers", ""),
    ];
    for (input, expected, prefix) in cases {
        let (cleaned, found) = crate::matching::normalizer::strip_provider_prefix(input);
        assert_eq!(cleaned, expected, "{input}");
        assert_eq!(found.as_deref(), Some(prefix).filter(|value| !value.is_empty()), "{input}");
    }
    let normalized = normalize_stream("ESPN+ 45: Lakers vs Celtics", reference_day());
    assert_eq!(normalized.provider_prefix.as_deref(), Some("espn+"));
    let normalized = normalize_stream("Lakers vs Celtics", reference_day());
    assert_eq!(normalized.provider_prefix, None);
}

#[test]
fn a_leading_brand_does_not_hide_the_league_hint() {
    for stream in ["ESPN+ 45: NBA Lakers vs Celtics", "DAZN NBA Lakers vs Celtics"] {
        let result = classify(stream);
        assert_eq!(result.team1.as_deref(), Some("Lakers"), "{stream}");
        assert_eq!(result.team2.as_deref(), Some("Celtics"), "{stream}");
        assert_eq!(
            result.league_hint.and_then(|hint| hint.as_single().map(str::to_string)),
            Some("nba".to_string()),
            "{stream}"
        );
    }
}

#[test]
fn broadcast_networks_are_noise_in_a_matched_team_name() {
    assert_eq!(normalize_for_matching("MIL Bucks ( ESPN Feed )"), "mil bucks");
    assert_eq!(normalize_for_matching("Lakers (FOX)"), "lakers");
    assert_eq!(normalize_for_matching("Yankees vs Red Sox on TBS"), "yankees vs red sox on");
}

#[test]
fn competition_markers_are_stripped_from_a_team_name() {
    use crate::matching::classifier::clean_team_name;
    let keywords = crate::matching::detection::DetectionKeywords::builtin();
    for (name, expected) in [
        ("Arsenal (Round 3)", "Arsenal"),
        ("Chelsea (3rd Round)", "Chelsea"),
        ("United (Group A)", "United"),
        ("City (Leg 1)", "City"),
        ("Spurs (Semi-Final)", "Spurs"),
        ("Rangers (Play-off)", "Rangers"),
    ] {
        assert_eq!(clean_team_name(name, false, keywords), expected, "{name}");
    }
}

#[test]
fn channel_labels_are_stripped_from_a_team_name() {
    use crate::matching::classifier::clean_team_name;
    let keywords = crate::matching::detection::DetectionKeywords::builtin();
    for (name, expected) in [
        ("02 - Bills", "Bills"),
        ("15 : Lakers", "Lakers"),
        ("01 Bills", "Bills"),
        ("NFL 03 3PM Texans", "Texans"),
        ("MNF Playbook: Chiefs", "Chiefs"),
        ("3PM Texans", "Texans"),
    ] {
        assert_eq!(clean_team_name(name, false, keywords), expected, "{name}");
    }
}

#[test]
fn a_pipe_prefix_that_is_a_league_or_datetime_is_dropped() {
    use crate::matching::classifier::clean_team_name;
    let keywords = crate::matching::detection::DetectionKeywords::builtin();
    assert_eq!(clean_team_name("NFL | Bills", false, keywords), "Bills");
    assert_eq!(clean_team_name("DATE_MASK | Bills", false, keywords), "Bills");
    assert_eq!(clean_team_name("US (Paramount 010) | Bills", false, keywords), "Bills");
    assert_eq!(
        clean_team_name("Montreal Canadiens | Bell Centre", false, keywords),
        "Montreal Canadiens | Bell Centre"
    );
}

#[test]
fn newlines_in_a_stream_name_become_spaces() {
    let normalized = normalize_stream("NFL\n01: Bills vs Broncos", reference_day());
    assert_eq!(normalized.normalized, "NFL 01: Bills vs Broncos");
}
