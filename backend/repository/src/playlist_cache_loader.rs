//! Loads persisted playlists into the in-memory cache.
//!
//! These two functions read a target's stored playlist and write it into
//! `PlaylistStorageState`. They used to take `AppState` and reach it through
//! `AppState::cache_playlist`, which is what kept them out of this crate; taking
//! the cache directly puts them beside both halves of what they do.

use crate::{
    load_m3u_target_storage, load_xtream_target_storage,
    playlist_mem_cache::{PlaylistStorage, PlaylistStorageState},
};
use log::{info, warn};
use shared::error::TuliproxError;
use std::sync::Arc;
use tuliprox_core::model::{AppConfig, ConfigTarget, TargetOutput};

pub async fn load_playlists_into_memory_cache(
    app_config: &AppConfig,
    playlists: &PlaylistStorageState,
) -> Result<(), TuliproxError> {
    for sources in &app_config.sources.load().sources {
        for target in &sources.targets {
            load_target_into_memory_cache(app_config, playlists, target).await;
        }
    }
    Ok(())
}

pub async fn load_target_into_memory_cache(
    app_config: &AppConfig,
    playlists: &PlaylistStorageState,
    target: &Arc<ConfigTarget>,
) {
    if !target.use_memory_cache {
        return;
    }
    // A startup/config reload must not install a snapshot read before a concurrent target
    // publication. Keep the read guard from the first file read through the cache insert.
    let _publication = match crate::playlist_repository::read_target_publication(app_config, target).await {
        Ok(guard) => guard,
        Err(err) => {
            warn!("Cannot load target {} into memory cache: {err}", target.name);
            return;
        }
    };
    info!("Loading target {} into memory cache", target.name);
    for output in &target.output {
        let storage = match output {
            TargetOutput::Xtream(_) => load_xtream_target_storage(app_config, target)
                .await
                .map(|storage| PlaylistStorage::XtreamPlaylist(Box::new(storage))),
            TargetOutput::M3u(_) => load_m3u_target_storage(app_config, target)
                .await
                .map(|storage| PlaylistStorage::M3uPlaylist(Box::new(storage))),
            _ => continue,
        };
        if let Ok(storage) = storage {
            playlists.cache_playlist(&target.name, storage).await;
        }
    }
}
