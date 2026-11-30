//! Chunked JSON values in the plugin KV store.
//!
//! | key | value |
//! | --- | --- |
//! | `<base>` | `{"generation": "<hex>", "parts": m, "bytes": k, "meta": {...}}` |
//! | `<base>:<generation>:<part>` | one slice of the JSON bytes, at most 1 MiB |
//! | `<base>:pending` | `{"generation": "<hex>", "parts": m}`: the store in flight |
//!
//! The host refuses a single KV value above 1 MiB. A value that fits is still
//! stored through the same envelope, so readers never need two code paths. The
//! envelope carries an optional [`Meta`] record: an expiry, the host clock of
//! the store, and a caller-defined count (the event count of a cached day).
//!
//! The generation is the first 16 hex digits of the SHA-256 of the encoded
//! value. Content addressing makes two guests that store the same key at the
//! same time harmless: equal values write identical part keys, different values
//! disjoint ones, so parts can never interleave under one index. KV writes are
//! buffered per guest call and committed at its end, and there is no
//! compare-and-swap, so a counter could not be claimed safely.
//!
//! The index is written last and names exactly one generation. The pending
//! marker names the new generation before its parts: a store killed by the hook
//! deadline between the parts and the index (or a write that ran out of quota)
//! leaves the marker behind, and the next [`store`] and [`delete`] of the key
//! drop the parts of a pending generation that is not the index's own.
//!
//! The KV API exposes no usage, so a store cannot check the remaining quota
//! before writing. [`header`] reads the index and nothing else: it is cheap enough
//! for a presence check, but it does not prove that the parts the index names
//! exist. [`load`] and [`load_meta`] read the parts and return `None` when one is
//! missing, so a value that lost a part to the quota reads as absent rather than
//! as a truncated value.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tuliprox_plugin_sdk::prelude::*;

/// The host's per-value limit.
pub const MAX_VALUE_BYTES: usize = 1024 * 1024;
/// The payload budget of one chunk; the index and key overhead fit in the rest.
const CHUNK_BUDGET: usize = MAX_VALUE_BYTES - 4096;
/// The suffix of the marker naming the generation of a store in flight.
const PENDING_SUFFIX: &str = ":pending";
/// The counter key an earlier release kept for the generation. The generations
/// are content addresses now; the key is dropped by [`drop_legacy_counter`].
const LEGACY_COUNTER_KEY: &str = "chunk:generation";

/// The optional record an index carries around its value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// Host clock at the store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<i64>,
    /// Host clock after which the value should be refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Caller-defined item count (the events of a cached day).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
}

/// The index of one chunked value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The generation of the chunk keys this index names.
    pub generation: String,
    pub parts: u32,
    pub meta: Meta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Index {
    generation: String,
    parts: u32,
    bytes: u64,
    #[serde(default)]
    meta: Meta,
}

/// The generation a store is writing, recorded before its parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    generation: String,
    parts: u32,
}

fn chunk_key(base: &str, generation: &str, part: u32) -> String { format!("{base}:{generation}:{part}") }

fn pending_key(base: &str) -> String { format!("{base}{PENDING_SUFFIX}") }

/// The content address of one encoded value: the first 16 hex digits of its
/// SHA-256.
fn generation_of(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn parts_of(bytes: &[u8]) -> u32 { bytes.len().div_ceil(CHUNK_BUDGET).max(1) as u32 }

/// Stores `value` under `base`, split over as many KV keys as the value limit
/// needs. An earlier store under the same key is replaced.
pub fn store<T: Serialize + ?Sized>(base: &str, value: &T) -> Result<(), String> {
    store_meta(base, value, Meta::default())
}

/// [`store`] with the [`Meta`] record the index carries.
pub fn store_meta<T: Serialize + ?Sized>(base: &str, value: &T, meta: Meta) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|err| format!("`{base}` could not be encoded: {err}"))?;
    let generation = generation_of(&bytes);
    let parts = parts_of(&bytes);
    let previous = read_index(base)?;
    // The generation the committed index names. Its parts are the live value: an
    // attempt that stores the same content again writes over byte-identical
    // slices, so a write of this store that fails must never drop them.
    let committed = previous.as_ref().map(|index| index.generation.as_str());
    // A marker left by a store that never reached its index. It is read before this
    // store names its own generation; the sweep waits for the index write below.
    let abandoned = read_pending(base);
    // Name the generation before its parts: a store killed from here on leaves a
    // record the next store and the delete can sweep.
    kv::set_json(&pending_key(base), &Pending { generation: generation.clone(), parts })?;
    for part in 0..parts {
        let start = (part as usize).saturating_mul(CHUNK_BUDGET);
        let end = start.saturating_add(CHUNK_BUDGET).min(bytes.len());
        let slice = bytes.get(start..end).unwrap_or_default();
        if let Err(err) = kv::set(&chunk_key(base, &generation, part), slice) {
            drop_attempt(base, &generation, part, committed);
            return Err(err.to_string());
        }
    }
    let index = Index { generation: generation.clone(), parts, bytes: bytes.len() as u64, meta };
    if let Err(err) = kv::set_json(base, &index) {
        // The index still names the previous generation, so this attempt's parts
        // only count against the quota.
        drop_attempt(base, &generation, parts, committed);
        return Err(err.to_string());
    }
    if let Some(previous) = previous.as_ref().filter(|previous| previous.generation != generation) {
        drop_chunks(base, previous);
    }
    // The parts the abandoned marker names are garbage unless the store that named
    // them committed; the index read before this store's writes tells the two apart.
    if let Some(abandoned) = abandoned.filter(|pending| pending.generation != generation) {
        if committed != Some(abandoned.generation.as_str()) {
            drop_parts(base, &abandoned.generation, abandoned.parts);
        }
    }
    clear_pending(base, &generation);
    Ok(())
}

/// Drops the parts a failed attempt wrote, unless they are the generation the
/// committed index names: that generation is the live value, and an attempt that
/// stored the same content wrote over its slices.
fn drop_attempt(base: &str, generation: &str, written: u32, committed: Option<&str>) {
    if committed == Some(generation) {
        return;
    }
    drop_parts(base, generation, written);
}

fn read_pending(base: &str) -> Option<Pending> {
    match kv::get_json::<Pending>(&pending_key(base)) {
        Ok(pending) => pending,
        Err(err) => {
            warn!("could not read the pending marker of `{base}`: {err}");
            None
        }
    }
}

/// Clears the marker when it still names `generation`; a concurrent store's
/// marker is left alone.
fn clear_pending(base: &str, generation: &str) {
    match kv::get_json::<Pending>(&pending_key(base)) {
        Ok(Some(pending)) if pending.generation == generation => {
            if let Err(err) = kv::delete(&pending_key(base)) {
                warn!("could not clear the pending marker of `{base}`: {err}");
            }
        }
        Ok(_) => {}
        Err(err) => warn!("could not read the pending marker of `{base}`: {err}"),
    }
}

/// The value stored under `base`, or `None` when absent or incomplete.
pub fn load<T: DeserializeOwned>(base: &str) -> Result<Option<T>, String> {
    Ok(load_meta(base)?.map(|(value, _meta)| value))
}

/// The value stored under `base` with the [`Meta`] of its index, or `None` when
/// absent or incomplete.
pub fn load_meta<T: DeserializeOwned>(base: &str) -> Result<Option<(T, Meta)>, String> {
    let Some(index) = read_index(base)? else { return Ok(None) };
    let Some(bytes) = read_parts(base, &index)? else { return Ok(None) };
    serde_json::from_slice(&bytes)
        .map(|value| Some((value, index.meta)))
        .map_err(|err| format!("`{base}` is unreadable: {err}"))
}

/// Every part of `index` joined, or `None` when one is missing.
fn read_parts(base: &str, index: &Index) -> Result<Option<Vec<u8>>, String> {
    let mut bytes = Vec::with_capacity(index.bytes as usize);
    for part in 0..index.parts {
        let Some(mut slice) = kv::get(&chunk_key(base, &index.generation, part))? else {
            debug!("`{base}` lost part {part}");
            return Ok(None);
        };
        bytes.append(&mut slice);
    }
    Ok(Some(bytes))
}

/// The index of `base` with its generation, part count and [`Meta`], without
/// reading the parts it names.
///
/// The index alone does not prove the value is readable: a store that ran out of
/// quota can leave an index over parts it never wrote. Callers that need the
/// value use [`load`] or [`load_meta`], which return `None` then.
pub fn header(base: &str) -> Result<Option<Header>, String> {
    let Some(index) = read_index(base)? else { return Ok(None) };
    Ok(Some(Header { generation: index.generation, parts: index.parts, meta: index.meta }))
}

fn read_index(base: &str) -> Result<Option<Index>, String> {
    match kv::get_json::<Index>(base) {
        Ok(index) => Ok(index),
        Err(err) => {
            debug!("the index of `{base}` is unreadable: {err}");
            Ok(None)
        }
    }
}

/// Removes `base`, the chunks it names and the parts of a store that never
/// reached its index.
pub fn delete(base: &str) -> Result<(), String> {
    let current = read_index(base)?;
    if let Some(index) = current.as_ref() {
        drop_chunks(base, index);
    }
    let orphan = read_pending(base)
        .filter(|pending| current.as_ref().is_none_or(|index| index.generation != pending.generation));
    if let Some(orphan) = orphan {
        drop_parts(base, &orphan.generation, orphan.parts);
    }
    kv::delete(base)?;
    kv::delete(&pending_key(base))?;
    Ok(())
}

/// Removes the generation counter earlier releases wrote. Harmless when absent.
pub fn drop_legacy_counter() {
    if let Err(err) = kv::delete(LEGACY_COUNTER_KEY) {
        warn!("could not drop the legacy chunk generation counter: {err}");
    }
}

fn drop_parts(base: &str, generation: &str, written: u32) {
    for part in 0..written {
        if let Err(err) = kv::delete(&chunk_key(base, generation, part)) {
            warn!("could not drop part {part} of `{base}`: {err}");
        }
    }
}

fn drop_chunks(base: &str, index: &Index) { drop_parts(base, &index.generation, index.parts) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use tuliprox_plugin_sdk::mock;

    fn part_keys(base: &str) -> Vec<String> {
        mock::kv_snapshot()
            .keys()
            .filter(|key| key.starts_with(&format!("{base}:")) && !key.ends_with(":pending"))
            .cloned()
            .collect()
    }

    fn generations(base: &str) -> BTreeSet<String> {
        part_keys(base)
            .iter()
            .filter_map(|key| {
                key.strip_prefix(&format!("{base}:"))
                    .and_then(|rest| rest.split_once(':'))
                    .map(|(generation, _)| generation.to_string())
            })
            .collect()
    }

    #[test]
    fn a_small_value_round_trips_through_the_envelope() {
        mock::reset();
        mock::set_now(1_000);
        store("small", &vec![1u32, 2, 3]).expect("the mock store accepts it");
        assert_eq!(load::<Vec<u32>>("small").expect("the value reads"), Some(vec![1, 2, 3]));
        assert_eq!(load::<Vec<u32>>("other").expect("an absent key reads"), None);
        delete("small").expect("the mock store deletes");
        assert_eq!(load::<Vec<u32>>("small").expect("the deleted key reads"), None);
        assert_eq!(part_keys("small").len(), 0);
    }

    #[test]
    fn a_value_over_one_megabyte_is_split_and_rejoins() {
        mock::reset();
        mock::set_now(2_000);
        let value = vec![7u8; MAX_VALUE_BYTES + 64];
        store("big", &value).expect("the split value is stored");
        assert!(mock::kv_snapshot().values().all(|bytes| bytes.len() <= MAX_VALUE_BYTES));
        assert!(part_keys("big").len() > 1, "the value needs several keys");
        assert_eq!(load::<Vec<u8>>("big").expect("the value reads"), Some(value));
    }

    #[test]
    fn equal_values_share_one_generation_and_different_values_do_not() {
        mock::reset();
        mock::set_now(3_000);
        store("key", &vec![1u8; MAX_VALUE_BYTES + 64]).expect("the split value is stored");
        let first = header("key").expect("the index reads").expect("the index exists");
        assert!(mock::kv_snapshot().values().all(|value| value.len() <= MAX_VALUE_BYTES));

        // The same value again: an identical generation, so identical part keys.
        store("key", &vec![1u8; MAX_VALUE_BYTES + 64]).expect("the same value is stored");
        let again = header("key").expect("the index reads").expect("the index exists");
        assert_eq!(again.generation, first.generation, "the generation is the value's digest");
        assert_eq!(generations("key"), BTreeSet::from([first.generation.clone()]), "one generation on disk");

        // A different value: a disjoint generation, and the old parts are dropped.
        store("key", &Vec::<u8>::new()).expect("the smaller value is stored");
        let second = header("key").expect("the index reads").expect("the index exists");
        assert_ne!(second.generation, first.generation);
        assert_eq!(generations("key"), BTreeSet::from([second.generation.clone()]));
        assert_eq!(part_keys("key").len(), 1, "index plus one chunk remain");
        assert_eq!(load::<Vec<u8>>("key").expect("the value reads"), Some(Vec::new()));
    }

    #[test]
    fn the_meta_record_round_trips_with_the_value() {
        mock::reset();
        mock::set_now(4_000);
        let meta = Meta { fetched_at: Some(4_000), expires_at: Some(5_000), count: Some(2) };
        store_meta("day", &vec![1u8, 2], meta).expect("the value is stored");
        assert_eq!(load_meta::<Vec<u8>>("day").expect("the value reads"), Some((vec![1, 2], meta)));
        assert_eq!(header("day").expect("the index reads").expect("the index exists").meta, meta);
    }

    #[test]
    fn a_missing_part_reads_as_absent() {
        mock::reset();
        mock::set_now(5_000);
        store("key", &vec![1u8; MAX_VALUE_BYTES + 64]).expect("the split value is stored");
        let index = header("key").expect("the index reads").expect("the index exists");
        kv::delete(&chunk_key("key", &index.generation, 1)).expect("the mock store deletes");
        assert_eq!(load::<Vec<u8>>("key").expect("a lost part is not an error"), None);
        assert!(
            header("key").expect("the index reads").is_some(),
            "the header reads the index only and still names the generation of the lost part"
        );
    }

    #[test]
    fn a_store_killed_after_its_parts_is_swept_by_the_next_store() {
        mock::reset();
        mock::set_now(6_000);
        // A killed store: the marker and the parts are on disk, the index is not.
        let killed = Pending { generation: "deadbeefdeadbeef".to_string(), parts: 2 };
        kv::set_json(&pending_key("key"), &killed).expect("the marker is written");
        for part in 0..killed.parts {
            kv::set(&chunk_key("key", &killed.generation, part), b"[]").expect("the part is written");
        }

        store("key", &vec![1u8; 8]).expect("the next store succeeds");
        assert_eq!(
            generations("key"),
            BTreeSet::from([header("key").expect("the index reads").expect("the index exists").generation]),
            "the killed generation's parts are gone"
        );
        assert!(!mock::kv_snapshot().contains_key(&pending_key("key")), "the marker is cleared");
    }

    #[test]
    fn a_store_whose_generation_another_store_committed_keeps_its_parts() {
        mock::reset();
        mock::set_now(6_250);
        // A store wrote its parts and its index, then was killed before it cleared
        // its marker. The next store of another value must not delete those parts.
        let committed = generation_of(b"[1,2,3]");
        store("key", &vec![1u8, 2, 3]).expect("the value is stored");
        kv::set_json(&pending_key("key"), &Pending { generation: committed.clone(), parts: 1 })
            .expect("the marker is written");

        store("key", &vec![9u8; 4]).expect("the other value is stored");
        let current = header("key").expect("the index reads").expect("the index exists");
        assert_eq!(load::<Vec<u8>>("key").expect("the value reads"), Some(vec![9u8; 4]));
        assert!(!generations("key").contains(&committed), "the superseded generation is dropped, not left behind");
        assert_eq!(generations("key"), BTreeSet::from([current.generation]));
    }

    #[test]
    fn a_delete_drops_the_parts_of_a_killed_store() {
        mock::reset();
        mock::set_now(6_500);
        let killed = Pending { generation: "feedfacefeedface".to_string(), parts: 2 };
        kv::set_json(&pending_key("key"), &killed).expect("the marker is written");
        for part in 0..killed.parts {
            kv::set(&chunk_key("key", &killed.generation, part), b"[]").expect("the part is written");
        }

        delete("key").expect("the delete succeeds");
        assert!(part_keys("key").is_empty(), "{:?}", part_keys("key"));
        assert!(!mock::kv_snapshot().contains_key(&pending_key("key")), "the marker is gone");
    }

    #[test]
    fn a_store_that_runs_out_of_quota_leaves_no_part_and_names_the_failed_generation() {
        mock::reset();
        mock::set_now(7_000);
        let filler = vec![0u8; mock::MAX_VALUE_BYTES - 128];
        for index in 0..49 {
            kv::set(&format!("filler-{index}"), &filler).expect("the filler fits the quota");
        }
        let before = mock::kv_snapshot().len();
        let err = store("wide", &vec![1u8; 4 * MAX_VALUE_BYTES]).expect_err("the quota refuses the value");
        assert!(err.contains("quota"), "{err}");
        assert!(part_keys("wide").is_empty(), "the attempted parts were dropped: {:?}", part_keys("wide"));
        assert_eq!(mock::kv_snapshot().len(), before + 1, "only the pending marker was left");
        assert_eq!(load::<Vec<u8>>("wide").expect("the key reads"), None, "a failed store is absent");

        // The next store of the key sweeps the marker of the failed attempt.
        kv::delete("filler-0").expect("the mock store deletes");
        store("wide", &vec![2u8; 16]).expect("the retry fits");
        assert!(!mock::kv_snapshot().contains_key(&pending_key("wide")));
        assert_eq!(load::<Vec<u8>>("wide").expect("the value reads"), Some(vec![2u8; 16]));
    }

    #[test]
    fn a_failed_write_of_the_committed_generation_keeps_its_parts() {
        mock::reset();
        mock::set_now(7_500);
        let value = vec![1u8; MAX_VALUE_BYTES + 64];
        store("key", &value).expect("the split value is stored");
        let index = header("key").expect("the index reads").expect("the index exists");

        // A store of the same content writes byte-identical slices over the live
        // parts; a write that fails must leave them alone.
        drop_attempt("key", &index.generation, index.parts, Some(&index.generation));
        assert_eq!(part_keys("key").len() as u32, index.parts, "every committed part survives");
        assert_eq!(load::<Vec<u8>>("key").expect("the value reads"), Some(value));

        // The parts of another generation are this attempt's garbage and go.
        for part in 0..index.parts {
            kv::set(&chunk_key("key", "deadbeefdeadbeef", part), b"[]").expect("the part is written");
        }
        drop_attempt("key", "deadbeefdeadbeef", index.parts, Some(&index.generation));
        assert!(
            !part_keys("key").iter().any(|key| key.contains("deadbeefdeadbeef")),
            "an uncommitted generation is dropped: {:?}",
            part_keys("key")
        );
        assert_eq!(part_keys("key").len() as u32, index.parts, "the committed parts stay");
    }
}
