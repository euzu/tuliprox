//! End-to-end measurement of the team matcher over the copied corpus.
//!
//! The corpus holds real team rows and labelled two-team pairs: `supported`
//! means both sides play in the labelled league, `rejected` means they are a
//! same-city cross-league pair that must not bind. Each case is offered to the
//! matcher as one event in the labelled league, with the two sides as the
//! stream name.
//!
//! The measurement is asymmetric on purpose. A false veto — refusing a real
//! fixture — costs a channel that should have appeared, so it must be zero. A
//! missed veto is only a return to scoring alone, so it is floored rather than
//! required to be perfect.

use crate::{
    matching::{
        detection::DetectionKeywords,
        identity::{TeamIdentityIndex, TeamRow},
        matcher::{MatcherConfig, StreamMatchCache, StreamMatcher},
        team_matcher::UserAlias,
    },
    model::{Event, Status, StatusState, Team},
};
use chrono::NaiveDate;
use serde::Deserialize;
use std::collections::BTreeMap;

const TEAMS_JSON: &str = include_str!("../../../tests/fixtures/matching/corpus/teams.json");
const CASES_JSON: &str = include_str!("../../../tests/fixtures/matching/corpus/cases.json");

#[derive(Debug, Deserialize)]
struct Case {
    side_a: String,
    side_b: String,
    league: String,
    expect: String,
    #[serde(default)]
    tag: String,
}

fn teams() -> Vec<TeamRow> {
    let rows: Vec<Vec<Option<String>>> = serde_json::from_str(TEAMS_JSON).expect("teams.json parses");
    rows.into_iter()
        .map(|row| {
            TeamRow::new(
                row.first().and_then(Option::as_deref).unwrap_or(""),
                row.get(1).and_then(Option::as_deref),
                row.get(2).and_then(Option::as_deref),
                row.get(3).and_then(Option::as_deref).unwrap_or(""),
                row.get(4).and_then(Option::as_deref).unwrap_or(""),
            )
        })
        .collect()
}

fn model_team(rows: &[TeamRow], name: &str, league: &str) -> Team {
    let row = rows.iter().find(|row| row.name == name);
    Team {
        id: format!("t-{name}"),
        provider: "corpus".to_string(),
        name: name.to_string(),
        short_name: row.and_then(|row| row.short_name.clone()).unwrap_or_default(),
        abbreviation: row.and_then(|row| row.abbreviation.clone()).unwrap_or_default(),
        league: row.map(|row| row.league.clone()).unwrap_or_else(|| league.to_string()),
        sport: row.map(|row| row.sport.clone()).unwrap_or_default(),
        ..Team::default()
    }
}

fn case_event(rows: &[TeamRow], case: &Case, target: NaiveDate) -> Event {
    let home = model_team(rows, &case.side_a, &case.league);
    let away = model_team(rows, &case.side_b, &case.league);
    let start_unix = crate::time::day_start_unix(&chrono_tz::UTC, target).unwrap_or(0) + 19 * 3600;
    Event {
        id: format!("{}-{}-{}", case.league, case.side_a, case.side_b),
        league: case.league.clone(),
        sport: home.sport.clone(),
        name: format!("{} at {}", away.name, home.name),
        start_unix,
        home,
        away,
        status: Status { state: StatusState::Scheduled, ..Status::default() },
        ..Event::default()
    }
}

#[test]
fn the_corpus_matches_without_false_vetoes() {
    let rows = teams();
    let cases: Vec<Case> = serde_json::from_str(CASES_JSON).expect("cases.json parses");
    let index = TeamIdentityIndex::new(&rows, &[]);
    let target = NaiveDate::from_ymd_opt(2026, 9, 27).expect("a valid reference day");
    let aliases: Vec<UserAlias> = Vec::new();

    let mut supported_total = 0usize;
    let mut supported_matched = 0usize;
    let mut rejected_total = 0usize;
    let mut rejected_refused = 0usize;
    let mut false_vetoes: Vec<String> = Vec::new();
    let mut missed_vetoes: Vec<String> = Vec::new();

    for (position, case) in cases.iter().enumerate() {
        let event = case_event(&rows, case, target);
        let mut events: BTreeMap<String, Vec<Event>> = BTreeMap::new();
        events.insert(case.league.clone(), vec![event]);
        let config = MatcherConfig {
            group_id: 1,
            generation: 1,
            search_leagues: vec![case.league.clone()],
            user_tz: chrono_tz::UTC,
            learn_from_events: false,
            ..MatcherConfig::default()
        };
        let mut matcher = StreamMatcher::new(
            config,
            Some(index.clone()),
            &aliases,
            DetectionKeywords::builtin(),
            events,
            StreamMatchCache::new(),
        );
        let stream = format!("{} vs {}", case.side_a, case.side_b);
        let outcomes = matcher.match_stream(position as i64, &stream, target);
        let matched = outcomes.iter().any(|outcome| outcome.is_matched());
        match case.expect.as_str() {
            "supported" => {
                supported_total += 1;
                if matched {
                    supported_matched += 1;
                } else {
                    false_vetoes.push(format!("{} ({})", stream, case.tag));
                }
            }
            "rejected" => {
                rejected_total += 1;
                if matched {
                    missed_vetoes.push(format!("{} ({})", stream, case.tag));
                } else {
                    rejected_refused += 1;
                }
            }
            _ => {}
        }
    }

    let hits = supported_matched + rejected_refused;
    let total = supported_total + rejected_total;
    let rejection_rate = if rejected_total == 0 { 1.0 } else { rejected_refused as f64 / rejected_total as f64 };
    println!(
        "corpus: {hits}/{total} cases as labelled ({:.1}%); supported {supported_matched}/{supported_total}; rejected {rejected_refused}/{rejected_total} ({:.1}%)",
        hits as f64 / total as f64 * 100.0,
        rejection_rate * 100.0
    );
    for line in false_vetoes.iter().take(10) {
        println!("  FALSE VETO: {line}");
    }
    for line in missed_vetoes.iter().take(10) {
        println!("  MISSED VETO: {line}");
    }

    assert!(false_vetoes.is_empty(), "the fixture gate refused real fixtures: {false_vetoes:?}");
    assert!(rejection_rate >= 0.95, "crosstalk rejection fell to {:.1}%", rejection_rate * 100.0);
}

#[test]
fn every_corpus_case_has_a_shape_the_matcher_can_read() {
    let cases: Vec<Case> = serde_json::from_str(CASES_JSON).expect("cases.json parses");
    assert!(cases.len() >= 500);
    assert!(cases.iter().all(|case| !case.side_a.is_empty() && !case.side_b.is_empty() && !case.league.is_empty()));
    assert!(cases.iter().any(|case| case.expect == "supported"));
    assert!(cases.iter().any(|case| case.expect == "rejected"));
}

#[test]
fn narrowing_never_changes_a_corpus_verdict() {
    use crate::matching::{
        candidate_index::CandidateTokenIndex,
        team_matcher::{TeamMatchSettings, TeamMatcher},
    };

    let rows = teams();
    let cases: Vec<Case> = serde_json::from_str(CASES_JSON).expect("cases.json parses");
    let target = NaiveDate::from_ymd_opt(2026, 9, 27).expect("a valid reference day");
    let aliases: Vec<UserAlias> = Vec::new();

    // One pool holding every case's event, so each stream is offered the whole
    // corpus and the token index has something to narrow.
    let mut pool: BTreeMap<String, Vec<Event>> = BTreeMap::new();
    for (position, case) in cases.iter().enumerate() {
        let mut case_event = case_event(&rows, case, target);
        case_event.id = format!("{position}-{}", case_event.id);
        pool.entry(case.league.clone()).or_default().push(case_event);
    }
    let leagues: Vec<String> = pool.keys().cloned().collect();
    let identity = TeamIdentityIndex::new(&rows, &[]);
    let keywords = DetectionKeywords::builtin();
    let settings = TeamMatchSettings::default();
    let teams_matcher = TeamMatcher::new(&settings, Some(&identity), &aliases, keywords);
    let index = CandidateTokenIndex::from_events(pool.values().flatten());
    let pool_size = pool.values().map(Vec::len).sum::<usize>();

    let build = |narrow_candidates: bool| {
        let config = MatcherConfig {
            group_id: 1,
            generation: 1,
            search_leagues: leagues.clone(),
            user_tz: chrono_tz::UTC,
            learn_from_events: false,
            narrow_candidates,
            ..MatcherConfig::default()
        };
        StreamMatcher::new(config, Some(identity.clone()), &aliases, keywords, pool.clone(), StreamMatchCache::new())
    };
    let mut narrowed = build(true);
    let mut full = build(false);

    let mut narrowed_away = 0usize;
    for (position, case) in cases.iter().enumerate() {
        let stream = format!("{} vs {}", case.side_a, case.side_b);
        let tokens = teams_matcher.candidate_tokens(Some(case.side_a.as_str()), Some(case.side_b.as_str()));
        if index.positions(&tokens).is_some_and(|positions| positions.len() < pool_size) {
            narrowed_away += 1;
        }
        let narrowed_outcomes = narrowed.match_stream(position as i64, &stream, target);
        let full_outcomes = full.match_stream(position as i64, &stream, target);
        let ids = |outcomes: &[crate::matching::result::MatchOutcome]| {
            outcomes.iter().map(|outcome| outcome.event.as_ref().map(|event| event.id.clone())).collect::<Vec<_>>()
        };
        assert_eq!(ids(&narrowed_outcomes), ids(&full_outcomes), "{stream}");
        assert_eq!(narrowed_outcomes[0].category, full_outcomes[0].category, "{stream}");
    }
    assert!(narrowed_away > 0, "the corpus never exercised narrowing");
}
