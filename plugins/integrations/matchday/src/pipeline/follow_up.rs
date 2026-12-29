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
    matching::result::MatchMethod,
    plugin::Settings,
    state::{
        fingerprint,
        inventory::InventoryStream,
        matches::{MatchCategory, MatchReport, StreamMatch},
    },
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tuliprox_plugin_sdk::{jobs, prelude::*};

fn key(input: &str) -> String { format!("follow-up:{input}") }

/// A digest of what the reconciler reads from a report and its inventory:
/// which stream feeds which event, as which feed, and with which playback URL.
/// Unmatched rows and confidences do not count.
#[must_use]
pub fn match_signature(report: &MatchReport, inventory: &[InventoryStream]) -> String {
    let listed: HashMap<&str, &InventoryStream> =
        inventory.iter().map(|stream| (stream.stream_key.as_str(), stream)).collect();
    // The reconciler skips a row made for another name, so it does not count here.
    let holds = |row: &StreamMatch| {
        row.match_method.as_deref() == Some(MatchMethod::UserCorrected.as_str())
            || listed
                .get(row.stream_key.as_str())
                .is_none_or(|stream| !stream.excluded && stream.name == row.stream_name)
    };
    let mut rows: Vec<(&str, &str, Option<crate::lifecycle::identity::FeedSide>, &str, &str)> = report
        .streams
        .iter()
        .filter(|stream| stream.category == MatchCategory::Matched && holds(stream))
        .map(|stream| {
            (
                stream.stream_key.as_str(),
                stream.event_id.as_deref().unwrap_or_default(),
                stream.feed_side,
                stream.segment.as_deref().unwrap_or_default(),
                listed.get(stream.stream_key.as_str()).map(|stream| stream.url.as_str()).unwrap_or_default(),
            )
        })
        .collect();
    rows.sort_unstable();
    let mut hasher = Sha256::new();
    for (stream_key, event_id, feed_side, segment, url) in rows {
        for part in [stream_key.as_bytes(), event_id.as_bytes(), segment.as_bytes(), url.as_bytes()] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        let side_tag = match feed_side {
            None => 0_u8,
            Some(crate::lifecycle::identity::FeedSide::Home) => 1_u8,
            Some(crate::lifecycle::identity::FeedSide::Away) => 2_u8,
        };
        hasher.update([side_tag]);
    }
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Queues the stored-playlist update when a completed pass of `input` changed
/// its matches or matched playback URLs. Returns the job id when one was queued.
///
/// A full queue keeps the old signature, so the next pass asks again. Any other
/// refusal is logged once and the new signature is kept: asking again would be
/// refused the same way.
pub fn after_pass(
    settings: &Settings,
    input: &str,
    report: &MatchReport,
    inventory: &[InventoryStream],
) -> Result<Option<String>, String> {
    if !settings.auto_update() {
        return Ok(None);
    }
    let signature = match_signature(report, inventory);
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

    fn inventory(rows: &[(&str, &str)]) -> Vec<InventoryStream> {
        rows.iter()
            .map(|(key, url)| InventoryStream {
                stream_key: (*key).to_string(),
                url: (*url).to_string(),
                ..InventoryStream::default()
            })
            .collect()
    }

    #[test]
    fn the_signature_follows_matches_and_matched_inventory_urls_only() {
        let inv = inventory(&[("a", "http://origin/a1.ts"), ("b", "http://origin/b1.ts")]);
        let base = report(&[("a", Some("e1"), MatchCategory::Matched), ("b", None, MatchCategory::Failed)]);
        let reordered = report(&[("b", None, MatchCategory::Failed), ("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(match_signature(&base, &inv), match_signature(&reordered, &inv), "row order does not count");
        let failed_changed = report(&[("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(match_signature(&base, &inv), match_signature(&failed_changed, &inv), "unmatched rows do not count");
        let unmatched_url_rotated = inventory(&[("a", "http://origin/a1.ts"), ("b", "http://origin/b2.ts")]);
        assert_eq!(
            match_signature(&base, &inv),
            match_signature(&base, &unmatched_url_rotated),
            "unmatched stream URLs do not count"
        );
        let matched_url_rotated = inventory(&[("a", "http://origin/a2.ts"), ("b", "http://origin/b1.ts")]);
        assert_ne!(
            match_signature(&base, &inv),
            match_signature(&base, &matched_url_rotated),
            "a rotating URL on a matched stream must change the signature"
        );
        let moved = report(&[("a", Some("e2"), MatchCategory::Matched)]);
        assert_ne!(match_signature(&base, &inv), match_signature(&moved, &inv), "another event does");
    }

    #[test]
    fn changed_matches_or_urls_queue_one_stored_update_and_unchanged_ones_queue_none() {
        mock::reset();
        let settings = settings(true);
        let first_inv = inventory(&[("a", "http://origin/a1.ts"), ("b", "http://origin/b1.ts")]);
        let first = report(&[("a", Some("e1"), MatchCategory::Matched), ("b", None, MatchCategory::Failed)]);
        assert_eq!(after_pass(&settings, "provider", &first, &first_inv), Ok(Some("mock-job-1".to_string())));
        assert_eq!(
            after_pass(&settings, "provider", &first, &first_inv),
            Ok(None),
            "the follow-up update finds the same matches and URLs"
        );

        let rotated_unmatched = inventory(&[("a", "http://origin/a1.ts"), ("b", "http://origin/b2.ts")]);
        assert_eq!(
            after_pass(&settings, "provider", &first, &rotated_unmatched),
            Ok(None),
            "an unmatched stream URL change does not queue a follow-up"
        );

        let rotated_matched = inventory(&[("a", "http://origin/a2.ts"), ("b", "http://origin/b2.ts")]);
        assert_eq!(after_pass(&settings, "provider", &first, &rotated_matched), Ok(Some("mock-job-2".to_string())));

        let changed = report(&[("a", Some("e2"), MatchCategory::Matched)]);
        assert_eq!(after_pass(&settings, "provider", &changed, &rotated_matched), Ok(Some("mock-job-3".to_string())));
        let requests = mock::job_requests();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request.args.contains(r#""stored_inputs":true"#)));
    }

    #[test]
    fn a_full_queue_asks_again_and_auto_update_off_never_asks() {
        mock::reset();
        let inv = inventory(&[("a", "http://origin/a1.ts")]);
        let first = report(&[("a", Some("e1"), MatchCategory::Matched)]);
        mock::set_enqueue_result(jobs::PLAYLIST_UPDATE, Err("queue-full"));
        assert_eq!(after_pass(&settings(true), "provider", &first, &inv), Ok(None));
        mock::set_enqueue_result(jobs::PLAYLIST_UPDATE, Ok("job-7"));
        assert_eq!(after_pass(&settings(true), "provider", &first, &inv), Ok(Some("job-7".to_string())));

        mock::reset();
        assert_eq!(after_pass(&settings(false), "provider", &first, &inv), Ok(None));
        assert!(mock::job_requests().is_empty());
    }

    #[test]
    fn a_row_of_an_old_name_does_not_count() {
        let rows = report(&[("1", Some("evt-1"), MatchCategory::Matched)]);
        let same = inventory(&[("1", "https://provider.example/1.ts")]);
        let mut renamed = same.clone();
        renamed[0].name = "Another event".to_string();
        assert_ne!(match_signature(&rows, &same), match_signature(&rows, &renamed), "the change queues an update");
    }
}
