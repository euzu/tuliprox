//! Tennis matching: player pairs, court/round feeds and guide programmes.

use crate::{
    matching::{
        classifier::{classify_stream, ClassifyOptions, StreamCategory},
        result::FailedReason,
        tennis_matcher::{
            court_key, draw_hints, extract_courts, extract_round, match_feed, match_program, match_tennis,
            match_to_event, named_tournaments, pair_score, parsed_side_is_pair, round_key, side_score,
            tournament_guard, venue_city, TennisContext, TennisSettings,
        },
        tests::support::{day, unix},
    },
    model::{Event, EventType, Team, Venue},
};
use std::collections::BTreeMap;

fn player(name: &str, surname: &str) -> Team {
    Team {
        id: format!("player_{}", name.to_lowercase().replace(' ', "_")),
        provider: "espn".to_string(),
        name: name.to_string(),
        short_name: name.to_string(),
        abbreviation: surname.to_string(),
        league: "atp".to_string(),
        sport: "tennis".to_string(),
        ..Team::default()
    }
}

fn tennis_event(id: &str, first: Team, second: Team, start_unix: i64) -> Event {
    Event {
        id: id.to_string(),
        league: "atp".to_string(),
        sport: "tennis".to_string(),
        name: format!("Wimbledon: {} vs {}", first.name, second.name),
        short_name: format!("{} vs {}", first.name, second.name),
        start_unix,
        home: second,
        away: first,
        tournament_name: Some("Wimbledon".to_string()),
        ..Event::default()
    }
}

fn options() -> ClassifyOptions<'static> {
    ClassifyOptions::new(day(2026, 9, 27)).with_event_type(EventType::Event).with_event_league_sport("tennis")
}

fn classified(name: &str) -> crate::matching::classifier::ClassifiedStream { classify_stream(name, &options()) }

fn zheng() -> Team { player("Qinwen Zheng", "Zheng") }
fn norrie() -> Team { player("Cameron Norrie", "Norrie") }
fn sinner() -> Team { player("Jannik Sinner", "Sinner") }
fn kecmanovic() -> Team { player("Miomir Kecmanovic", "Kecmanovic") }

#[test]
fn a_surname_subset_scores_an_exact_hit() {
    assert_eq!(side_score("wimbledon zheng", &zheng(), Some(false)), 100);
    assert_eq!(side_score("uk bbci 011 wimbledon no 2 court zheng", &zheng(), Some(false)), 100);
}

#[test]
fn a_multiword_surname_matches() {
    let player = player("Alejandro Davidovich Fokina", "Davidovich Fokina");
    assert_eq!(side_score("davidovich fokina", &player, Some(false)), 100);
}

#[test]
fn a_doubles_pair_matches_across_joiners() {
    let player = player("Edouard Roger-Vasselin / Laura Siegemund", "Roger-Vasselin/Siegemund");
    assert!(side_score("roger_vasselin siegemund", &player, Some(true)) >= 75);
}

#[test]
fn both_sides_must_match_the_same_event() {
    assert!(pair_score("zheng", "someone else", &zheng().clone(), &norrie().clone(), Some(false), Some(false)) < 75);
    assert_eq!(
        pair_score("wimbledon zheng", "norrie", &norrie().clone(), &zheng().clone(), Some(false), Some(false)),
        100
    );
    assert_eq!(pair_score("norrie", "zheng", &norrie().clone(), &zheng().clone(), Some(false), Some(false)), 100);
}

#[test]
fn a_parsed_side_knows_whether_it_is_a_pair() {
    assert_eq!(parsed_side_is_pair(Some("Nys/Roger-Vasselin")), Some(true));
    assert_eq!(parsed_side_is_pair(Some("Krejcikova & Siniakova")), Some(true));
    assert_eq!(parsed_side_is_pair(Some("jannik_sinner")), None);
    assert_eq!(parsed_side_is_pair(Some("Zheng")), Some(false));
    assert_eq!(parsed_side_is_pair(None), None);
}

#[test]
fn the_player_pairs_event_is_chosen() {
    let today = day(2026, 6, 29);
    let zheng_norrie = tennis_event("188-1", zheng(), norrie(), unix(today, 12, 30));
    let sinner_kecmanovic = tennis_event("188-2", sinner(), kecmanovic(), unix(today, 13, 30));
    let events = [&sinner_kecmanovic, &zheng_norrie];
    let stream = classified("Wimbledon: Zheng vs Norrie @ Jun 29 12:30 PM :Tennis  13 [1080p]");
    assert_eq!(stream.category, StreamCategory::TennisMatch);
    let ctx = TennisContext {
        stream_name: &stream.normalized.original,
        target_date: today,
        user_tz: chrono_tz::America::New_York,
        classified: &stream,
    };
    let outcome = match_to_event(&ctx, &events, "atp", false, &TennisSettings::default());
    assert!(outcome.is_matched());
    assert_eq!(outcome.event.map(|event| event.id), Some("188-1".to_string()));
}

#[test]
fn a_widened_date_fallback_requires_a_unique_top() {
    let today = day(2026, 6, 29);
    let event = tennis_event("188-1", zheng(), norrie(), unix(today, 12, 30));
    let older = tennis_event("188-9", zheng(), norrie(), unix(day(2026, 6, 27), 12, 30));
    let stream = classified("Wimbledon: Zheng vs Norrie");
    let ctx = TennisContext {
        stream_name: &stream.normalized.original,
        target_date: today,
        user_tz: chrono_tz::America::New_York,
        classified: &stream,
    };
    let widest = [&event, &older];
    assert!(!match_to_event(&ctx, &widest, "atp", true, &TennisSettings::default()).is_matched());
    let narrow = [&event];
    assert!(match_to_event(&ctx, &narrow, "atp", true, &TennisSettings::default()).is_matched());
}

#[test]
fn the_tournament_the_stream_names_vetoes_other_tournaments() {
    let today = day(2026, 7, 6);
    let mut wimbledon = tennis_event("wim", zheng(), norrie(), unix(today, 12, 0));
    wimbledon.tournament_name = Some("Wimbledon".to_string());
    let mut nordea = tennis_event("nor", zheng(), norrie(), unix(today, 12, 0));
    nordea.tournament_name = Some("Nordea Open".to_string());
    let pool = [&wimbledon, &nordea];
    let (kept, vetoed) = tournament_guard("wimbledon zheng norrie", &pool, false);
    assert_eq!(kept.iter().map(|event| event.id.as_str()).collect::<Vec<_>>(), ["wim"]);
    assert_eq!(vetoed.iter().map(|event| event.id.as_str()).collect::<Vec<_>>(), ["nor"]);

    let stream = classified("Wimbledon: Zheng vs Norrie");
    let ctx = TennisContext {
        stream_name: &stream.normalized.original,
        target_date: today,
        user_tz: chrono_tz::UTC,
        classified: &stream,
    };
    let outcome = match_to_event(&ctx, &pool, "atp", false, &TennisSettings::default());
    assert!(outcome.is_matched());
    assert_eq!(outcome.event.map(|event| event.id), Some("wim".to_string()));
}

#[test]
fn a_match_in_the_vetoed_tournament_reports_the_mismatch() {
    let today = day(2026, 7, 6);
    let mut other = tennis_event("other", zheng(), norrie(), unix(today, 12, 0));
    other.tournament_name = Some("Nordea Open".to_string());
    let mut wimbledon = tennis_event("wim", sinner(), kecmanovic(), unix(today, 12, 0));
    wimbledon.tournament_name = Some("Wimbledon".to_string());
    let stream = classified("Wimbledon: Zheng vs Norrie");
    let ctx = TennisContext {
        stream_name: &stream.normalized.original,
        target_date: today,
        user_tz: chrono_tz::UTC,
        classified: &stream,
    };
    let pool = [&other, &wimbledon];
    let outcome = match_to_event(&ctx, &pool, "atp", false, &TennisSettings::default());
    assert_eq!(outcome.failed_reason, Some(FailedReason::TennisTournamentMismatch));
}

#[test]
fn courts_are_extracted_most_specific_first() {
    assert_eq!(
        extract_courts("wimbledon day 6 no 1 court ft rybakina zverev"),
        ["1"].into_iter().map(str::to_string).collect()
    );
    assert_eq!(
        extract_courts("wimbledon day 4 court 4 and court 12 ft fernandez doubles"),
        ["12", "4"].into_iter().map(str::to_string).collect()
    );
    assert_eq!(
        extract_courts("wimbledon day 5 centre court ft djokovic sabalenka"),
        ["centre"].into_iter().map(str::to_string).collect()
    );
    assert!(extract_courts("wimbledon second round").is_empty());
    assert_eq!(court_key("No. 1 Court").as_deref(), Some("1"));
    assert_eq!(court_key("Centre Court").as_deref(), Some("centre"));
    assert_eq!(court_key("Court 17 Roehampton").as_deref(), Some("17"));
    assert_eq!(court_key("Show Court 1 Roehampton").as_deref(), Some("show 1"));
}

#[test]
fn rounds_are_canonicalised() {
    assert_eq!(extract_round("wimbledon second round").as_deref(), Some("round 2"));
    assert_eq!(extract_round("wimbledon round 3").as_deref(), Some("round 3"));
    assert_eq!(extract_round("wimbledon quarterfinals day 9").as_deref(), Some("quarterfinals"));
    assert_eq!(extract_round("wimbledon semi final").as_deref(), Some("semifinals"));
    assert_eq!(extract_round("wimbledon final").as_deref(), Some("final"));
    assert_eq!(extract_round("wimbledon day 6 no 1 court"), None);
    assert_eq!(extract_round("wimbledon octavos de final"), None);
    assert_eq!(extract_round("cuartos de final wimbledon"), None);
    assert_eq!(round_key(Some("Round 4")).as_deref(), Some("round 4"));
}

#[test]
fn draw_hints_and_venue_city_are_read() {
    assert_eq!(draw_hints("ladies singles semifinals"), (Some("women".to_string()), Some("singles".to_string())));
    assert_eq!(draw_hints("gentlemens doubles semifinals"), (Some("men".to_string()), Some("doubles".to_string())));
    assert_eq!(draw_hints("womens singles").0.as_deref(), Some("women"));
    assert_eq!(draw_hints("mixed doubles final"), (None, Some("mixed".to_string())));
    assert_eq!(draw_hints("wimbledon day 8 no 1 court"), (None, None));

    let mut event = tennis_event("v", zheng(), norrie(), 0);
    event.venue = Some(Venue { name: "Vienna, Austria".to_string(), ..Venue::default() });
    assert_eq!(venue_city(&event), "vienna");
    event.venue = Some(Venue { name: "Centre Court".to_string(), ..Venue::default() });
    assert_eq!(venue_city(&event), "");
}

fn court_event(id: &str, league: &str, court: &str, start_unix: i64, round_name: &str) -> Event {
    let mut event = tennis_event(
        id,
        player(&format!("Player {id}A"), &format!("{id}A")),
        player(&format!("Player {id}B"), &format!("{id}B")),
        start_unix,
    );
    event.league = league.to_string();
    event.court = Some(court.to_string());
    event.round_name = Some(round_name.to_string());
    event
}

fn events_map(events: Vec<Event>) -> BTreeMap<String, Vec<Event>> {
    let mut map: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for event in events {
        map.entry(event.league.clone()).or_default().push(event);
    }
    map
}

#[test]
fn a_court_feed_fans_out_to_that_courts_matches() {
    let today = day(2026, 7, 4);
    let events = events_map(vec![
        court_event("m1", "atp", "No. 1 Court", unix(today, 8, 0), "Round 4"),
        court_event("m2", "wta", "No. 1 Court", unix(today, 10, 0), "Round 4"),
        court_event("m3", "atp", "Court 18", unix(today, 8, 0), "Round 4"),
    ]);
    let stream = classified("Wimbledon Day #6 No 1 Court ft Rybakina Zverev @ Jul 4 8:00 AM :Tennis  04");
    let outcomes = match_feed(
        &stream,
        &["atp".to_string(), "wta".to_string()],
        today,
        &events,
        chrono_tz::America::New_York,
        &TennisSettings::default(),
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| outcome.is_matched())
            .map(|outcome| outcome.event.as_ref().map(|event| event.id.clone()))
            .collect::<Vec<_>>(),
        [Some("m1".to_string()), Some("m2".to_string())]
    );
    for outcome in &outcomes {
        assert_eq!(outcome.epg_program_start, outcome.event.as_ref().map(|event| event.start_unix));
        assert_eq!(outcome.epg_program_end, outcome.event.as_ref().map(|event| event.start_unix + 3 * 3600));
    }
}

#[test]
fn a_round_feed_fans_out_to_that_rounds_matches() {
    let today = day(2026, 7, 2);
    let events = events_map(vec![
        court_event("r1", "atp", "Court 5", unix(today, 6, 0), "Round 2"),
        court_event("r2", "wta", "Court 8", unix(today, 6, 0), "Round 2"),
        court_event("r3", "atp", "Court 5", unix(today, 12, 0), "Round 1"),
    ]);
    let stream = classified("Wimbledon Second Round @ Jul 2 5:00 AM :Tennis  01");
    let outcomes = match_feed(
        &stream,
        &["atp".to_string(), "wta".to_string()],
        today,
        &events,
        chrono_tz::America::New_York,
        &TennisSettings::default(),
    );
    assert_eq!(
        outcomes.iter().map(|outcome| outcome.event.as_ref().map(|event| event.id.clone())).collect::<Vec<_>>(),
        [Some("r1".to_string()), Some("r2".to_string())]
    );
}

#[test]
fn an_ambient_feed_fails_with_a_clear_reason() {
    let today = day(2026, 7, 4);
    let stream = classified("Wimbledon Press Conferences");
    let outcomes = match_feed(
        &stream,
        &["atp".to_string()],
        today,
        &BTreeMap::new(),
        chrono_tz::America::New_York,
        &TennisSettings::default(),
    );
    assert_eq!(outcomes.len(), 1);
    assert!(!outcomes[0].is_matched());
    assert!(outcomes[0].detail.clone().unwrap_or_default().contains("Ambient tennis feed"));
}

#[test]
fn a_court_feed_scopes_to_the_named_tournament() {
    let today = day(2026, 7, 6);
    let mut wimbledon = court_event("wim1", "atp", "No. 1 Court", unix(today, 8, 0), "Round 4");
    wimbledon.tournament_name = Some("Wimbledon".to_string());
    let mut nordea = court_event("nor1", "atp", "Court 1", unix(today, 9, 0), "Round 4");
    nordea.tournament_name = Some("Nordea Open".to_string());
    let mut hall = court_event("hof1", "atp", "Court 1", unix(today, 10, 0), "Round 4");
    hall.tournament_name = Some("Cerity Partners Hall of Fame Open for the Van Alen Cup".to_string());
    let events = events_map(vec![wimbledon, nordea, hall]);
    let stream = classified("Wimbledon Day #8 No 1 Court ft De Minaur Fritz @ Jul 6 8:00 AM :Tennis  05");
    let outcomes = match_feed(
        &stream,
        &["atp".to_string()],
        today,
        &events,
        chrono_tz::America::New_York,
        &TennisSettings::default(),
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| outcome.is_matched())
            .map(|outcome| outcome.event.as_ref().map(|event| event.id.clone()))
            .collect::<Vec<_>>(),
        [Some("wim1".to_string())]
    );
}

#[test]
fn a_round_feed_respects_the_draw_it_declares() {
    let today = day(2026, 7, 9);
    let mut ladies = court_event("ls1", "atp", "Centre Court", unix(today, 7, 0), "Semifinals");
    ladies.draw_type = Some("Ladies' Singles".to_string());
    let mut women = court_event("ls2", "atp", "No. 1 Court", unix(today, 9, 0), "Semifinals");
    women.draw_type = Some("Women's Singles".to_string());
    let mut men_doubles = court_event("md1", "atp", "No. 1 Court", unix(today, 8, 0), "Semifinals");
    men_doubles.draw_type = Some("Gentlemen's Doubles".to_string());
    let events = events_map(vec![ladies, women, men_doubles]);
    let stream = classified("Ladies' Singles Semifinals @ Jul 9 7:00 AM :Tennis  01");
    let outcomes = match_feed(
        &stream,
        &["atp".to_string()],
        today,
        &events,
        chrono_tz::America::New_York,
        &TennisSettings::default(),
    );
    assert_eq!(
        outcomes.iter().map(|outcome| outcome.event.as_ref().map(|event| event.id.clone())).collect::<Vec<_>>(),
        [Some("ls1".to_string()), Some("ls2".to_string())]
    );
}

#[test]
fn majors_only_keeps_non_majors_out() {
    let today = day(2026, 7, 6);
    let mut slam = court_event("wim1", "atp", "No. 1 Court", unix(today, 8, 0), "Round 4");
    slam.is_major = true;
    let minor = court_event("nor1", "atp", "Court 1", unix(today, 9, 0), "Round 4");
    let events = events_map(vec![slam, minor]);
    let stream = classified("Day #8 No 1 Court @ Jul 6 8:00 AM :Tennis  02");
    let settings = TennisSettings { majors_only: true, ..TennisSettings::default() };
    let outcomes = match_feed(&stream, &["atp".to_string()], today, &events, chrono_tz::America::New_York, &settings);
    assert_eq!(
        outcomes.iter().map(|outcome| outcome.event.as_ref().map(|event| event.id.clone())).collect::<Vec<_>>(),
        [Some("wim1".to_string())]
    );
}

#[test]
fn match_tennis_routes_a_pair_stream_and_reports_a_missing_pair() {
    let today = day(2026, 6, 29);
    let event = tennis_event("188-1", zheng(), norrie(), unix(today, 12, 30));
    let stream = classified("Wimbledon: Zheng vs Norrie");
    let outcome = match_tennis(&stream, "atp", today, &[event], chrono_tz::UTC, &TennisSettings::default());
    assert!(outcome.is_matched());

    let feed = classified("Wimbledon Day #6 No 1 Court");
    let outcome = match_tennis(&feed, "atp", today, &[], chrono_tz::UTC, &TennisSettings::default());
    assert_eq!(outcome.failed_reason, Some(FailedReason::NoTennisMatch));
    assert!(outcome.detail.unwrap_or_default().contains("court/round feeds"));
}

#[test]
fn a_programme_with_a_tournament_and_a_pair_matches_one_event() {
    let today = day(2026, 7, 5);
    let mut sabalenka_osaka = tennis_event(
        "wim-so",
        player("Aryna Sabalenka", "Sabalenka"),
        player("Naomi Osaka", "Osaka"),
        unix(today, 13, 0),
    );
    sabalenka_osaka.tournament_id = Some("188".to_string());
    sabalenka_osaka.court = Some("Centre Court".to_string());
    let mut swiatek_gauff =
        tennis_event("wim-sg", player("Iga Swiatek", "Swiatek"), player("Coco Gauff", "Gauff"), unix(today, 15, 0));
    swiatek_gauff.tournament_id = Some("188".to_string());
    let mut nordea = tennis_event(
        "nor-so",
        player("Aryna Sabalenka", "Sabalenka"),
        player("Naomi Osaka", "Osaka"),
        unix(today, 14, 0),
    );
    nordea.tournament_name = Some("Nordea Open".to_string());
    let events = events_map(vec![sabalenka_osaka, swiatek_gauff, nordea]);
    let stream = classified("Sabalenka vs Osaka");
    let outcomes = match_program(
        &stream,
        "Tennis: Wimbledon Sabalenka vs Osaka",
        &["atp".to_string()],
        (unix(today, 12, 30), unix(today, 16, 0)),
        chrono_tz::UTC,
        &events,
        &TennisSettings::default(),
    );
    assert_eq!(
        outcomes.iter().map(|outcome| outcome.event.as_ref().map(|event| event.id.clone())).collect::<Vec<_>>(),
        [Some("wim-so".to_string())]
    );
}

#[test]
fn a_programme_with_a_tournament_only_is_matchup_unknown() {
    let today = day(2026, 7, 5);
    let mut event = tennis_event(
        "wim-so",
        player("Aryna Sabalenka", "Sabalenka"),
        player("Naomi Osaka", "Osaka"),
        unix(today, 13, 0),
    );
    event.tournament_id = Some("188".to_string());
    let events = events_map(vec![event]);
    let stream = classified("Tennis: Wimbledon");
    let outcomes = match_program(
        &stream,
        "Tennis: Wimbledon Day 7",
        &["atp".to_string()],
        (unix(today, 12, 0), unix(today, 20, 0)),
        chrono_tz::UTC,
        &events,
        &TennisSettings::default(),
    );
    assert_eq!(outcomes[0].failed_reason, Some(FailedReason::TennisMatchupUnknown));
}

#[test]
fn a_programme_court_matches_within_its_window() {
    let today = day(2026, 7, 5);
    let mut early = tennis_event(
        "wim-so",
        player("Aryna Sabalenka", "Sabalenka"),
        player("Naomi Osaka", "Osaka"),
        unix(today, 13, 0),
    );
    early.tournament_id = Some("188".to_string());
    early.court = Some("Centre Court".to_string());
    let mut late =
        tennis_event("wim-sg", player("Iga Swiatek", "Swiatek"), player("Coco Gauff", "Gauff"), unix(today, 15, 0));
    late.tournament_id = Some("188".to_string());
    late.court = Some("Centre Court".to_string());
    let events = events_map(vec![early, late]);
    let stream = classified("Tennis: Wimbledon");
    let outcomes = match_program(
        &stream,
        "Tennis: Wimbledon live from Centre Court",
        &["atp".to_string()],
        (unix(today, 12, 0), unix(today, 14, 0)),
        chrono_tz::UTC,
        &events,
        &TennisSettings::default(),
    );
    assert_eq!(
        outcomes.iter().map(|outcome| outcome.event.as_ref().map(|event| event.id.clone())).collect::<Vec<_>>(),
        [Some("wim-so".to_string())]
    );
}

#[test]
fn tournament_naming_is_veto_only_and_ignores_generic_words() {
    let today = day(2026, 7, 6);
    let mut nordea = tennis_event("a1", player("A", "A"), player("B", "B"), unix(today, 8, 0));
    nordea.tournament_name = Some("Nordea Open".to_string());
    let pool = [&nordea];
    assert!(named_tournaments("open day no 2 court", &pool, false).is_empty());
    assert!(named_tournaments("nordea day no 2 court", &pool, false).contains("Nordea Open"));
}
