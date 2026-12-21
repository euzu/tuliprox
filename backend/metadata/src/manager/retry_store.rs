use super::{RetryDomain, RetryState, TaskKey, TaskRetryState};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

/// Serializes one database path for a whole read-merge-write cycle. The
/// registry lock is held only to clone the per-path lock; the per-path lock
/// itself covers the query, the merge and the update transaction, so a
/// concurrent writer cannot slip a fresh ignore between the read and the
/// write of a stale snapshot.
pub(super) fn metadata_retry_path_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let registry = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.entry(path.to_path_buf()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

use tuliprox_repository::{
    BPlusTree, BPlusTreeQuery, BPlusTreeUpdate, MetadataRetryDbKey, MetadataRetryDbValue, RetryStateDbValue,
};

fn metadata_retry_key_from_task_key(task_key: &TaskKey) -> MetadataRetryDbKey {
    match task_key {
        TaskKey::Vod(id) => MetadataRetryDbKey::VodId(*id),
        TaskKey::VodStr(id) => MetadataRetryDbKey::VodText(id.as_ref().to_owned()),
        TaskKey::Series(id) => MetadataRetryDbKey::SeriesId(*id),
        TaskKey::SeriesStr(id) => MetadataRetryDbKey::SeriesText(id.as_ref().to_owned()),
        TaskKey::Live(id) => MetadataRetryDbKey::LiveId(*id),
        TaskKey::LiveStr(id) => MetadataRetryDbKey::LiveText(id.as_ref().to_owned()),
        TaskKey::Stream { scope, id } => {
            MetadataRetryDbKey::Stream { scope: scope.as_ref().to_owned(), id: id.as_ref().to_owned() }
        }
    }
}

fn metadata_retry_key_into_task_key(value: MetadataRetryDbKey) -> TaskKey {
    match value {
        MetadataRetryDbKey::VodId(id) => TaskKey::Vod(id),
        MetadataRetryDbKey::VodText(id) => TaskKey::VodStr(Arc::from(id)),
        MetadataRetryDbKey::SeriesId(id) => TaskKey::Series(id),
        MetadataRetryDbKey::SeriesText(id) => TaskKey::SeriesStr(Arc::from(id)),
        MetadataRetryDbKey::LiveId(id) => TaskKey::Live(id),
        MetadataRetryDbKey::LiveText(id) => TaskKey::LiveStr(Arc::from(id)),
        MetadataRetryDbKey::Stream { scope, id } => TaskKey::Stream { scope: Arc::from(scope), id: Arc::from(id) },
    }
}

fn retry_state_db_from_retry_state(state: &RetryState) -> RetryStateDbValue {
    RetryStateDbValue {
        attempts: state.attempts,
        next_allowed_at_ts: state.next_allowed_at_ts,
        cooldown_until_ts: state.cooldown_until_ts,
        last_error: state.last_error.clone(),
        source_last_modified: state.source_last_modified,
        ignored_until_ts: state.ignored_until_ts,
    }
}

fn retry_state_db_into_retry_state(value: RetryStateDbValue) -> Option<RetryState> {
    if value.attempts == 0
        && value.next_allowed_at_ts <= 0
        && value.cooldown_until_ts.is_none()
        && value.source_last_modified.is_none()
        && value.ignored_until_ts.is_none()
    {
        return None;
    }
    Some(RetryState {
        attempts: value.attempts,
        next_allowed_at_ts: value.next_allowed_at_ts,
        cooldown_until_ts: value.cooldown_until_ts,
        last_error: value.last_error,
        source_last_modified: value.source_last_modified,
        ignored_until_ts: value.ignored_until_ts,
    })
}

fn metadata_retry_value_from_task_retry_state(state: &TaskRetryState, updated_at_ts: i64) -> MetadataRetryDbValue {
    MetadataRetryDbValue {
        resolve: state.resolve.as_ref().map(retry_state_db_from_retry_state),
        probe: state.probe.as_ref().map(retry_state_db_from_retry_state),
        tmdb: state.tmdb.as_ref().map(retry_state_db_from_retry_state),
        updated_at_ts,
    }
}

fn metadata_retry_value_into_task_retry_state(value: MetadataRetryDbValue) -> Option<TaskRetryState> {
    let mut state = TaskRetryState {
        resolve: value.resolve.and_then(retry_state_db_into_retry_state),
        probe: value.probe.and_then(retry_state_db_into_retry_state),
        tmdb: value.tmdb.and_then(retry_state_db_into_retry_state),
        updated_at_ts: value.updated_at_ts,
    };
    if state.is_empty() {
        return None;
    }
    if state.updated_at_ts <= 0 {
        state.updated_at_ts = state.max_domain_timestamp();
    }
    Some(state)
}

fn ensure_metadata_retry_db(path: &Path) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    let mut tree = BPlusTree::<MetadataRetryDbKey, MetadataRetryDbValue>::new();
    tree.store(path).map(|_| ())
}

pub(super) fn load_metadata_retry_states_from_disk(path: &Path) -> io::Result<HashMap<TaskKey, TaskRetryState>> {
    let path_lock = metadata_retry_path_lock(path);
    let _path_guard = path_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_metadata_retry_db(path)?;

    let mut result = HashMap::new();
    let mut stale_keys: Vec<MetadataRetryDbKey> = Vec::new();
    let mut query = BPlusTreeQuery::<MetadataRetryDbKey, MetadataRetryDbValue>::try_new(path)?;
    for entry in query.iter() {
        let (key, value) = entry?;
        if let Some(state) = metadata_retry_value_into_task_retry_state(value.clone()) {
            result.insert(metadata_retry_key_into_task_key(key), state);
        } else {
            stale_keys.push(key);
        }
    }
    drop(query);

    if !stale_keys.is_empty() {
        let delete_refs: Vec<&MetadataRetryDbKey> = stale_keys.iter().collect();
        let mut update = BPlusTreeUpdate::<MetadataRetryDbKey, MetadataRetryDbValue>::try_new_with_backoff(path)?;
        update
            .delete_batch(&delete_refs)
            .map_err(|e| io::Error::other(format!("cleanup metadata retry tombstones failed: {e}")))?;
    }

    Ok(result)
}

pub(super) fn persist_metadata_retry_state_to_disk(
    path: &Path,
    task_key: &TaskKey,
    state: Option<&TaskRetryState>,
) -> io::Result<()> {
    let path_lock = metadata_retry_path_lock(path);
    let _path_guard = path_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let db_key = metadata_retry_key_from_task_key(task_key);

    ensure_metadata_retry_db(path)?;

    // A queue ignore on disk outlives a worker snapshot taken before it was
    // written, so the active ignores of the stored record are kept.
    let now_ts = chrono::Utc::now().timestamp();
    let stored = {
        let mut query = BPlusTreeQuery::<MetadataRetryDbKey, MetadataRetryDbValue>::try_new(path)?;
        query
            .query_zero_copy(&db_key)
            .map_err(|e| io::Error::other(format!("read metadata retry state failed: {e}")))?
            .and_then(metadata_retry_value_into_task_retry_state)
    };
    let merged = merge_stored_ignores(state, stored.as_ref(), now_ts);
    let state = merged.as_ref().or(state);

    let mut update = BPlusTreeUpdate::<MetadataRetryDbKey, MetadataRetryDbValue>::try_new_with_backoff(path)?;
    if let Some(retry_state) = state {
        let value = metadata_retry_value_from_task_retry_state(retry_state, now_ts);
        update
            .upsert_batch(&[(&db_key, &value)])
            .map_err(|e| io::Error::other(format!("persist metadata retry state failed: {e}")))?;
    } else {
        update.delete(&db_key).map_err(|e| io::Error::other(format!("delete metadata retry state failed: {e}")))?;
    }
    Ok(())
}

/// Returns the state to write when the stored record holds an active ignore
/// that `state` lacks or has with an earlier deadline; `None` keeps `state`.
fn merge_stored_ignores(
    state: Option<&TaskRetryState>,
    stored: Option<&TaskRetryState>,
    now_ts: i64,
) -> Option<TaskRetryState> {
    let stored = stored?;
    let mut merged: Option<TaskRetryState> = None;
    for domain in [RetryDomain::Resolve, RetryDomain::Probe, RetryDomain::Tmdb] {
        let Some(stored_until) =
            stored.get(domain).and_then(|s| s.ignored_until_ts).filter(|until_ts| *until_ts > now_ts)
        else {
            continue;
        };
        let current_until = state.and_then(|s| s.get(domain)).and_then(|s| s.ignored_until_ts);
        if current_until.is_some_and(|until_ts| until_ts >= stored_until) {
            continue;
        }
        let bundle = merged.get_or_insert_with(|| state.cloned().unwrap_or_default());
        bundle.get_mut_or_insert(domain).ignored_until_ts = Some(stored_until);
        bundle.touch(now_ts);
    }
    merged
}

/// Persists a batch of queue ignores for one input. Point reads load only
/// the touched keys; one update handle writes them all. A read error aborts
/// the batch before any write, so sibling domains keep their stored state.
pub(super) fn persist_queue_ignores_to_disk(path: &Path, ignores: &[(TaskKey, RetryDomain, i64)]) -> io::Result<()> {
    let path_lock = metadata_retry_path_lock(path);
    let _path_guard = path_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure_metadata_retry_db(path)?;

    let mut bundles: HashMap<TaskKey, TaskRetryState> = HashMap::new();
    {
        let mut query = BPlusTreeQuery::<MetadataRetryDbKey, MetadataRetryDbValue>::try_new(path)?;
        for (task_key, _, _) in ignores {
            if bundles.contains_key(task_key) {
                continue;
            }
            let db_key = metadata_retry_key_from_task_key(task_key);
            let existing = query
                .query_zero_copy(&db_key)
                .map_err(|e| io::Error::other(format!("read queue ignore state failed: {e}")))?;
            bundles.insert(
                task_key.clone(),
                existing.and_then(metadata_retry_value_into_task_retry_state).unwrap_or_default(),
            );
        }
    }

    let now_ts = chrono::Utc::now().timestamp();
    for (task_key, domain, until_ts) in ignores {
        let bundle = bundles.entry(task_key.clone()).or_default();
        bundle.get_mut_or_insert(*domain).ignored_until_ts = Some(*until_ts);
        bundle.touch(now_ts);
    }

    let prepared: Vec<(MetadataRetryDbKey, MetadataRetryDbValue)> = bundles
        .iter()
        .map(|(task_key, bundle)| {
            (metadata_retry_key_from_task_key(task_key), metadata_retry_value_from_task_retry_state(bundle, now_ts))
        })
        .collect();
    let refs: Vec<(&MetadataRetryDbKey, &MetadataRetryDbValue)> =
        prepared.iter().map(|(key, value)| (key, value)).collect();

    let mut update = BPlusTreeUpdate::<MetadataRetryDbKey, MetadataRetryDbValue>::try_new_with_backoff(path)?;
    update.upsert_batch(&refs).map_err(|e| io::Error::other(format!("persist queue ignores failed: {e}")))?;
    Ok(())
}
