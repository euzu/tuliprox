//! Outcome-type tests: reason names, display text, match-rate accounting and
//! the run summary.

use crate::matching::result::{FailedReason, MatchMethod, MatchOutcome, ResultAggregator, ResultCategory};

fn sample_event() -> crate::model::Event {
    serde_json::from_str(
        r#"{
            "id": "1",
            "league": "nfl",
            "sport": "football",
            "name": "Bills at Chiefs",
            "start_unix": 1790000000,
            "home": {"id": "h", "provider": "espn", "name": "Kansas City Chiefs", "league": "nfl"},
            "away": {"id": "a", "provider": "espn", "name": "Buffalo Bills", "league": "nfl"},
            "status": {"state": "scheduled"}
        }"#,
    )
    .expect("a minimal event deserializes")
}

#[test]
fn filtered_outcomes_never_count_against_the_match_rate() {
    let outcome =
        MatchOutcome::filtered(crate::matching::result::FilteredReason::NotEvent).with_stream_name("ESPN+ 45");
    assert_eq!(outcome.category, ResultCategory::Filtered);
    assert!(outcome.is_filtered());
    assert!(!outcome.is_failed());
    assert_eq!(outcome.reason_value(), Some("not_event"));
    assert_eq!(outcome.display_text(), "Not an event stream");
    assert!(!outcome.should_record_as_failure());
    assert!(!outcome.affects_match_rate());
}

#[test]
fn failed_outcomes_carry_their_detail_and_display() {
    let outcome = MatchOutcome::failed(FailedReason::DateMismatch).with_detail("stream 2026-09-12, event 2026-09-13");
    assert!(outcome.is_failed());
    assert!(outcome.should_record_as_failure());
    assert!(outcome.affects_match_rate());
    assert_eq!(outcome.reason_value(), Some("date_mismatch"));
    assert_eq!(outcome.display_text(), "Stream date doesn't match event");
    assert_eq!(outcome.detail.as_deref(), Some("stream 2026-09-12, event 2026-09-13"));
}

#[test]
fn every_failure_reason_has_a_stable_name() {
    let reasons = [
        (FailedReason::TeamsNotParsed, "teams_not_parsed"),
        (FailedReason::Team1NotFound, "team1_not_found"),
        (FailedReason::Team2NotFound, "team2_not_found"),
        (FailedReason::BothTeamsNotFound, "both_teams_not_found"),
        (FailedReason::NoCommonLeague, "no_common_league"),
        (FailedReason::FixtureNotInLeague, "fixture_not_in_league"),
        (FailedReason::FixtureLeagueNotSubscribed, "fixture_league_not_subscribed"),
        (FailedReason::NoLeagueDetected, "no_league_detected"),
        (FailedReason::AmbiguousLeague, "ambiguous_league"),
        (FailedReason::NoEventFound, "no_event_found"),
        (FailedReason::CandidatesGated, "candidates_gated"),
        (FailedReason::EventBeyondWindow, "event_beyond_window"),
        (FailedReason::NoEventCardMatch, "no_event_card_match"),
        (FailedReason::NoRacingMatch, "no_racing_match"),
        (FailedReason::NoTennisMatch, "no_tennis_match"),
        (FailedReason::TennisTournamentMismatch, "tennis_tournament_mismatch"),
        (FailedReason::TennisMatchupUnknown, "tennis_matchup_unknown"),
        (FailedReason::NoEpgProgramMatch, "no_epg_program_match"),
        (FailedReason::NoEpgChannel, "no_epg_channel"),
        (FailedReason::EpgUnavailable, "epg_unavailable"),
        (FailedReason::DateMismatch, "date_mismatch"),
    ];
    for (reason, name) in reasons {
        assert_eq!(reason.as_str(), name);
        assert_eq!(MatchOutcome::failed(reason).reason_value(), Some(name));
    }
}

#[test]
fn a_matched_outcome_defaults_to_the_events_league() {
    let outcome = MatchOutcome::matched(MatchMethod::Fuzzy, sample_event()).with_confidence(0.87);
    assert!(outcome.is_matched());
    assert_eq!(outcome.detected_league.as_deref(), Some("nfl"));
    assert_eq!(outcome.display_text(), "Fuzzy match (87%)");
    assert_eq!(outcome.match_method, Some(MatchMethod::Fuzzy));
}

#[test]
fn an_excluded_outcome_keeps_the_match_information() {
    let matched = MatchOutcome::matched(MatchMethod::Alias, sample_event()).with_stream_name("NFL: Bills at Chiefs");
    let excluded = MatchOutcome::excluded(crate::matching::result::ExcludedReason::EventFinal, &matched);
    assert!(excluded.is_excluded());
    assert!(excluded.affects_match_rate());
    assert_eq!(excluded.match_method, Some(MatchMethod::Alias));
    assert_eq!(excluded.detected_league.as_deref(), Some("nfl"));
    assert_eq!(excluded.stream_name.as_deref(), Some("NFL: Bills at Chiefs"));
    assert_eq!(excluded.display_text(), "Event is final (matched via Alias match)");
}

#[test]
fn the_aggregator_counts_categories_and_methods() {
    let mut aggregator = ResultAggregator::default();
    aggregator.add(&MatchOutcome::filtered(crate::matching::result::FilteredReason::NotEvent));
    aggregator.add(&MatchOutcome::failed(FailedReason::NoEventFound));
    aggregator.add(&MatchOutcome::failed(FailedReason::NoEventFound));
    aggregator.add(&MatchOutcome::matched(MatchMethod::Pattern, sample_event()));
    let matched = MatchOutcome::matched(MatchMethod::Fuzzy, sample_event());
    aggregator.add(&MatchOutcome::excluded(crate::matching::result::ExcludedReason::EventPast, &matched));

    assert_eq!(aggregator.total(), 5);
    assert_eq!(aggregator.matched, 1);
    assert_eq!(aggregator.excluded, 1);
    assert_eq!(aggregator.failed, 2);
    assert_eq!(aggregator.filtered, 1);
    assert_eq!(aggregator.eligible, 4);
    assert!((aggregator.match_rate() - 0.25).abs() < f64::EPSILON);
    let summary = aggregator.summary();
    assert!(summary.contains("1 matched, 1 excluded, 2 failed, 1 filtered"));
    assert!(summary.contains("Failed: no_event_found:2"));
}
