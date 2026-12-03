//! Integrity checks for the copied matching corpus.
//!
//! The corpus is a snapshot of team rows (provider name, short name,
//! abbreviation, league, sport) and labelled two-team cases. The fixture-gate
//! resolver reads it; these tests keep a truncated or unregenerated copy from
//! passing silently.

const TEAMS_JSON: &str = include_str!("../../../tests/fixtures/matching/corpus/teams.json");
const CASES_JSON: &str = include_str!("../../../tests/fixtures/matching/corpus/cases.json");
const SCHEDULE_TAUGHT_JSON: &str = include_str!("../../../tests/fixtures/matching/corpus/schedule_taught.json");

#[test]
fn the_team_snapshot_is_complete() {
    let teams: Vec<Vec<Option<String>>> = serde_json::from_str(TEAMS_JSON).expect("teams.json parses");
    assert!(teams.len() > 1000, "team snapshot shrank to {} rows", teams.len());
    for row in &teams {
        assert_eq!(row.len(), 5, "every team row carries 5 columns");
        assert!(row[0].as_deref().is_some_and(|name| !name.is_empty()));
        assert!(row[3].as_deref().is_some_and(|league| !league.is_empty()));
    }
}

#[test]
fn the_case_labels_cover_both_outcomes() {
    #[derive(serde::Deserialize)]
    struct Case {
        side_a: String,
        side_b: String,
        league: String,
        expect: String,
    }
    let cases: Vec<Case> = serde_json::from_str(CASES_JSON).expect("cases.json parses");
    let supported = cases.iter().filter(|case| case.expect == "supported").count();
    let rejected = cases.iter().filter(|case| case.expect == "rejected").count();
    assert!(supported >= 100, "only {supported} supported cases");
    assert!(rejected >= 100, "only {rejected} rejected cases");
    assert!(cases.iter().all(|case| !case.side_a.is_empty() && !case.side_b.is_empty() && !case.league.is_empty()));
}

#[test]
fn the_schedule_taught_snapshot_parses() {
    #[derive(serde::Deserialize)]
    struct Snapshot {
        captured: String,
        teams: Vec<Vec<Option<String>>>,
    }
    let snapshot: Snapshot = serde_json::from_str(SCHEDULE_TAUGHT_JSON).expect("schedule_taught.json parses");
    assert!(!snapshot.captured.is_empty());
    assert!(!snapshot.teams.is_empty());
}

#[test]
fn the_corpus_exists_on_disk() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/matching/corpus");
    for name in ["teams.json", "cases.json", "schedule_taught.json"] {
        assert!(root.join(name).is_file(), "{name} is missing");
    }
}
