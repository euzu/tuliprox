//! Unit tests for stream normalization, classification, matching and the
//! outcome types.

mod all_star;
mod classifier;
mod corpus;
mod event_card;
mod keywords;
mod matcher;
mod mma_segments;
mod normalizer;
mod racing;
mod racing_match;
mod racing_segments;
mod result;
mod support;
mod team_corpus;
mod team_matcher;
mod tennis;

use chrono::NaiveDate;

/// The reference day most tests use for dates that omit a year. A fixed day
/// keeps the year-inference tests runnable on any calendar date.
pub(crate) fn reference_day() -> NaiveDate { NaiveDate::from_ymd_opt(2026, 9, 27).expect("2026-09-27 is a valid date") }
