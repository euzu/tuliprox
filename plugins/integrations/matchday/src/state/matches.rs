//! The last match result of every scanned stream.
//!
//! `playlist.loaded` writes one report per input; the match report rpc and the
//! reconcile step read it. A matched stream carries the event id, the matched
//! segment and feed, and the exception keyword it hit; an unmatched one carries
//! the reason it failed.
//!
//! The hook merges each batch into the stored report and marks the examined
//! rows with the batch's pass. Rows of streams the running pass did not examine
//! survive until that pass completes; a complete pass prunes the rest.

use super::{chunk, key_part};
use crate::lifecycle::identity::FeedSide;
use serde::{Deserialize, Serialize};

/// How a stream ended up after matching.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchCategory {
    #[default]
    Matched,
    Failed,
    Filtered,
    Excluded,
}

impl MatchCategory {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            MatchCategory::Matched => "matched",
            MatchCategory::Failed => "failed",
            MatchCategory::Filtered => "filtered",
            MatchCategory::Excluded => "excluded",
        }
    }
}

/// One stream's match result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamMatch {
    pub stream_key: String,
    pub stream_name: String,
    pub group: String,
    pub provider_stream_id: String,
    pub input: String,
    pub category: MatchCategory,
    /// The matched event, when one was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub league: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_method: Option<String>,
    /// The card/racing segment the stream names (`prelims`, `sprint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment: Option<String>,
    /// The feed side the stream name carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_side: Option<FeedSide>,
    /// The exception keyword that matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    /// The failure or exclusion reason, stored by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A free-text detail for triage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub confidence: f64,
    /// The id of the `playlist.loaded` pass that last examined the stream. A
    /// row whose id is not the running pass is pruned when that pass completes.
    #[serde(default)]
    pub last_pass: u64,
}

impl StreamMatch {
    /// Whether the record names an event that may become a channel.
    #[must_use]
    pub fn is_matched(&self) -> bool { self.category == MatchCategory::Matched && self.event_id.is_some() }
}

/// Per-category counts of a report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchCounts {
    pub total: usize,
    pub matched: usize,
    pub failed: usize,
    pub filtered: usize,
    pub excluded: usize,
}

/// One input's match results.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MatchReport {
    pub input: String,
    /// Host clock at the run that wrote the report.
    pub generated_at: i64,
    pub streams: Vec<StreamMatch>,
}

impl MatchReport {
    /// Counts per category.
    #[must_use]
    pub fn counts(&self) -> MatchCounts {
        let mut counts = MatchCounts { total: self.streams.len(), ..MatchCounts::default() };
        for stream in &self.streams {
            match stream.category {
                MatchCategory::Matched => counts.matched += 1,
                MatchCategory::Failed => counts.failed += 1,
                MatchCategory::Filtered => counts.filtered += 1,
                MatchCategory::Excluded => counts.excluded += 1,
            }
        }
        counts
    }
}

/// The KV key of an input's match report.
#[must_use]
pub fn key(input: &str) -> String { format!("match:{}", key_part(input)) }

/// Stores `report`, replacing an earlier one.
pub fn store(report: &MatchReport) -> Result<(), String> {
    chunk::store(&key(&report.input), report)?;
    super::registry::touch(&key(&report.input), &report.input)
}

/// The stored report of `input`.
pub fn load(input: &str) -> Result<Option<MatchReport>, String> { chunk::load(&key(input)) }

/// Removes the stored report of `input`.
pub fn delete(input: &str) -> Result<(), String> {
    chunk::delete(&key(input))?;
    super::registry::forget(&key(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    fn record(key: &str, category: MatchCategory) -> StreamMatch {
        StreamMatch {
            stream_key: key.to_string(),
            stream_name: format!("stream {key}"),
            input: "Provider A".to_string(),
            category,
            event_id: (category == MatchCategory::Matched).then(|| "evt-1".to_string()),
            reason: (category == MatchCategory::Failed).then(|| "no_event_found".to_string()),
            ..StreamMatch::default()
        }
    }

    #[test]
    fn a_report_round_trips_and_counts() {
        mock::reset();
        mock::set_now(1_000);
        let report = MatchReport {
            input: "Provider A".to_string(),
            generated_at: 1_000,
            streams: vec![
                record("1", MatchCategory::Matched),
                record("2", MatchCategory::Failed),
                record("3", MatchCategory::Filtered),
                record("4", MatchCategory::Excluded),
            ],
        };
        store(&report).expect("the mock store accepts it");
        assert_eq!(load("Provider A").expect("the report reads"), Some(report.clone()));
        assert_eq!(report.counts(), MatchCounts { total: 4, matched: 1, failed: 1, filtered: 1, excluded: 1 });
        assert!(report.streams[0].is_matched());
        assert!(!report.streams[1].is_matched());
    }
}
