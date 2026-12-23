//! Results of online lookups in a B+Tree file.
//!
//! The background job writes a file, requests and index builds read it, and
//! nothing stays in memory. The files hold derived data only, so an unreadable
//! one is replaced by an empty one.

use log::error;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path};
use tuliprox_btree::{BPlusTree, BPlusTreeQuery, BPlusTreeUpdate};

/// Finished lookups that a job collects before it writes them.
pub(super) const WRITE_INTERVAL: usize = 20;
/// Failed lookups in a row that end a run, so an offline server does not
/// wait for the timeout of every name.
pub(super) const MAX_FAILURES_IN_A_ROW: usize = 5;

pub(super) trait LookupRecord: Serialize + for<'de> Deserialize<'de> + Clone + Send + 'static {
    /// Unix seconds of the lookup.
    fn updated_at(&self) -> i64;
}

/// Reads one record. Blocking. A read error is logged and reads as no data,
/// because lookups only extend an answer.
pub(super) fn read_record<V: LookupRecord>(path: &Path, key: &str) -> Option<V> {
    if !path.exists() {
        return None;
    }
    let read = BPlusTreeQuery::<String, V>::try_new(path)
        .and_then(|mut query| query.query(&key.to_string()).map_err(io::Error::other));
    read.unwrap_or_else(|err| {
        error!("Failed to read a lookup record from {}: {err}", path.display());
        None
    })
}

/// Reads every record. Blocking. A missing file reads as empty; any
/// other failure is an error, so a damaged part is not read as a
/// shorter list.
pub(super) fn read_all<V: LookupRecord>(path: &Path) -> io::Result<Vec<(String, V)>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut query = BPlusTreeQuery::<String, V>::try_new(path)?;
    let mut records = Vec::new();
    for record in query.iter() {
        records.push(record?);
    }
    Ok(records)
}

fn open_for_update<V: LookupRecord>(path: &Path) -> io::Result<BPlusTreeUpdate<String, V>> {
    if path.exists() {
        match BPlusTreeUpdate::try_new(path) {
            Ok(tree) => return Ok(tree),
            Err(err) => error!("The lookup records in {} are unreadable and start over: {err}", path.display()),
        }
    }
    BPlusTree::<String, V>::new().store(path)?;
    BPlusTreeUpdate::try_new(path)
}

fn stored_ages<V: LookupRecord>(path: &Path) -> io::Result<Vec<(String, i64)>> {
    let mut query = BPlusTreeQuery::<String, V>::try_new(path)?;
    let mut ages = Vec::new();
    for record in query.iter() {
        let (key, value) = record?;
        ages.push((key, value.updated_at()));
    }
    Ok(ages)
}

/// What a job has to do after [`take_stale`].
pub(super) struct StaleRecords<T> {
    /// Names without a fresh record.
    pub(super) lookups: Vec<(String, T)>,
    /// Keys of the dropped records.
    pub(super) gone: Vec<String>,
}

/// Compares the file with the library. `library` names every key that may keep
/// its record; a key with a value is looked up unless its record is younger
/// than `max_age`. Records of other keys are dropped with `drop_gone`.
pub(super) fn take_stale<V: LookupRecord, T>(
    path: &Path,
    mut library: BTreeMap<String, Option<T>>,
    now_secs: i64,
    max_age: i64,
    drop_gone: bool,
) -> io::Result<StaleRecords<T>> {
    let mut tree = open_for_update::<V>(path)?;
    let mut gone = Vec::new();
    let stored = match stored_ages::<V>(path) {
        Ok(stored) => stored,
        Err(err) => {
            // Without this a damaged part would fail every later run too.
            error!("The lookup records in {} are unreadable and start over: {err}", path.display());
            drop(tree);
            BPlusTree::<String, V>::new().store(path)?;
            tree = BPlusTreeUpdate::try_new(path)?;
            Vec::new()
        }
    };
    for (key, updated_at) in stored {
        if !library.contains_key(&key) {
            if drop_gone {
                gone.push(key);
            }
        } else if now_secs.saturating_sub(updated_at) < max_age {
            library.remove(&key);
        }
    }
    if !gone.is_empty() {
        tree.delete_batch(&gone.iter().collect::<Vec<_>>())?;
    }
    let lookups = library.into_iter().filter_map(|(key, value)| value.map(|value| (key, value))).collect();
    Ok(StaleRecords { lookups, gone })
}

pub(super) async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(task).await.map_err(io::Error::other)?
}

/// Writes the collected records and empties the list. Records whose commit landed count as written, also
/// when the cleanup behind it failed. The same error from opening the file belongs to an earlier batch,
/// and nothing of this one is stored then.
pub(super) async fn flush<V: LookupRecord>(path: &Path, records: &mut Vec<(String, V)>) -> io::Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let (path, records) = (path.to_path_buf(), std::mem::take(records));
    blocking(move || {
        let items: Vec<_> = records.iter().map(|(key, value)| (key, value)).collect();
        match open_for_update(&path)?.upsert_batch(&items) {
            Err(err) if !tuliprox_btree::committed_cleanup_pending(&err) => Err(err),
            _ => Ok(()),
        }
    })
    .await
}
