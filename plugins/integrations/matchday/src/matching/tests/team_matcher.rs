//! Team matcher tests: short codes, aliases, tie-breaks, date and clock gates,
//! side refinement, pipe metadata and single-team matching.

use super::{
    reference_day,
    support::{day, event, identity_index, team, unix, CACHED_TEAMS},
};
use crate::{
    matching::{
        classifier::{classify_stream, ClassifiedStream, ClassifyOptions, StreamCategory},
        detection::DetectionKeywords,
        identity::{TeamIdentityIndex, TeamRow},
        matcher::{MatcherConfig, StreamMatchCache, StreamMatcher},
        result::{FailedReason, MatchMethod, MatchOutcome, ResultCategory},
        team_matcher::{
            abbrev_equals, code_cased_tokens, exact_sides, leading_pipe_segment, match_event_name, Candidate,
            TeamMatchContext, TeamMatchSettings, TeamMatcher,
        },
        Hint,
    },
    model::Event,
};
use chrono::{NaiveDate, TimeZone};
use chrono_tz::Tz;
use std::collections::{BTreeMap, BTreeSet};

fn utc(date: NaiveDate, hour: u32) -> i64 { unix(date, hour, 0) }

fn classified(name: &str, today: NaiveDate) -> ClassifiedStream { classify_stream(name, &ClassifyOptions::new(today)) }

/// Scores `events` against the stream through the candidate loop and returns the
/// outcome plus the sides after refinement.
fn run(
    stream: &str,
    events: &[Event],
    league: &str,
    target: NaiveDate,
    user_tz: Tz,
    stream_tz: Option<Tz>,
    index: Option<&TeamIdentityIndex>,
) -> (MatchOutcome, Option<String>, Option<String>) {
    let settings = TeamMatchSettings::default();
    let keywords = DetectionKeywords::builtin();
    let matcher = TeamMatcher::new(&settings, index, &[], keywords);
    let classified = classified(stream, target);
    let candidates: Vec<Candidate<'_>> = events.iter().map(|event| Candidate { league, event }).collect();
    let mut ctx = TeamMatchContext {
        stream_name: stream.to_string(),
        stream_id: 1,
        target_date: target,
        classified: &classified,
        team1: classified.team1.clone(),
        team2: classified.team2.clone(),
        user_tz,
        stream_tz,
        anchor_unix: None,
    };
    let outcome = matcher.match_against_candidates(&mut ctx, &candidates, &BTreeSet::new());
    (outcome, ctx.team1, ctx.team2)
}

fn run_simple(stream: &str, events: &[Event], league: &str, target: NaiveDate) -> MatchOutcome {
    run(stream, events, league, target, chrono_tz::UTC, None, None).0
}

// -----------------------------------------------------------------------------
// Short codes and abbreviations
// -----------------------------------------------------------------------------

fn mlb_teams() -> (crate::model::Team, crate::model::Team, crate::model::Team) {
    (
        team("San Francisco Giants", "Giants", "SF", "mlb", "baseball"),
        team("Seattle Mariners", "Mariners", "SEA", "mlb", "baseball"),
        team("Colorado Rockies", "Rockies", "COL", "mlb", "baseball"),
    )
}

#[test]
fn two_letter_codes_match_by_abbreviation() {
    let today = reference_day();
    let (giants, mariners, _) = mlb_teams();
    let game = event("mlb-1", giants, mariners, utc(today, 19), "mlb", "baseball");
    let outcome = run_simple("SF vs SEA", &[game], "mlb", today);
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
    assert_eq!(outcome.match_method, Some(MatchMethod::Fuzzy));
    assert!((outcome.confidence - 1.0).abs() < f64::EPSILON);
}

#[test]
fn a_code_does_not_fuzzy_match_a_name_that_contains_it() {
    let today = reference_day();
    let somerset = team("Somerset Patriots", "Patriots", "SOM", "milb-aa", "baseball");
    let sea_dogs = team("Portland Sea Dogs", "Sea Dogs", "POR", "milb-aa", "baseball");
    let game = event("aa-1", somerset, sea_dogs, utc(today, 19), "milb-aa", "baseball");
    let outcome = run_simple("SF vs SEA", &[game], "milb-aa", today);
    assert_eq!(outcome.category, ResultCategory::Failed, "{:?}", outcome.event);
}

#[test]
fn alternate_codes_resolve() {
    assert!(abbrev_equals("az", Some("ARI")));
    assert!(abbrev_equals("cws", Some("CHW")));
    assert!(abbrev_equals("sf", Some("SF")));
    assert!(!abbrev_equals("la", Some("LAD")));
}

#[test]
fn stopword_codes_never_match() {
    for word in ["day", "sun", "red", "old", "may", "big", "top", "pay", "run"] {
        assert!(!abbrev_equals(word, Some(&word.to_uppercase())), "{word}");
    }
    for word in ["can", "van", "sea", "sf", "col"] {
        assert!(abbrev_equals(word, Some(&word.to_uppercase())), "{word}");
    }
}

#[test]
fn a_single_side_is_still_reachable_by_code() {
    let today = reference_day();
    let (giants, mariners, _) = mlb_teams();
    let game = event("mlb-2", giants, mariners, utc(today, 19), "mlb", "baseball");
    let outcome = run_simple(
        "AZ vs COL",
        &[event_roster("mlb-3", "Arizona Diamondbacks", "ARI", "Colorado Rockies", "COL", today)],
        "mlb",
        today,
    );
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
    let mixed = run_simple("SF vs Seattle Mariners", &[game], "mlb", today);
    assert_eq!(mixed.category, ResultCategory::Matched);
}

fn event_roster(id: &str, home: &str, home_code: &str, away: &str, away_code: &str, today: NaiveDate) -> Event {
    let short = |name: &str| name.split(' ').next_back().unwrap_or(name).to_string();
    event(
        id,
        team(home, &short(home), home_code, "mlb", "baseball"),
        team(away, &short(away), away_code, "mlb", "baseball"),
        utc(today, 19),
        "mlb",
        "baseball",
    )
}

#[test]
fn full_names_are_unaffected() {
    let today = reference_day();
    let (giants, mariners, _) = mlb_teams();
    let game = event("mlb-4", giants, mariners, utc(today, 19), "mlb", "baseball");
    let outcome = run_simple("San Francisco Giants vs Seattle Mariners", &[game], "mlb", today);
    assert_eq!(outcome.category, ResultCategory::Matched);
}

#[test]
fn code_cased_tokens_follow_case() {
    assert!(code_cased_tokens(Some("CCSU AT TOLEDO")).contains("ccsu"));
    assert!(code_cased_tokens(Some("GRAMBLING STATE AT TCU")).contains("tcu"));
    assert!(!code_cased_tokens(Some("MLTT - Week 1, Day 1")).contains("day"));
    assert!(!code_cased_tokens(Some("Big Ten Network")).contains("big"));
    assert!(code_cased_tokens(Some("tb")).contains("tb"));
    assert!(code_cased_tokens(Some("NYY at AZ")).contains("ari"));
    assert!(!code_cased_tokens(Some("CCSU AT TOLEDO")).contains("toledo"));
}

#[test]
fn a_junk_side_with_a_day_token_never_code_matches() {
    let settings = TeamMatchSettings::default();
    let matcher = TeamMatcher::new(&settings, None, &[], DetectionKeywords::builtin());
    let dayton = team("Dayton Flyers", "Dayton", "DAY", "womens-college-volleyball", "volleyball");
    let south_florida = team("South Florida Bulls", "South Florida", "USF", "womens-college-volleyball", "volleyball");
    let game = event("day-1", south_florida, dayton, 1_790_000_000, "womens-college-volleyball", "volleyball");
    assert!(matcher
        .check_abbreviation_match(
            Some("TAIF Racing Season 2026 - Week 8, Day 1"),
            None,
            &game,
            (BTreeSet::new(), BTreeSet::new())
        )
        .is_none());
}

#[test]
fn a_junk_day_stream_never_matches_dayton() {
    let today = reference_day();
    let dayton = team("Dayton Flyers", "Dayton", "DAY", "womens-college-volleyball", "volleyball");
    let south_florida = team("South Florida Bulls", "South Florida", "USF", "womens-college-volleyball", "volleyball");
    let game = event("day-2", south_florida, dayton, utc(today, 15), "womens-college-volleyball", "volleyball");
    let outcome = run_simple(
        &format!("DAZN CA 16: MLTT - Week 1, Day 1 @ {} 03:00 PM ET", today.format("%-d %b")),
        std::slice::from_ref(&game),
        "womens-college-volleyball",
        today,
    );
    assert_ne!(outcome.category, ResultCategory::Matched);
    assert_eq!(outcome.failed_reason, Some(FailedReason::TeamsNotParsed));

    let full = run_simple(
        &format!("Dayton vs. South Florida @ {} 5:00PM ET", today.format("%-d %b")),
        &[game],
        "womens-college-volleyball",
        today,
    );
    assert_eq!(full.category, ResultCategory::Matched);
}

// -----------------------------------------------------------------------------
// Aliases and nicknames
// -----------------------------------------------------------------------------

fn cardinals_game(today: NaiveDate) -> Event {
    event(
        "mlb-5",
        team("St. Louis Cardinals", "Cardinals", "STL", "mlb", "baseball"),
        team("Arizona Diamondbacks", "Diamondbacks", "ARI", "mlb", "baseball"),
        utc(today, 19),
        "mlb",
        "baseball",
    )
}

#[test]
fn a_builtin_nickname_alias_matches() {
    let today = reference_day();
    for stream in ["Cardinals x D-backs", "Cardinals vs D-backs", "Cardinals vs Dbacks"] {
        let outcome = run_simple(stream, &[cardinals_game(today)], "mlb", today);
        assert_eq!(outcome.category, ResultCategory::Matched, "{stream}");
    }
}

#[test]
fn an_alias_with_punctuation_is_found_through_the_normalized_key() {
    let settings = TeamMatchSettings::default();
    let matcher = TeamMatcher::new(&settings, None, &[], DetectionKeywords::builtin());
    assert_eq!(matcher.resolve_alias("D-backs", Some("mlb")).as_deref(), Some("arizona diamondbacks"));
}

#[test]
fn a_transliterated_club_name_matches() {
    let today = reference_day();
    let olympiacos = team("Olympiacos", "Olympiacos", "OLY", "uefa.europa", "soccer");
    let jagiellonia = team("Jagiellonia Bialystok", "Jagiellonia", "JAG", "uefa.europa", "soccer");
    let game = event("uefa-1", olympiacos, jagiellonia, utc(today, 19), "uefa.europa", "soccer");
    let outcome = run_simple("Olympiakos Piraeus v Jagiellonia Białystok", &[game], "uefa.europa", today);
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
}

#[test]
fn country_names_resolve_to_the_provider_spelling() {
    let today = reference_day();
    let brazil = team("Brazil", "Brazil", "BRA", "fifa.world", "soccer");
    let morocco = team("Morocco", "Morocco", "MAR", "fifa.world", "soccer");
    let game = event("wc-1", brazil, morocco, utc(today, 19), "fifa.world", "soccer");
    let outcome = run_simple("Brasil vs Marruecos", &[game], "fifa.world", today);
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
}

// -----------------------------------------------------------------------------
// Exact-name tie-breaks
// -----------------------------------------------------------------------------

fn college_team(name: &str, short: &str, abbreviation: &str) -> crate::model::Team {
    team(name, short, abbreviation, "college-football", "football")
}

fn college_game(id: &str, home: crate::model::Team, away: crate::model::Team, today: NaiveDate) -> Event {
    event(id, home, away, utc(today, 23), "college-football", "football")
}

#[test]
fn a_bare_name_goes_to_the_team_it_names_outright() {
    let today = reference_day();
    let hoosiers = college_game(
        "big-ten",
        college_team("Indiana Hoosiers", "Indiana", "IU"),
        college_team("Illinois Fighting Illini", "Illinois", "ILL"),
        today,
    );
    let sycamores = college_game(
        "mvfc",
        college_team("Indiana State Sycamores", "Indiana St", "INST"),
        college_team("Illinois State Redbirds", "Illinois St", "ILST"),
        today,
    );
    for events in [vec![sycamores.clone(), hoosiers.clone()], vec![hoosiers.clone(), sycamores.clone()]] {
        let outcome = run_simple("Indiana vs Illinois", &events, "college-football", today);
        assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("big-ten"));
    }
}

#[test]
fn the_longer_names_reach_their_own_game() {
    let today = reference_day();
    let hoosiers = college_game(
        "big-ten",
        college_team("Indiana Hoosiers", "Indiana", "IU"),
        college_team("Illinois Fighting Illini", "Illinois", "ILL"),
        today,
    );
    let sycamores = college_game(
        "mvfc",
        college_team("Indiana State Sycamores", "Indiana St", "INST"),
        college_team("Illinois State Redbirds", "Illinois St", "ILST"),
        today,
    );
    let outcome = run_simple("Indiana State vs Illinois State", &[hoosiers, sycamores], "college-football", today);
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("mvfc"));
}

#[test]
fn a_lone_candidate_is_never_rejected() {
    let today = reference_day();
    let sycamores = college_game(
        "mvfc",
        college_team("Indiana State Sycamores", "Indiana St", "INST"),
        college_team("Illinois State Redbirds", "Illinois St", "ILST"),
        today,
    );
    let outcome = run_simple("Indiana vs Illinois", &[sycamores], "college-football", today);
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("mvfc"));
}

#[test]
fn exact_sides_counts_either_orientation() {
    let today = reference_day();
    let game = college_game(
        "big-ten",
        college_team("Indiana Hoosiers", "Indiana", "IU"),
        college_team("Illinois Fighting Illini", "Illinois", "ILL"),
        today,
    );
    let state = college_game(
        "mvfc",
        college_team("Indiana State Sycamores", "Indiana St", "INST"),
        college_team("Illinois State Redbirds", "Illinois St", "ILST"),
        today,
    );
    assert_eq!(exact_sides(Some("indiana"), Some("illinois"), &game), 2);
    assert_eq!(exact_sides(Some("illinois"), Some("indiana"), &game), 2);
    assert_eq!(exact_sides(Some("indiana"), Some("illinois"), &state), 0);
    assert_eq!(exact_sides(Some("indiana"), Some("purdue"), &game), 1);
}

// -----------------------------------------------------------------------------
// Date and clock gates
// -----------------------------------------------------------------------------

const LONDON: Tz = chrono_tz::Europe::London;

fn rays_phillies(start_unix: i64, id: &str) -> Event {
    event(
        id,
        team("Philadelphia Phillies", "Phillies", "PHI", "mlb", "baseball"),
        team("Tampa Bay Rays", "Rays", "TB", "mlb", "baseball"),
        start_unix,
        "mlb",
        "baseball",
    )
}

fn stamped(stream_date: NaiveDate, hour: u32, minute: u32) -> String {
    format!("MLB 06 : Rays x Phillies start:{stream_date} {hour:02}:{minute:02}:00 stop:{stream_date} 23:59:00")
}

#[test]
fn the_stated_clock_keeps_a_stream_on_its_own_game() {
    let today = reference_day();
    let now = utc(today, 18);
    let tonight = rays_phillies(now, "tonight");
    let last_night = rays_phillies(now - 20 * 3600, "last-night");
    let stream = stamped(today, 19, 0); // 18:00 UTC is 19:00 London
    let outcome =
        run(&stream, &[last_night.clone(), tonight.clone()], "mlb", today, chrono_tz::UTC, Some(LONDON), None).0;
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("tonight"));

    let outcome = run(&stream, std::slice::from_ref(&last_night), "mlb", today, chrono_tz::UTC, Some(LONDON), None).0;
    assert_eq!(outcome.category, ResultCategory::Failed);
    assert_eq!(outcome.failed_reason, Some(FailedReason::DateMismatch));

    let delayed = rays_phillies(now + 5 * 3600, "delayed");
    let outcome = run(&stream, &[delayed], "mlb", today, chrono_tz::UTC, Some(LONDON), None).0;
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("delayed"));

    // A name that states its clock in a zone we know is evidence even when the
    // source names no timezone: the finished game of the series cannot be it.
    let zoned = "MLB 06 : Rays x Phillies 2026-09-27 07:00 PM ET";
    let outcome = matched_through_matcher(zoned, &last_night, today, None);
    assert_eq!(outcome.category, ResultCategory::Failed, "{:?}", outcome.event);
    assert_eq!(outcome.failed_reason, Some(FailedReason::DateMismatch));

    // A name that names no zone still fails open on its clock.
    let outcome = matched_through_matcher(&stream, &last_night, today, None);
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("last-night"));
}

#[test]
fn the_stated_clock_matches_any_day_of_a_multi_day_event() {
    let today = reference_day();
    let mut game = rays_phillies(utc(today, 18) - 24 * 3600, "series");
    let stream = stamped(today, 19, 0); // 18:00 UTC is 19:00 London
    let find = |game: &Event| {
        let outcome = run(&stream, std::slice::from_ref(game), "mlb", today, chrono_tz::UTC, Some(LONDON), None).0;
        outcome.event.map(|event| event.id)
    };
    assert_eq!(find(&game), None, "a one-day event a day away is another game");

    game.sessions = (0..5)
        .map(|day| crate::model::RacingSession {
            code: format!("day{}", day + 1),
            start_unix: game.start_unix + day * 24 * 3600,
            ..Default::default()
        })
        .collect();
    assert_eq!(find(&game).as_deref(), Some("series"));
}

#[test]
fn a_tour_title_before_the_matchup_is_not_the_first_team() {
    let first_day = day(2026, 12, 26);
    let side = |name: &str, code: &str| team(name, name, code, "cricket-test", "cricket");
    let test = |id: &str, home, away, start| event(id, home, away, start, "cricket-test", "cricket");
    let mut boxing_day = test("sa-eng", side("South Africa", "SA"), side("England", "ENG"), unix(first_day, 8, 0));
    boxing_day.sessions = (0..5)
        .map(|index| crate::model::RacingSession {
            code: format!("day{}", index + 1),
            start_unix: boxing_day.start_unix + index * 86_400,
            ..Default::default()
        })
        .collect();
    let melbourne = test("aus-nz", side("Australia", "AUS"), side("New Zealand", "NZ"), unix(day(2026, 12, 25), 23, 0));
    let events = [melbourne, boxing_day];
    let by_id = events.iter().map(|event| (event.id.clone(), event.clone())).collect();
    let index = crate::pipeline::team_index(&by_id, &["cricket-test".to_string(), "eng.1".to_string()]);
    let find = |stream: &str| {
        let today = day(2026, 12, 27);
        let outcome = run(stream, &events, "cricket-test", today, chrono_tz::UTC, None, Some(&index)).0;
        outcome.event.map(|event| event.id).unwrap_or_default()
    };
    // The channel label names another sport than the match.
    assert_eq!(
        find("Live | New Zealand tour of Australia 2026-27 - 3rd Test - Australia vs New Zealand | all | US: SOCCER PPV 28"),
        "aus-nz"
    );
    assert_eq!(
        find("England tour of South Africa 2026-27 - 2nd Test - South Africa vs England | all | 27-12-2026 | 08:30 (GMT)"),
        "sa-eng"
    );
}

#[test]
fn a_format_in_the_channel_label_is_not_the_format_of_the_tour() {
    let hint = |stream: &str| classified(stream, day(2026, 12, 27)).sport_hint;
    let cricket_or_rugby = Some(Hint::Many(vec!["cricket".to_string(), "rugby".to_string()]));
    assert_eq!(
        hint("England tour of Australia 2027 - 1st Test - Australia vs England | T20 CHANNEL 4"),
        cricket_or_rugby
    );
    assert_eq!(hint("England tour of Australia | 1st Test - Australia vs England | T20 CHANNEL 4"), cricket_or_rugby);
    assert_eq!(
        hint("Zimbabwe tour of India | 1st ODI - India vs Zimbabwe | US: SOCCER PPV 28"),
        Some(Hint::One("cricket".to_string()))
    );
    assert_eq!(
        hint("Sri Lanka tour of India 2026 - 3rd T20I - India vs Sri Lanka | US: SOCCER PPV 28"),
        Some(Hint::One("cricket".to_string()))
    );
}

#[test]
fn the_stated_zone_wins_over_the_configured_zone() {
    let today = reference_day();
    // The name states 19:00 in New York, so the game starts at 23:00 UTC. Read
    // in the configured zone (Auckland, +12) the same clock would sit 16 hours
    // from the event, beyond the stated-time gate.
    let game = rays_phillies(ny_unix("2026-09-27T19:00"), "tonight");
    let stream = "MLB 06 : Rays x Phillies 2026-09-27 07:00 PM ET";
    let outcome = matched_through_matcher(stream, &game, today, Some(chrono_tz::Pacific::Auckland));
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("tonight"));
}

/// Runs one stream through the batch matcher, which derives the stream's
/// timezone from the source setting or the name.
fn matched_through_matcher(stream: &str, game: &Event, target: NaiveDate, stream_tz: Option<Tz>) -> MatchOutcome {
    let config = MatcherConfig {
        group_id: 1,
        generation: 1,
        search_leagues: vec!["mlb".to_string()],
        user_tz: chrono_tz::UTC,
        stream_tz,
        learn_from_events: false,
        ..MatcherConfig::default()
    };
    let mut events: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    events.insert("mlb".to_string(), vec![game.clone()]);
    let mut matcher =
        StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), events, StreamMatchCache::new());
    matcher.match_stream(1, stream, target).remove(0)
}

#[test]
fn a_stream_without_a_clock_is_unaffected_by_the_time_gate() {
    let today = reference_day();
    let last_night = rays_phillies(utc(today, 18) - 20 * 3600, "last-night");
    let outcome = run("MLB 06 : Rays x Phillies", &[last_night], "mlb", today, chrono_tz::UTC, Some(LONDON), None).0;
    assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("last-night"));
}

fn ny_unix(text: &str) -> i64 {
    let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M").expect("a test timestamp");
    chrono_tz::America::New_York.from_local_datetime(&naive).earliest().expect("a valid local time").timestamp()
}

fn ny_event(id: &str, away: crate::model::Team, home: crate::model::Team, start: &str) -> Event {
    let league = home.league.clone();
    let sport = home.sport.clone();
    event(id, home, away, ny_unix(start), &league, &sport)
}

#[test]
fn a_dateless_stream_stays_on_the_game_its_clock_names() {
    let nhl = |name: &str, short: &str, abbreviation: &str| team(name, short, abbreviation, "nhl", "hockey");
    let lightning = nhl("Tampa Bay Lightning", "Lightning", "TB");
    let sabres = nhl("Buffalo Sabres", "Sabres", "BUF");
    let claimed = ny_event("tb-buf-1111", lightning.clone(), sabres.clone(), "2026-11-11T19:00");
    let other = ny_event("buf-tb-1122", sabres, lightning, "2026-11-22T17:00");
    let target = day(2026, 11, 20);
    let stream = "Tampa Bay Lightning at Buffalo Sabres | 7:00 PM ET";
    let classified = classified(stream, target);
    assert!(classified.normalized.extracted_time.is_some());
    assert!(classified.normalized.extracted_date.is_none(), "{:?}", classified.normalized.extracted_date);
    for events in [vec![claimed.clone(), other.clone()], vec![other.clone(), claimed.clone()]] {
        let outcome = run(stream, &events, "nhl", target, chrono_tz::America::New_York, None, None).0;
        assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("tb-buf-1111"));
    }
}

#[test]
fn a_clock_in_another_zone_leaves_the_day_to_decide() {
    let nba = |name: &str, short: &str, abbreviation: &str| team(name, short, abbreviation, "nba", "basketball");
    let magic = nba("Orlando Magic", "Magic", "ORL");
    let celtics = nba("Boston Celtics", "Celtics", "BOS");
    let past = ny_event("bos-orl-1101", celtics.clone(), magic.clone(), "2026-11-01T15:30");
    let upcoming = ny_event("orl-bos-1116", magic.clone(), celtics.clone(), "2026-11-16T19:00");
    let target = day(2026, 11, 17);
    let stream = "GB|SkySports+ 1: Orlando Magic @ Boston Celtics | 17/11 00:15";
    for events in [vec![past.clone(), upcoming.clone()], vec![upcoming.clone(), past.clone()]] {
        let outcome = run(stream, &events, "nba", target, chrono_tz::America::New_York, None, None).0;
        assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("orl-bos-1116"));
    }

    // The day decides, and the venue orientation keeps the stream on the
    // reversed fixture it names.
    let past = ny_event("orl-bos-1116", magic.clone(), celtics.clone(), "2026-11-16T19:00");
    let upcoming = ny_event("bos-orl-1118", celtics, magic, "2026-11-18T19:30");
    let target = day(2026, 11, 17);
    for events in [vec![past.clone(), upcoming.clone()], vec![upcoming.clone(), past.clone()]] {
        let outcome = run(stream, &events, "nba", target, chrono_tz::America::New_York, None, None).0;
        assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("orl-bos-1116"));
    }
}

#[test]
fn a_vs_order_is_not_a_venue_statement() {
    let nba = |name: &str, short: &str, abbreviation: &str| team(name, short, abbreviation, "nba", "basketball");
    let magic = nba("Orlando Magic", "Magic", "ORL");
    let celtics = nba("Boston Celtics", "Celtics", "BOS");
    let past = ny_event("bos-orl-1101", celtics.clone(), magic.clone(), "2026-11-01T15:30");
    let upcoming = ny_event("orl-bos-1116", magic, celtics, "2026-11-16T19:00");
    let target = day(2026, 11, 16);
    let stream = "Next: Boston Celtics Vs Orlando Magic : English: NBA: 16-11-2026: 23:40 (GMT):  : MENA: AR [PPV EVENTS] 22 [1080p]";
    for events in [vec![past.clone(), upcoming.clone()], vec![upcoming.clone(), past.clone()]] {
        let outcome = run(stream, &events, "nba", target, chrono_tz::America::New_York, None, None).0;
        assert_eq!(outcome.event.as_ref().map(|event| event.id.as_str()), Some("orl-bos-1116"));
    }
}

// -----------------------------------------------------------------------------
// Side refinement and pipe metadata
// -----------------------------------------------------------------------------

#[test]
fn a_hyphen_tail_after_a_one_word_team_is_stripped() {
    let today = reference_day();
    let index = identity_index();
    let wisconsin = team("Wisconsin Badgers", "Wisconsin", "WIS", "college-football", "football");
    let iowa = team("Iowa Hawkeyes", "Iowa", "IOWA", "college-football", "football");
    let game = event("b1g-1", wisconsin, iowa, utc(today, 16), "college-football", "football");
    let (outcome, _, team2) = run(
        "B1G+: Iowa at Wisconsin - Big Ten Network",
        &[game],
        "college-football",
        today,
        chrono_tz::UTC,
        None,
        Some(&index),
    );
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
    assert_eq!(team2.as_deref(), Some("Wisconsin"));
}

#[test]
fn a_competition_label_before_the_team_is_stripped() {
    let today = day(2026, 9, 12);
    let index = identity_index();
    let indiana = team("Indiana Hoosiers", "Indiana", "IU", "college-football", "football");
    let howard = team("Howard Bison", "Howard", "HOW", "college-football", "football");
    let game = event("b1g-2", indiana, howard, utc(today, 16), "college-football", "football");
    let (outcome, team1, team2) = run(
        "NCAAF 02: B1G Football - Howard at Indiana (Big Ten Network) @ 12 Sep 12:00 PM ET",
        &[game],
        "college-football",
        today,
        chrono_tz::UTC,
        None,
        Some(&index),
    );
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
    assert_eq!(team1.as_deref(), Some("Howard"));
    assert_eq!(team2.as_deref(), Some("Indiana"));
}

#[test]
fn pipe_metadata_is_trimmed_from_a_side() {
    assert_eq!(leading_pipe_segment("WAGNER | 8.29 | NEC FRONT ROW"), "WAGNER");
    assert_eq!(leading_pipe_segment("A | Real Madrid"), "A | Real Madrid");
    assert_eq!(leading_pipe_segment("Sacramento Kings | Golden 1 Center"), "Sacramento Kings");

    let today = reference_day();
    let wagner = team("Wagner Seahawks", "Wagner", "", "college-football", "football");
    let robert_morris = team("Robert Morris Colonials", "Robert Morris", "", "college-football", "football");
    let game = event("nec-1", wagner, robert_morris, utc(today, 16), "college-football", "football");
    let stream = "NCAAF 002: ROBERT MORRIS AT WAGNER | 8.29 12:00PM | NEC FRONT ROW";
    let outcome = run_simple(stream, &[game], "college-football", today);
    assert_eq!(outcome.category, ResultCategory::Matched, "{:?}", outcome.detail);
}

#[test]
fn the_untimed_pipe_tail_scores_below_the_floor() {
    let settings = TeamMatchSettings::default();
    let matcher = TeamMatcher::new(&settings, None, &[], DetectionKeywords::builtin());
    let game = event(
        "nec-2",
        team("Wagner Seahawks", "Wagner", "", "college-football", "football"),
        team("Robert Morris Colonials", "Robert Morris", "", "college-football", "football"),
        1_790_000_000,
        "college-football",
        "football",
    );
    assert!(matcher
        .score_teams_against_event(Some("robert morris"), Some("wagner"), &game, (BTreeSet::new(), BTreeSet::new()))
        .is_some());
    assert!(matcher
        .score_teams_against_event(
            Some("robert morris"),
            Some("wagner | 8.29 | nec front row"),
            &game,
            (BTreeSet::new(), BTreeSet::new()),
        )
        .is_none());
}

// -----------------------------------------------------------------------------
// Team-only streams
// -----------------------------------------------------------------------------

#[test]
fn a_team_only_stream_records_which_side_the_brand_is() {
    let target = day(2026, 3, 1);
    let brewers = team("Milwaukee Brewers", "Milwaukee", "MIL", "mlb", "baseball");
    let cubs = team("Chicago Cubs", "Chicago", "CHC", "mlb", "baseball");
    let settings = TeamMatchSettings::default();
    let matcher = TeamMatcher::new(&settings, None, &[], DetectionKeywords::builtin());
    for (id, home_team, expected) in [("home", brewers.clone(), "home"), ("away", brewers.clone(), "away")] {
        let game = if id == "home" {
            event("401", home_team, cubs.clone(), unix(target, 20, 0), "mlb", "baseball")
        } else {
            event("401", cubs.clone(), home_team, unix(target, 20, 0), "mlb", "baseball")
        };
        let classified = classified("MLB | Milwaukee Brewers", target);
        assert_eq!(classified.category, StreamCategory::TeamOnly);
        let candidates = vec![Candidate { league: "mlb", event: &game }];
        let mut ctx = TeamMatchContext {
            stream_name: "MLB | Milwaukee Brewers".to_string(),
            stream_id: 1,
            target_date: target,
            classified: &classified,
            team1: classified.team1.clone(),
            team2: classified.team2.clone(),
            user_tz: chrono_tz::UTC,
            stream_tz: None,
            anchor_unix: None,
        };
        let outcomes = matcher.match_team_only(&mut ctx, &["mlb".to_string()], &candidates);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].is_matched());
        assert_eq!(outcomes[0].matched_side.as_deref(), Some(expected));
    }
}

// -----------------------------------------------------------------------------
// Name matching helper
// -----------------------------------------------------------------------------

#[test]
fn event_name_matching_accepts_reordered_sides() {
    let (score, matched) = match_event_name("Seattle U vs Portland", "Portland Pilots vs Seattle Redhawks", 75.0);
    assert!(matched, "{score}");
    assert!(score >= 75.0);
    let (score, matched) = match_event_name("Arsenal", "Portland Pilots vs Seattle Redhawks", 75.0);
    assert!(!matched);
    assert!(score < 75.0);

    let settings = TeamMatchSettings::default();
    let matcher = TeamMatcher::new(&settings, None, &[], DetectionKeywords::builtin());
    let (score, matched) = matcher.match_event_name("Seattle U vs Portland", "Portland Pilots vs Seattle Redhawks");
    assert!(matched, "{score}");
    assert_eq!(settings.accept_with_date_threshold, 75.0);
}

#[test]
fn the_shared_team_rows_are_the_corpus_shape() {
    assert!(CACHED_TEAMS.len() >= 20);
    let rows: Vec<TeamRow> = CACHED_TEAMS
        .iter()
        .map(|(name, short, abbreviation, league, sport)| {
            TeamRow::new(name, Some(short), Some(abbreviation), league, sport)
        })
        .collect();
    assert!(!rows.is_empty());
}

#[test]
fn feed_marks_on_a_side_do_not_break_event_matching() {
    let today = reference_day();
    let thunder = team("Oklahoma City Thunder", "Thunder", "OKC", "nba", "basketball");
    let rockets = team("Houston Rockets", "Rockets", "HOU", "nba", "basketball");
    let game = event("nba-feed", thunder, rockets, utc(today, 19), "nba", "basketball");
    for stream in [
        "Rockets vs Thunder Thunder Feed",
        "Rockets vs Thunder [HOU]",
        "Rockets vs Thunder - Houston Rockets",
        "Houston Rockets Feed - Rockets vs Thunder",
    ] {
        let outcome = run_simple(stream, std::slice::from_ref(&game), "nba", today);
        assert_eq!(outcome.category, ResultCategory::Matched, "{stream}: {:?}", outcome.detail);
    }
}
