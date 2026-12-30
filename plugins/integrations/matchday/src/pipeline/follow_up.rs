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
    lifecycle::identity::{base_event_id, FeedSide},
    matching::result::MatchMethod,
    plugin::Settings,
    state::{
        fingerprint,
        inventory::InventoryStream,
        matches::{MatchCategory, MatchReport},
        plans::{self, HeldMember},
        user,
    },
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use tuliprox_plugin_sdk::{jobs, prelude::*};

fn key(input: &str) -> String { format!("follow-up:{input}") }

/// A digest of what the reconciler reads from a report, its inventory, live
/// corrections and retained held members: which stream feeds which event, as
/// which feed, and with which playback URL. Unmatched rows and confidences do
/// not count.
#[must_use]
pub fn match_signature(
    input: &str,
    report: &MatchReport,
    inventory: &[InventoryStream],
    corrections: &user::Corrections,
    held: &[HeldMember],
) -> String {
    let listed: HashMap<&str, &InventoryStream> =
        inventory.iter().map(|stream| (stream.stream_key.as_str(), stream)).collect();
    let mut matched_pairs: HashSet<(&str, &str)> = HashSet::new();
    let mut rows: Vec<(&str, &str, Option<FeedSide>, &str, &str)> = Vec::new();
    for row in &report.streams {
        let correction = corrections.get(input, &row.stream_key);
        if row.match_method.as_deref() == Some(MatchMethod::UserCorrected.as_str()) && correction.is_none() {
            continue;
        }
        let (event_id, corrected) = match correction {
            Some(target) if target == user::IGNORE => continue,
            Some(target) => (target, true),
            None => {
                if row.category != MatchCategory::Matched {
                    continue;
                }
                let Some(event_id) = row.event_id.as_deref() else { continue };
                (event_id, false)
            }
        };
        let Some(stream) = listed.get(row.stream_key.as_str()).copied() else { continue };
        // The reconciler skips an uncorrected row that is excluded or made for another name.
        if !corrected && (stream.excluded || stream.name != row.stream_name) {
            continue;
        }
        rows.push((
            row.stream_key.as_str(),
            event_id,
            row.feed_side,
            row.segment.as_deref().unwrap_or_default(),
            stream.url.as_str(),
        ));
        matched_pairs.insert((row.stream_key.as_str(), event_id));
    }
    rows.sort_unstable();

    let mut retained: Vec<(&str, &str, &str)> = Vec::new();
    for member in held {
        let base = base_event_id(&member.event_id);
        if matched_pairs.contains(&(member.stream_key.as_str(), member.event_id.as_str()))
            || matched_pairs.contains(&(member.stream_key.as_str(), base))
        {
            continue;
        }
        let survives = match corrections.get(input, &member.stream_key) {
            Some(target) => target == member.event_id || target == base,
            None => listed.get(member.stream_key.as_str()).is_none_or(|stream| stream.name == member.name),
        };
        if !survives {
            continue;
        }
        let url = listed.get(member.stream_key.as_str()).map_or(member.url.as_str(), |stream| stream.url.as_str());
        retained.push((member.event_id.as_str(), member.stream_key.as_str(), url));
    }
    retained.sort_unstable();
    retained.dedup();

    let mut hasher = Sha256::new();
    for (stream_key, event_id, feed_side, segment, url) in rows {
        for part in [stream_key.as_bytes(), event_id.as_bytes(), segment.as_bytes(), url.as_bytes()] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        let side_tag = match feed_side {
            None => 0_u8,
            Some(FeedSide::Home) => 1_u8,
            Some(FeedSide::Away) => 2_u8,
        };
        hasher.update([side_tag]);
    }
    hasher.update([0xff_u8]);
    for (event_id, stream_key, url) in retained {
        for part in [event_id.as_bytes(), stream_key.as_bytes(), url.as_bytes()] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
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
    let corrections = user::corrections()?;
    let held = plans::held_members(input)?;
    let signature = match_signature(input, report, inventory, &corrections, &held);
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
        let none = user::Corrections::default();
        let inv = inventory(&[("a", "http://origin/a1.ts"), ("b", "http://origin/b1.ts")]);
        let base = report(&[("a", Some("e1"), MatchCategory::Matched), ("b", None, MatchCategory::Failed)]);
        let reordered = report(&[("b", None, MatchCategory::Failed), ("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(
            match_signature("provider", &base, &inv, &none, &[]),
            match_signature("provider", &reordered, &inv, &none, &[]),
            "row order does not count"
        );
        let failed_changed = report(&[("a", Some("e1"), MatchCategory::Matched)]);
        assert_eq!(
            match_signature("provider", &base, &inv, &none, &[]),
            match_signature("provider", &failed_changed, &inv, &none, &[]),
            "unmatched rows do not count"
        );
        let unmatched_url_rotated = inventory(&[("a", "http://origin/a1.ts"), ("b", "http://origin/b2.ts")]);
        assert_eq!(
            match_signature("provider", &base, &inv, &none, &[]),
            match_signature("provider", &base, &unmatched_url_rotated, &none, &[]),
            "unmatched stream URLs do not count"
        );
        let matched_url_rotated = inventory(&[("a", "http://origin/a2.ts"), ("b", "http://origin/b1.ts")]);
        assert_ne!(
            match_signature("provider", &base, &inv, &none, &[]),
            match_signature("provider", &base, &matched_url_rotated, &none, &[]),
            "a rotating URL on a matched stream must change the signature"
        );
        let moved = report(&[("a", Some("e2"), MatchCategory::Matched)]);
        assert_ne!(
            match_signature("provider", &base, &inv, &none, &[]),
            match_signature("provider", &moved, &inv, &none, &[]),
            "another event does"
        );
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
        let none = user::Corrections::default();
        let rows = report(&[("1", Some("evt-1"), MatchCategory::Matched)]);
        let same = inventory(&[("1", "https://provider.example/1.ts")]);
        let mut renamed = same.clone();
        renamed[0].name = "Another event".to_string();
        assert_ne!(
            match_signature("provider", &rows, &same, &none, &[]),
            match_signature("provider", &rows, &renamed, &none, &[]),
            "the change queues an update"
        );
    }

    #[test]
    fn a_retained_excluded_or_unlisted_held_member_detects_a_rename() {
        let none = user::Corrections::default();
        let empty = report(&[]);
        let held = [HeldMember {
            event_id: "evt-1".to_string(),
            stream_key: "10".to_string(),
            name: "Game A".to_string(),
            url: "https://provider.example/10.ts".to_string(),
        }];
        let excluded_same = [InventoryStream {
            stream_key: "10".to_string(),
            name: "Game A".to_string(),
            url: "https://provider.example/10.ts".to_string(),
            excluded: true,
            ..InventoryStream::default()
        }];
        let excluded_renamed = [InventoryStream { name: "Game B".to_string(), ..excluded_same[0].clone() }];
        let kept_sig = match_signature("provider", &empty, &excluded_same, &none, &held);
        let dropped_sig = match_signature("provider", &empty, &excluded_renamed, &none, &held);
        assert_ne!(kept_sig, dropped_sig, "renaming an excluded held stream changes the signature");
        assert_eq!(dropped_sig, match_signature("provider", &empty, &excluded_renamed, &none, &[]));

        let unlisted_sig = match_signature("provider", &empty, &[], &none, &held);
        assert_eq!(unlisted_sig, kept_sig, "an unlisted held member stays retained");
        let reappeared_renamed = [InventoryStream { excluded: false, ..excluded_renamed[0].clone() }];
        assert_ne!(
            unlisted_sig,
            match_signature("provider", &empty, &reappeared_renamed, &none, &held),
            "an unlisted held stream reappearing renamed changes the signature"
        );
    }

    #[test]
    fn a_live_correction_on_a_renamed_row_and_missing_inventory_rows_match_reconcile() {
        mock::reset();
        let mut row = StreamMatch {
            stream_key: "10".to_string(),
            stream_name: "Old Name".to_string(),
            event_id: Some("evt-1".to_string()),
            category: MatchCategory::Matched,
            ..StreamMatch::default()
        };
        let rows = MatchReport { input: "provider".to_string(), generated_at: 0, streams: vec![row.clone()] };
        let renamed_inv = [InventoryStream {
            stream_key: "10".to_string(),
            name: "New Name".to_string(),
            url: "https://provider.example/10.ts".to_string(),
            ..InventoryStream::default()
        }];
        let none = user::Corrections::default();
        let before = match_signature("provider", &rows, &renamed_inv, &none, &[]);
        user::set_correction("provider", "10", Some("evt-1")).expect("the correction stores");
        let corrected = user::corrections().expect("the corrections read");
        let after = match_signature("provider", &rows, &renamed_inv, &corrected, &[]);
        assert_ne!(before, after, "a live correction includes the renamed stream");

        // A non-corrected row with no inventory entry is skipped by reconcile and must not affect the signature.
        let empty = report(&[]);
        assert_eq!(
            match_signature("provider", &rows, &[], &none, &[]),
            match_signature("provider", &empty, &[], &none, &[])
        );
        row.event_id = Some("evt-2".to_string());
        let changed = MatchReport { input: "provider".to_string(), generated_at: 0, streams: vec![row] };
        assert_eq!(
            match_signature("provider", &changed, &[], &none, &[]),
            match_signature("provider", &empty, &[], &none, &[])
        );
    }
}
