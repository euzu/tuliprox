//! The playlist update after a background `playlist.loaded` pass.
//!
//! The host runs `playlist.loaded` in the background, so the update that loaded
//! the streams has already built its event channels from the previous match
//! results. When a completed pass changes which stream feeds which event, the
//! plugin queues one more update that builds from the stored playlists: no
//! provider is asked again, whatever the input's `cache_duration`. That update
//! loads the same streams, its pass finds the same matches, and nothing more is
//! queued.

use crate::{
    plugin::Settings,
    state::{
        fingerprint,
        matches::{MatchCategory, MatchReport},
    },
};
use sha2::{Digest, Sha256};
use tuliprox_plugin_sdk::{jobs, prelude::*};

fn key(input: &str) -> String { format!("follow-up:{input}") }

/// A digest of what the reconciler reads from a report: which stream feeds
/// which event, and as which feed. Unmatched rows and confidences do not count.
#[must_use]
pub fn match_signature(report: &MatchReport) -> String {
    let mut rows: Vec<String> = report
        .streams
        .iter()
        .filter(|stream| stream.category == MatchCategory::Matched)
        .map(|stream| {
            format!(
                "{}|{}|{:?}|{}",
                stream.stream_key,
                stream.event_id.as_deref().unwrap_or_default(),
                stream.feed_side,
                stream.segment.as_deref().unwrap_or_default()
            )
        })
        .collect();
    rows.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update(rows.join("\n").as_bytes());
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Queues the stored-playlist update when a completed pass of `input` changed
/// its matches. Returns the job id when one was queued.
///
/// A full queue keeps the old signature, so the next pass asks again. Any other
/// refusal is logged once and the new signature is kept: asking again would be
/// refused the same way.
pub fn after_pass(settings: &Settings, input: &str, report: &MatchReport) -> Result<Option<String>, String> {
    if !settings.auto_update() {
        return Ok(None);
    }
    let signature = match_signature(report);
    let key = key(input);
    if fingerprint::load_at(&key)?.as_deref() == Some(signature.as_str()) {
        return Ok(None);
    }
    match jobs::queue_stored_playlist_update::<&str>(&[]) {
        Ok(id) => {
            fingerprint::store_at(&key, &signature)?;
            info!("`{input}`: the stream matches changed; playlist update `{id}` from the stored playlists queued");
            Ok(Some(id))
        }
        Err(err) if err == "queue-full" || err == "source-limit" => {
            debug!("`{input}`: playlist update not queued ({err}); the next pass asks again");
            Ok(None)
        }
        Err(err) => {
            warn!("`{input}`: could not queue a playlist update for the changed matches: {err}");
            fingerprint::store_at(&key, &signature)?;
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::matches::StreamMatch;
    use tuliprox_plugin_sdk::mock;

    fn report(rows: &[(&str, Option<&str>, MatchCategory)]) -> MatchReport {
        MatchReport {
            input: "provider".to_string(),
            generated_at: 0,
            streams: rows
                .iter()
                .map(|(key, event, category)| StreamMatch {
                    stream_key: (*key).to_string(),
                    event_id: event.map(str::to_string),
                    category: *category,
                    ..StreamMatch::default()
                })
                .collect(),
        }
    }

    fn settings(auto_update: bool) -> Settings {
        Settings::parse(&format!(r#"{{"leagues":["nfl"],"auto_update":{auto_update}}}"#)).expect("the settings parse")
    }

    #[test]
    fn the_signature_follows_the_matches_only() {
        let base = report(&[("a", Some("e1"), MatchCategory::Matched), ("b", None, MatchCategory::Failed)]);
        let reordered = report(&[("b", None, MatchCategory::Failed), ("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(match_signature(&base), match_signature(&reordered), "row order does not count");
        let failed_changed = report(&[("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(match_signature(&base), match_signature(&failed_changed), "unmatched rows do not count");
        let moved = report(&[("a", Some("e2"), MatchCategory::Matched)]);
        assert_ne!(match_signature(&base), match_signature(&moved), "another event does");
    }

    #[test]
    fn changed_matches_queue_one_stored_update_and_the_same_matches_none() {
        mock::reset();
        let settings = settings(true);
        let first = report(&[("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(after_pass(&settings, "provider", &first), Ok(Some("mock-job-1".to_string())));
        assert_eq!(after_pass(&settings, "provider", &first), Ok(None), "the follow-up update finds the same matches");
        let changed = report(&[("a", Some("e2"), MatchCategory::Matched)]);
        assert_eq!(after_pass(&settings, "provider", &changed), Ok(Some("mock-job-2".to_string())));
        let requests = mock::job_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.args.contains(r#""stored_inputs":true"#)));
    }

    #[test]
    fn a_full_queue_asks_again_and_auto_update_off_never_asks() {
        mock::reset();
        let first = report(&[("a", Some("e1"), MatchCategory::Matched)]);
        mock::set_enqueue_result(jobs::PLAYLIST_UPDATE, Err("queue-full"));
        assert_eq!(after_pass(&settings(true), "provider", &first), Ok(None));
        mock::set_enqueue_result(jobs::PLAYLIST_UPDATE, Ok("job-7"));
        assert_eq!(after_pass(&settings(true), "provider", &first), Ok(Some("job-7".to_string())));

        mock::reset();
        assert_eq!(after_pass(&settings(false), "provider", &first), Ok(None));
        assert!(mock::job_requests().is_empty());
    }
}
