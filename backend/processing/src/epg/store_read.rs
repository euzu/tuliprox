//! Read-only access to published EPG stores for the API (status, explorer). Never contacts a source.

use super::epg_source_store_paths;
use shared::model::EpgChannel;
use std::{collections::HashMap, sync::Arc};
use tuliprox_core::{
    model::{ConfigInput, EpgSource},
    utils::FileLockManager,
};
use tuliprox_repository::epg_store::{EpgStorePaths, EpgStoreReader};

async fn open_store(epg_source: &EpgSource, input: &ConfigInput, storage_dir: &str) -> Option<EpgStorePaths> {
    let paths = epg_source_store_paths(epg_source, input, storage_dir).await.ok()?;
    paths.is_published().then_some(paths)
}

/// Every channel of the source's published store, with the source's time shift applied.
///
/// `None` when the source has no published store yet; callers fall back to the raw document.
pub async fn read_store_channels(
    file_locks: &FileLockManager,
    epg_source: &EpgSource,
    input: &ConfigInput,
    storage_dir: &str,
) -> Option<Vec<EpgChannel>> {
    let paths = open_store(epg_source, input, storage_dir).await?;
    let _store_lock = file_locks.read_lock(&paths.lock_path()).await;
    let time_shift = epg_source.time_shift_minutes;
    tokio::task::spawn_blocking(move || {
        let reader = EpgStoreReader::open(paths)?;
        let mut channels = Vec::new();
        match reader.for_each_channel(time_shift, |channel| channels.push(channel)) {
            Ok(()) => Some(channels),
            Err(err) => {
                log::debug!("Failed to read EPG store {}: {err}", reader.paths().dir.display());
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// The last programme stop per channel id of the source's published store, from the headers only.
pub async fn read_store_max_stops(
    file_locks: &FileLockManager,
    epg_source: &EpgSource,
    input: &ConfigInput,
    storage_dir: &str,
) -> Option<HashMap<Arc<str>, i64>> {
    let paths = open_store(epg_source, input, storage_dir).await?;
    let _store_lock = file_locks.read_lock(&paths.lock_path()).await;
    let shift = i64::from(epg_source.time_shift_minutes) * 60;
    tokio::task::spawn_blocking(move || {
        let reader = EpgStoreReader::open(paths)?;
        let mut max_stops = HashMap::new();
        let result = reader.for_each_header(|header| {
            if header.programme_count > 0 {
                max_stops.insert(header.id, header.max_stop.saturating_add(shift));
            }
        });
        result.ok().map(|()| max_stops)
    })
    .await
    .ok()
    .flatten()
}
