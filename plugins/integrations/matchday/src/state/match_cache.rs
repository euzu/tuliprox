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
//! | `matchcache:inputs` | the inputs that hold a cache, for a sweep |
//! | `matchcache:settings` | the settings fingerprint the caches were written under |

use super::{chunk, key_part};
use crate::matching::matcher::StreamMatchCache;

const INPUTS_KEY: &str = "matchcache:inputs";
const SETTINGS_KEY: &str = "matchcache:settings";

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

/// The stored matcher cache of `input`; an absent entry reads as empty.
pub fn load(input: &str) -> Result<StreamMatchCache, String> { Ok(chunk::load(&key(input))?.unwrap_or_default()) }

/// Replaces the stored matcher cache of `input`.
pub fn save(input: &str, cache: &StreamMatchCache) -> Result<(), String> {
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
    let mut cache = load(input)?;
    let cleared = cache.clear_failed();
    if cleared > 0 {
        save(input, &cache)?;
    }
    Ok(cleared)
}

/// Drops every cached failure of every input, leaving matches and user pins.
pub fn clear_all_failed() -> Result<usize, String> {
    let mut cleared = 0usize;
    for input in inputs() {
        cleared += clear_failed(&input)?;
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
}
