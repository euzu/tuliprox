//! The stream matcher's positive and negative cache.
//!
//! One cache per input, under `matchcache:<input>`: a run reads its own input's
//! cache and writes it back, so two inputs never contend for one KV value and a
//! read-modify-write cannot lose another input's verdicts. Entries are keyed by
//! a fingerprint that includes the input's group id as well.
//!
//! Cached failures are invalidated by the data they were evaluated against:
//! the matcher stores the schedule fingerprint on every failure, and this
//! module clears them all when the aliases, corrections or the relevant
//! settings change. Positive matches are validated on read and kept.
//!
//! | key | content |
//! | --- | --- |
//! | `matchcache:<input>` | the matcher cache of one input |
//! | `matchcache:meta:inputs` | the inputs that hold a cache, for a sweep |
//! | `matchcache:meta:settings` | the settings fingerprint the caches were written under |
//! | `matchcache:meta:feed-terms` | the feed badge terms fingerprint the caches were written under |
//! | `matchcache:meta:epoch` | the invalidation epoch, advanced when matches and failures are dropped |
//! | `matchcache:meta:reset-epoch` | the epoch of the last reset that dropped matches as well |
//!
//! A `playlist.loaded` batch loads its input's cache, matches and saves it, so
//! an invalidation that runs in between would be written over. A loaded cache
//! carries the epoch it was read under; [`save`] drops the unpinned entries of a
//! cache whose epoch is older than the committed one, and [`load`] drops them
//! again when a stale save committed after the invalidation. User pins stay.
//!
//! The metadata keys live in a namespace of their own: [`key_part`] replaces the
//! key separator, so no input name — not even `inputs` or `settings` — can reach
//! a key below `matchcache:meta:`. The earlier layout (`matchcache:inputs`,
//! `matchcache:settings`) is not read back: the plugin has no released version,
//! and a lost list is rebuilt by the next save while a lost fingerprint only
//! clears the remembered failures once.

use super::{chunk, key_part};
use crate::matching::matcher::StreamMatchCache;

const INPUTS_KEY: &str = "matchcache:meta:inputs";
const SETTINGS_KEY: &str = "matchcache:meta:settings";
const FEED_TERMS_KEY: &str = "matchcache:meta:feed-terms";
const EPOCH_KEY: &str = "matchcache:meta:epoch";
const RESET_EPOCH_KEY: &str = "matchcache:meta:reset-epoch";

/// The KV key of an input's matcher cache.
#[must_use]
pub fn key(input: &str) -> String { format!("matchcache:{}", key_part(input)) }

fn inputs() -> Vec<String> { chunk::load::<Vec<String>>(INPUTS_KEY).ok().flatten().unwrap_or_default() }

fn register(input: &str) -> Result<(), String> {
    let mut stored = inputs();
    if stored.iter().any(|entry| entry.eq_ignore_ascii_case(input)) {
        return Ok(());
    }
    stored.push(input.to_string());
    stored.sort();
    chunk::store(INPUTS_KEY, &stored)
}

/// The committed epoch. The reset mark counts even when the epoch write after it failed.
fn epoch() -> Result<u64, String> { Ok(chunk::load::<u64>(EPOCH_KEY)?.unwrap_or(0).max(reset_epoch()?)) }

/// The epoch of the last full reset. A cache from before it holds no valid automatic match.
fn reset_epoch() -> Result<u64, String> { Ok(chunk::load::<u64>(RESET_EPOCH_KEY)?.unwrap_or(0)) }

/// Starts a new epoch: every cache loaded before this call loses its unpinned
/// entries when it is saved.
fn advance_epoch() -> Result<(), String> { chunk::store(EPOCH_KEY, &epoch()?.saturating_add(1)) }

/// Removes every non-pinned entry of `cache`; the number removed.
fn drop_unpinned(cache: &mut StreamMatchCache) -> usize {
    let doomed: Vec<String> = cache
        .entries()
        .iter()
        .filter(|(_, entry)| !entry.user_corrected)
        .map(|(fingerprint, _)| fingerprint.clone())
        .collect();
    for fingerprint in &doomed {
        cache.delete(fingerprint);
    }
    doomed.len()
}

/// The stored matcher cache of `input`; an absent entry reads as empty. A blob
/// saved under an older epoch than the committed one loses its unpinned
/// entries here, because its save may have committed after the invalidation
/// that dropped them.
pub fn load(input: &str) -> Result<StreamMatchCache, String> {
    let mut cache: StreamMatchCache = chunk::load(&key(input))?.unwrap_or_default();
    let committed = epoch()?;
    if cache.epoch() < committed {
        drop_unpinned(&mut cache);
        cache.set_epoch(committed);
    }
    Ok(cache)
}

/// Replaces the stored matcher cache of `input`. A cache loaded under an older
/// epoch than the stored one was invalidated while it was in use: its unpinned
/// entries are dropped and only the user pins are written.
pub fn save(input: &str, cache: &StreamMatchCache) -> Result<(), String> {
    let current = epoch()?;
    if cache.epoch() < current {
        let mut kept = cache.clone();
        drop_unpinned(&mut kept);
        kept.set_epoch(current);
        return store(input, &kept);
    }
    store(input, cache)
}

fn store(input: &str, cache: &StreamMatchCache) -> Result<(), String> {
    chunk::store(&key(input), cache)?;
    super::registry::touch(&key(input), input)?;
    register(input)
}

/// Drops the registry rows of inputs that are no longer configured; the state
/// registry's sweep deletes the keys themselves.
pub fn sweep_inputs(configured: &[String]) -> Result<usize, String> {
    let stored = inputs();
    let kept: Vec<String> = stored
        .iter()
        .filter(|input| configured.iter().any(|candidate| candidate.trim().eq_ignore_ascii_case(input.trim())))
        .cloned()
        .collect();
    let dropped = stored.len().saturating_sub(kept.len());
    if dropped > 0 {
        chunk::store(INPUTS_KEY, &kept)?;
    }
    Ok(dropped)
}

/// Removes the stored matcher cache of `input`.
pub fn clear(input: &str) -> Result<(), String> {
    chunk::delete(&key(input))?;
    super::registry::forget(&key(input))
}

/// Drops the cached failures of `input`, leaving matches and user pins.
pub fn clear_failed(input: &str) -> Result<usize, String> {
    // Matches survive a failures-only clear, so this reads the stored blob
    // directly and stamps it with the committed epoch instead of loading it.
    // Matches from before the last full reset drop first: the reset could not
    // save this cache, and the stamp would count them as valid again.
    let mut cache: StreamMatchCache = chunk::load(&key(input))?.unwrap_or_default();
    let cleared = cache.clear_failed();
    if cache.epoch() < reset_epoch()? {
        drop_unpinned(&mut cache);
    }
    let committed = epoch()?;
    if cleared > 0 || cache.epoch() < committed {
        if cache.epoch() < committed {
            cache.set_epoch(committed);
        }
        save(input, &cache)?;
    }
    Ok(cleared)
}

/// Drops every cached failure of every input, leaving matches and user pins.
/// The epoch advances as well, so a batch that loaded its cache before this call
/// cannot save the cleared failures back.
pub fn clear_all_failed() -> Result<usize, String> {
    advance_epoch()?;
    let mut cleared = 0usize;
    for input in inputs() {
        cleared += clear_failed(&input)?;
    }
    Ok(cleared)
}

/// Drops every non-pinned entry (matches and failures) of `input`, leaving user
/// corrections.
pub fn clear_unpinned(input: &str) -> Result<usize, String> {
    // A stale blob already loses its unpinned entries in load; count from the
    // stored blob so those entries count as dropped here too.
    let stored_len = chunk::load::<StreamMatchCache>(&key(input))?.unwrap_or_default().len();
    let mut cache = load(input)?;
    drop_unpinned(&mut cache);
    let dropped = stored_len.saturating_sub(cache.len());
    if dropped > 0 {
        save(input, &cache)?;
    }
    Ok(dropped)
}

/// Drops every non-pinned entry (matches and failures) of every input, leaving
/// user corrections. A batch that loaded its cache before this call loses its
/// unpinned entries when it saves.
pub fn clear_all_unpinned() -> Result<usize, String> { clear_unpinned_of(&inputs()) }

fn clear_unpinned_of(inputs: &[String]) -> Result<usize, String> {
    // First the mark, then the epoch: a cache whose save fails below stays recognizable as outdated.
    let next = epoch()?.saturating_add(1);
    chunk::store(RESET_EPOCH_KEY, &next)?;
    chunk::store(EPOCH_KEY, &next)?;
    let mut cleared = 0usize;
    for input in inputs {
        cleared += clear_unpinned(input)?;
    }
    Ok(cleared)
}

/// Drops every cached failure when `fingerprint` differs from the settings the
/// caches were written under; `Ok(true)` when they were cleared. Sources,
/// leagues and the window are part of the fingerprint, so a configuration
/// change invalidates the failures evaluated against the old one at the next
/// loaded run.
pub fn invalidate_on_settings_change(fingerprint: &str) -> Result<bool, String> {
    let stored = chunk::load::<String>(SETTINGS_KEY)?;
    if stored.as_deref() == Some(fingerprint) {
        return Ok(false);
    }
    clear_all_failed()?;
    chunk::store(SETTINGS_KEY, &fingerprint.to_string())?;
    Ok(true)
}

/// Drops every non-pinned entry when `fingerprint` differs from the feed terms
/// the caches were written under; `Ok(true)` when they were cleared. Successful
/// matches were scored with the old terms, so they do not survive a terms change.
pub fn invalidate_on_feed_terms_change(fingerprint: &str) -> Result<bool, String> {
    let stored = chunk::load::<String>(FEED_TERMS_KEY)?;
    if stored.as_deref() == Some(fingerprint) {
        return Ok(false);
    }
    // An unreadable list of inputs must not pass for an empty one: their caches would keep the old terms.
    let inputs = chunk::load::<Vec<String>>(INPUTS_KEY)?.unwrap_or_default();
    clear_unpinned_of(&inputs)?;
    chunk::store(FEED_TERMS_KEY, &fingerprint.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        matching::result::MatchMethod,
        model::{Event, Status, Team},
    };
    use tuliprox_plugin_sdk::mock;

    fn event() -> Event {
        Event {
            id: "evt-1".to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            start_unix: 1_000,
            home: Team {
                id: "12".to_string(),
                provider: "espn".to_string(),
                name: "Chiefs".to_string(),
                ..Team::default()
            },
            away: Team {
                id: "8".to_string(),
                provider: "espn".to_string(),
                name: "Lions".to_string(),
                ..Team::default()
            },
            status: Status::default(),
            ..Event::default()
        }
    }

    #[test]
    fn a_matcher_cache_round_trips_per_input() {
        mock::reset();
        mock::set_now(1_000);
        assert_eq!(load("Provider A").expect("an absent cache reads").len(), 0);
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &event(), "nfl", MatchMethod::Fuzzy, 7);
        save("Provider A", &cache).expect("the mock store accepts it");
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.get("fp").map(|entry| entry.event_id.as_str()), Some("evt-1"));
        assert!(load("Provider B").expect("another input is separate").is_empty());
        assert_eq!(key("Provider A"), "matchcache:Provider A");
        clear("Provider A").expect("the mock store deletes");
        assert!(load("Provider A").expect("the cleared cache reads").is_empty());
    }

    #[test]
    fn a_cached_failure_is_cleared_but_a_match_survives() {
        mock::reset();
        mock::set_now(2_000);
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp-match", &event(), "nfl", MatchMethod::Fuzzy, 1);
        cache.set_failed("fp-fail", crate::matching::result::FailedReason::NoEventFound, None, 1, "schedule-1");
        save("Provider A", &cache).expect("the mock store accepts it");

        assert_eq!(clear_failed("Provider A").expect("the failures clear"), 1);
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.get("fp-match").map(|entry| entry.event_id.as_str()), Some("evt-1"));
        assert_eq!(loaded.get("fp-fail"), None);
    }

    #[test]
    fn a_saved_cache_is_registered_under_its_input_and_swept_with_it() {
        mock::reset();
        mock::set_now(4_000);
        crate::state::registry::next_generation("Provider B").expect("the counter increments");
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &event(), "nfl", MatchMethod::Fuzzy, 1);
        save("Provider A", &cache).expect("the mock store accepts it");
        save("Provider B", &cache).expect("the mock store accepts it");

        assert_eq!(
            crate::state::registry::sweep(&["provider b".to_string()], 5).expect("the sweep runs"),
            1,
            "the cache of the unconfigured input is dropped"
        );
        assert!(load("Provider A").expect("the cache reads").is_empty(), "once-dropped the key reads empty");
        assert!(!load("Provider B").expect("the cache reads").is_empty(), "the configured input keeps its cache");
    }

    #[test]
    fn the_inputs_list_drops_an_unconfigured_input() {
        mock::reset();
        mock::set_now(4_500);
        let mut cache = StreamMatchCache::new();
        cache.set_failed("fp", crate::matching::result::FailedReason::NoEventFound, None, 1, "schedule-1");
        save("Provider A", &cache).expect("the mock store accepts it");
        save("Provider B", &cache).expect("the mock store accepts it");

        assert_eq!(sweep_inputs(&["provider b".to_string()]).expect("the sweep runs"), 1);
        assert_eq!(inputs(), ["Provider B".to_string()]);
    }

    #[test]
    fn an_entry_from_an_older_release_reads_without_an_error() {
        mock::reset();
        mock::set_now(5_000);
        // The shape an earlier release wrote: the full event under `event`.
        let legacy = serde_json::json!({
            "entries": {
                "fp": {
                    "event_id": "evt-1",
                    "event": { "id": "evt-1", "league": "nfl", "sport": "football", "start_unix": 1_000 },
                    "league": "nfl",
                    "match_method": "fuzzy",
                    "last_seen_generation": 1
                }
            }
        });
        chunk::store(&key("Provider A"), &legacy).expect("the legacy value stores");

        let loaded = load("Provider A").expect("the legacy entry reads without an error");
        let entry = loaded.get("fp").expect("the verdict survives");
        assert_eq!(entry.event_id, "evt-1");
        assert_eq!(entry.league, "nfl");
        assert_eq!(entry.event_start_unix, None, "the event copy is not carried into the new shape");
    }

    #[test]
    fn an_input_named_inputs_or_settings_keeps_its_own_cache() {
        mock::reset();
        mock::set_now(6_000);
        let mut other = StreamMatchCache::new();
        other.set_failed("fp-fail", crate::matching::result::FailedReason::NoEventFound, None, 1, "schedule-1");
        save("Provider A", &other).expect("the mock store accepts it");

        let mut cache = StreamMatchCache::new();
        cache.set_match("fp", &event(), "nfl", MatchMethod::Fuzzy, 7);
        save("inputs", &cache).expect("the mock store accepts it");
        save("settings", &cache).expect("the mock store accepts it");

        assert_eq!(inputs(), ["Provider A", "inputs", "settings"], "the registry row is not the cache of `inputs`");
        for input in ["inputs", "settings"] {
            assert_eq!(
                load(input).expect("the cache reads").get("fp").map(|entry| entry.event_id.as_str()),
                Some("evt-1"),
                "`{input}` keeps its own cache"
            );
        }
        // The settings fingerprint is stored and read on its own too.
        assert!(invalidate_on_settings_change("settings-1").expect("the first run invalidates"));
        assert_eq!(chunk::load::<String>(SETTINGS_KEY).expect("the fingerprint reads"), Some("settings-1".to_string()));
        assert_eq!(
            load("settings").expect("the cache reads").get("fp").map(|entry| entry.event_id.as_str()),
            Some("evt-1"),
            "writing the fingerprint leaves the cache of a `settings` input alone"
        );
    }

    #[test]
    fn a_settings_change_clears_the_failures_of_every_input_once() {
        mock::reset();
        mock::set_now(3_000);
        let failure = crate::matching::result::FailedReason::Team1NotFound;
        for input in ["Provider A", "Provider B"] {
            let mut cache = StreamMatchCache::new();
            cache.set_failed("fp", failure, None, 1, "schedule-1");
            save(input, &cache).expect("the mock store accepts it");
        }
        assert!(invalidate_on_settings_change("settings-1").expect("the first run invalidates"));
        assert!(!invalidate_on_settings_change("settings-1").expect("an unchanged fingerprint is quiet"));
        assert!(invalidate_on_settings_change("settings-2").expect("a changed fingerprint invalidates"));
        for input in ["Provider A", "Provider B"] {
            assert!(load(input).expect("the cache reads").is_empty(), "the failure of `{input}` is gone");
        }
    }

    #[test]
    fn a_feed_terms_change_clears_successful_matches_and_keeps_user_pins() {
        mock::reset();
        mock::set_now(9_000);
        let ev = event();
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp-match", &ev, "nfl", MatchMethod::Fuzzy, 1);
        cache.set_failed("fp-fail", crate::matching::result::FailedReason::Team1NotFound, None, 1, "schedule-1");
        cache.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &cache).expect("the mock store accepts it");

        assert!(invalidate_on_feed_terms_change("terms-1").expect("the first terms invalidate"));
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.len(), 1, "only the user pin survives");
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"));

        let mut again = load("Provider A").expect("the cache reads");
        again.set_match("fp-match", &ev, "nfl", MatchMethod::Fuzzy, 2);
        save("Provider A", &again).expect("the mock store accepts it");
        assert!(!invalidate_on_feed_terms_change("terms-1").expect("unchanged terms are quiet"));
        assert!(load("Provider A").expect("the cache reads").get("fp-match").is_some());

        assert!(invalidate_on_feed_terms_change("terms-2").expect("changed terms invalidate"));
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("fp-match"), None, "the successful match is gone");
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"));
    }

    #[test]
    fn clear_all_unpinned_drops_matches_and_failures_and_keeps_user_pins() {
        mock::reset();
        mock::set_now(7_000);
        let ev = event();
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp-match", &ev, "nfl", MatchMethod::Alias, 1);
        cache.set_failed("fp-fail", crate::matching::result::FailedReason::Team1NotFound, None, 1, "schedule-1");
        cache.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &cache).expect("the mock store accepts it");

        assert_eq!(clear_all_unpinned().expect("unpinned entries clear"), 2);
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("fp-match"), None);
        assert_eq!(loaded.get("fp-fail"), None);
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"));
    }

    #[test]
    fn a_stale_blob_committed_after_an_invalidation_loads_without_its_automatic_matches() {
        mock::reset();
        mock::set_now(8_500);
        let ev = event();
        let mut stored = StreamMatchCache::new();
        stored.set_match("fp-old", &ev, "nfl", MatchMethod::Alias, 1);
        stored.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &stored).expect("the mock store accepts it");
        assert_eq!(clear_all_unpinned().expect("the invalidation runs"), 1);

        // A batch that staged its save before the invalidation commits last and
        // overwrites the cleaned blob with its stale automatic match.
        let mut stale = StreamMatchCache::new();
        stale.set_match("fp-stale", &ev, "nfl", MatchMethod::Fuzzy, 1);
        stale.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        chunk::store(&key("Provider A"), &stale).expect("the stale blob commits");

        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.epoch(), 1, "the load carries the committed epoch");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("fp-stale"), None, "the stale automatic match is gone");
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"), "the pin stays");
    }

    #[test]
    fn a_committed_reset_mark_without_the_epoch_write_still_drops_automatic_matches() {
        mock::reset();
        mock::set_now(8_600);
        let ev = event();
        let mut stored = StreamMatchCache::new();
        stored.set_match("fp-old", &ev, "nfl", MatchMethod::Alias, 1);
        stored.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &stored).expect("the mock store accepts it");

        // The reset stored its mark, then the epoch write failed (quota).
        chunk::store(RESET_EPOCH_KEY, &1u64).expect("the reset mark commits");
        assert_eq!(chunk::load::<u64>(EPOCH_KEY).expect("the epoch reads"), None, "the epoch write never landed");

        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.epoch(), 1, "the load carries the committed mark");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("fp-old"), None, "the automatic match before the reset is gone");
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"), "the pin stays");

        // A stale save under the old epoch drops its automatic entries too.
        let mut stale = StreamMatchCache::new();
        stale.set_match("fp-stale", &ev, "nfl", MatchMethod::Fuzzy, 1);
        stale.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &stale).expect("the stale save commits its pins");
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("fp-stale"), None, "the stale automatic match stays gone");
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"), "the pin stays");

        // The next reset outdates what was matched since then.
        let mut in_use = load("Provider A").expect("the cache reads");
        in_use.set_match("fp-new", &ev, "nfl", MatchMethod::Alias, 1);
        clear_all_unpinned().expect("the reset commits");
        save("Provider A", &in_use).expect("the late save commits its pins");
        assert_eq!(load("Provider A").expect("the cache reads").get("fp-new"), None);
    }

    #[test]
    fn a_batch_that_loaded_before_a_correction_cannot_write_the_cleared_failure_back() {
        mock::reset();
        mock::set_now(8_000);
        let mut stored = StreamMatchCache::new();
        stored.set_failed("fp-fail", crate::matching::result::FailedReason::NoEventFound, None, 1, "schedule-1");
        save("Provider A", &stored).expect("the mock store accepts it");

        // A batch loads, a correction clears the failures, the batch saves.
        let batch = load("Provider A").expect("the batch loads its cache");
        assert_eq!(clear_all_failed().expect("the failures clear"), 1);
        save("Provider A", &batch).expect("the batch saves");

        assert_eq!(load("Provider A").expect("the cache reads").get("fp-fail"), None, "the cleared failure stays gone");
    }

    #[test]
    fn a_batch_that_loaded_before_an_invalidation_cannot_write_the_old_matches_back() {
        mock::reset();
        mock::set_now(8_000);
        let ev = event();
        let mut stored = StreamMatchCache::new();
        stored.set_match("fp-old", &ev, "nfl", MatchMethod::Alias, 1);
        stored.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &stored).expect("the mock store accepts it");

        // A batch loads, an alias changes, the batch saves what it matched.
        let mut batch = load("Provider A").expect("the batch loads its cache");
        batch.set_match("fp-new", &ev, "nfl", MatchMethod::Fuzzy, 2);
        assert_eq!(clear_all_unpinned().expect("the invalidation runs"), 1);
        save("Provider A", &batch).expect("the batch saves");

        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.get("fp-old"), None, "the invalidated match stays gone");
        assert_eq!(loaded.get("fp-new"), None, "a match made against the old data is not kept");
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"), "the pin stays");

        // A batch that loads after the invalidation saves normally.
        let mut later = load("Provider A").expect("the cache reads");
        later.set_match("fp-later", &ev, "nfl", MatchMethod::Fuzzy, 3);
        save("Provider A", &later).expect("the batch saves");
        assert!(load("Provider A").expect("the cache reads").get("fp-later").is_some());
    }

    #[test]
    fn a_failed_unpinned_clear_is_not_revived_by_clear_failed() {
        use tuliprox_plugin_sdk::kv;
        mock::reset();
        mock::set_now(9_500);
        let ev = event();
        let mut cache = StreamMatchCache::new();
        cache.set_match("fp-match", &ev, "nfl", MatchMethod::Fuzzy, 1);
        cache.set_failed("fp-fail", crate::matching::result::FailedReason::NoEventFound, None, 1, "schedule-1");
        cache.set_user_correction("fp-pin", Some(&ev), Some("nfl"));
        save("Provider A", &cache).expect("the mock store accepts it");
        save("Provider B", &cache).expect("the mock store accepts it");

        // Leave 600 bytes of quota: the epoch and the mark fit, the blob does not.
        let used: usize = mock::kv_snapshot().iter().map(|(key, value)| key.len() + value.len()).sum();
        let target = mock::MAX_TOTAL_BYTES - used - 600;
        let mut filled = 0usize;
        let mut index = 0usize;
        while filled < target {
            let key = format!("filler-{index}");
            let size = mock::MAX_VALUE_BYTES.min(target - filled - key.len());
            kv::set(&key, &vec![7u8; size]).expect("the filler fits");
            filled += key.len() + size;
            index += 1;
        }
        assert!(clear_all_unpinned().is_err(), "the blob save runs out of quota");

        kv::delete("filler-0").expect("the mock store deletes");
        assert_eq!(clear_failed("Provider A").expect("the failures clear"), 1);
        let loaded = load("Provider A").expect("the cache reads");
        assert_eq!(loaded.len(), 1, "only the user pin stays");
        assert_eq!(loaded.get("fp-match"), None, "the failed reset is not revived by stamping");
        assert_eq!(loaded.get("fp-fail"), None);
        assert_eq!(loaded.get("fp-pin").map(|entry| entry.event_id.as_str()), Some("evt-1"), "the pin stays");
        clear_failed("Provider B").expect("the failures clear");
        assert_eq!(load("Provider B").expect("the cache reads").len(), 1, "the reset never reached this input");

        let mut later = loaded;
        later.set_match("fp-later", &ev, "nfl", MatchMethod::Fuzzy, 1);
        save("Provider A", &later).expect("the batch saves");
        clear_failed("Provider A").expect("the failures clear");
        assert_eq!(load("Provider A").expect("the cache reads").len(), 2, "matches from after the reset stay");
    }
}
