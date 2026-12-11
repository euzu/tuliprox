#[cfg(test)]
use super::publication::TargetCacheReloadStage;
use super::{publication::TargetPersistenceMode, PlaylistM3uStorage, PlaylistXtreamStorage, TargetPlaylistStorage};
use crate::{
    get_file_path_for_db_index, get_target_id_mapping_file, get_target_storage_path, m3u_get_file_path_for_db,
    xtream_get_file_path, xtream_get_storage_path, BPlusTree, TargetIdMapping, VirtualIdRecord,
};
use log::{debug, warn};
use shared::{
    error::TuliproxError,
    model::{M3uPlaylistItem, PlaylistGroup, VirtualId, XtreamCluster, XtreamPlaylistItem},
};
use std::path::{Path, PathBuf};
use tuliprox_core::{
    model::{AppConfig, ConfigTarget, TargetOutput},
    utils,
};

/// Ordinary and replacement publishers hold the mapping write lock from before their first
/// target write through the cache swap. Readers that need a completed publication enter here
/// before taking any playlist, cache or EPG guard. No mapping records need to be read.
pub(crate) async fn read_target_publication(
    app: &AppConfig,
    target: &ConfigTarget,
) -> Result<utils::FileReadGuard, TuliproxError> {
    let path = get_target_storage_path(&app.config.load(), &target.name)
        .ok_or_else(|| TuliproxError::RepositoryPlaylist(format!("No storage path for target {}", target.name)))?;
    Ok(app.file_locks.read_lock(&get_target_id_mapping_file(&path)).await)
}

// A mapping write for an individual catch-up ID is not a target publication. The guide
// reader observes only playlist publications, including the interval before the cache swap.
pub(super) fn guide_publication_path(target_path: &Path) -> PathBuf { target_path.join(".guide-publication") }

pub(crate) async fn observe_guide_publication(
    app: &AppConfig,
    target: &ConfigTarget,
) -> Result<utils::FileReadVersion, TuliproxError> {
    let path = get_target_storage_path(&app.config.load(), &target.name)
        .ok_or_else(|| TuliproxError::RepositoryPlaylist(format!("No storage path for target {}", target.name)))?;
    Ok(app.file_locks.observe_writes(&guide_publication_path(&path)).await)
}

pub async fn get_target_id_mapping(
    cfg: &AppConfig,
    target_path: &Path,
    use_memory_cache: bool,
) -> Result<(TargetIdMapping, utils::FileWriteGuard), TuliproxError> {
    let target_id_mapping_file = get_target_id_mapping_file(target_path);
    let file_lock = cfg.file_locks.write_lock(&target_id_mapping_file).await;
    let mapping_path = target_id_mapping_file.clone();
    tokio::task::spawn_blocking(move || {
        let mapping = TargetIdMapping::new(&mapping_path, use_memory_cache)?;
        Ok((mapping, file_lock))
    })
    .await
    .map_err(|err| TuliproxError::Config(format!("spawn_blocking failed while creating TargetIdMapping: {err}")))?
}

async fn load_target_id_mapping_as_tree(
    target_path: &Path,
    target: &ConfigTarget,
) -> Result<BPlusTree<VirtualId, VirtualIdRecord>, TuliproxError> {
    let target_id_mapping_file = get_target_id_mapping_file(target_path);

    // Move B+Tree load to spawn_blocking to avoid blocking tokio runtime
    let path_clone = target_id_mapping_file.clone();
    let target_name = target.name.clone();
    tokio::task::spawn_blocking(move || BPlusTree::<VirtualId, VirtualIdRecord>::load(&path_clone))
        .await
        .map_err(|e| TuliproxError::Config(format!("Blocking task failed: {e}")))?
        .map_err(|err| TuliproxError::Config(format!("Could not find path for target {target_name} err:{err}")))
}

type XtreamTreeAndOrder = (BPlusTree<u32, XtreamPlaylistItem>, Vec<(u32, u32)>);

fn read_tree_and_order(
    path: &Path,
    index_path: &Path,
    cluster: XtreamCluster,
) -> Result<XtreamTreeAndOrder, TuliproxError> {
    let mut tree = BPlusTree::new();
    crate::visit_xtream_cluster_entries(path, index_path, cluster, |key, item| {
        tree.insert(key, item);
        true
    })?;
    let order = PlaylistXtreamStorage::build_cluster_order(cluster, &tree);
    Ok((tree, order))
}

async fn load_xtream_playlist_as_tree(
    app_config: &AppConfig,
    storage_path: &Path,
    cluster: XtreamCluster,
) -> Result<(BPlusTree<u32, XtreamPlaylistItem>, Vec<(u32, u32)>), TuliproxError> {
    let xtream_path = xtream_get_file_path(storage_path, cluster);
    let index_path = get_file_path_for_db_index(&xtream_path);
    let file_lock = app_config.file_locks.read_lock(&xtream_path).await;
    // Move B+Tree query and iteration to spawn_blocking to avoid blocking tokio runtime
    let path_clone = xtream_path.clone();
    match tokio::task::spawn_blocking(move || {
        let _guard = file_lock;
        if !path_clone.exists() {
            debug!("No xtream {cluster} storage at {}, serving empty playlist", path_clone.display());
            return Ok((BPlusTree::new(), Vec::new()));
        }
        read_tree_and_order(&path_clone, &index_path, cluster)
    })
    .await
    {
        Ok(Ok((tree, order))) => Ok((tree, order)),
        Ok(Err(err)) => Err(TuliproxError::RepositoryXtream(format!(
            "Failed to load xtream {cluster} storage {}: {err}",
            xtream_path.display()
        ))),
        Err(join_err) => Err(TuliproxError::RepositoryXtream(format!(
            "Failed to join xtream {cluster} storage load task {}: {join_err}",
            xtream_path.display()
        ))),
    }
}

pub async fn load_xtream_target_storage(
    app_config: &AppConfig,
    target: &ConfigTarget,
) -> Result<PlaylistXtreamStorage, TuliproxError> {
    let config = app_config.config.load();

    let storage_path = xtream_get_storage_path(&config, target.name.as_str()).ok_or_else(|| {
        TuliproxError::Config(format!("Could not find path for target {} xtream output", target.name))
    })?;

    let (live, live_order) = load_xtream_playlist_as_tree(app_config, &storage_path, XtreamCluster::Live).await?;
    let (vod, vod_order) = load_xtream_playlist_as_tree(app_config, &storage_path, XtreamCluster::Video).await?;
    let (series, series_order) = load_xtream_playlist_as_tree(app_config, &storage_path, XtreamCluster::Series).await?;

    Ok(PlaylistXtreamStorage { live, live_order, vod, vod_order, series, series_order })
}

pub async fn load_m3u_target_storage(
    app_config: &AppConfig,
    target: &ConfigTarget,
) -> Result<PlaylistM3uStorage, TuliproxError> {
    let config = app_config.config.load();
    let target_path = get_target_storage_path(&config, target.name.as_str())
        .ok_or_else(|| TuliproxError::Config(format!("Could not find path for target {}", target.name)))?;

    let m3u_path = m3u_get_file_path_for_db(&target_path);
    let file_lock = app_config.file_locks.read_lock(&m3u_path).await;

    let path_clone = m3u_path.clone();
    match tokio::task::spawn_blocking(move || {
        let _guard = file_lock;
        BPlusTree::<u32, M3uPlaylistItem>::load(&path_clone)
    })
    .await
    {
        Ok(Ok(tree)) => Ok(tree),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            debug!("No m3u storage at {}, serving empty playlist", m3u_path.display());
            Ok(BPlusTree::new())
        }
        Ok(Err(err)) => {
            Err(TuliproxError::RepositoryM3u(format!("Failed to load m3u storage {}: {err}", m3u_path.display())))
        }
        Err(join_err) => Err(TuliproxError::RepositoryM3u(format!(
            "Failed to join m3u storage load task {}: {join_err}",
            m3u_path.display()
        ))),
    }
}

fn target_cache_reload_error(target: &ConfigTarget, component: &str, error: impl std::fmt::Display) -> TuliproxError {
    TuliproxError::RepositoryPlaylist(format!(
        "Target '{}' was persisted but its {component} could not be reloaded into the memory cache: {error}",
        target.name
    ))
}

/// Load the cache while the caller holds the target's mapping write lock.
pub(super) async fn load_target_memory_cache_snapshot(
    app_config: &AppConfig,
    target_path: &Path,
    target: &ConfigTarget,
    mode: TargetPersistenceMode,
) -> Result<TargetPlaylistStorage, TuliproxError> {
    #[cfg(not(test))]
    let _ = mode;

    #[cfg(test)]
    if let TargetPersistenceMode::PauseBeforeCacheReload(barrier) = &mode {
        barrier.wait().await;
        barrier.wait().await;
    }
    #[cfg(test)]
    if matches!(mode, TargetPersistenceMode::FailCacheReloadAt(TargetCacheReloadStage::IdMapping)) {
        return Err(target_cache_reload_error(target, "ID mapping", "injected reload failure"));
    }
    let id_mapping = load_target_id_mapping_as_tree(target_path, target)
        .await
        .map_err(|error| target_cache_reload_error(target, "ID mapping", error))?;

    let xtream = if target.output.iter().any(|output| matches!(output, TargetOutput::Xtream(_))) {
        #[cfg(test)]
        if matches!(mode, TargetPersistenceMode::FailCacheReloadAt(TargetCacheReloadStage::XtreamStorage)) {
            return Err(target_cache_reload_error(target, "Xtream storage", "injected reload failure"));
        }
        Some(
            load_xtream_target_storage(app_config, target)
                .await
                .map_err(|error| target_cache_reload_error(target, "Xtream storage", error))?,
        )
    } else {
        None
    };

    let m3u = if target.output.iter().any(|output| matches!(output, TargetOutput::M3u(_))) {
        Some(
            load_m3u_target_storage(app_config, target)
                .await
                .map_err(|error| target_cache_reload_error(target, "M3U storage", error))?,
        )
    } else {
        None
    };

    Ok(TargetPlaylistStorage { xtream, m3u, id_mapping: Some(id_mapping) })
}

pub(super) async fn publish_all_cluster_catalogs(
    app_config: &AppConfig,
    storage_path: &Path,
    input_name: &str,
    persisted_playlist: Vec<PlaylistGroup>,
) -> (Vec<PlaylistGroup>, Option<TuliproxError>) {
    let mut live_groups = Vec::new();
    let mut vod_groups = Vec::new();
    let mut series_groups = Vec::new();
    for group in &persisted_playlist {
        match group.xtream_cluster {
            XtreamCluster::Live => live_groups.push(group.title.to_string()),
            XtreamCluster::Video => vod_groups.push(group.title.to_string()),
            XtreamCluster::Series => series_groups.push(group.title.to_string()),
        }
    }
    for (cluster, groups) in
        [(XtreamCluster::Live, live_groups), (XtreamCluster::Video, vod_groups), (XtreamCluster::Series, series_groups)]
    {
        if let Err(publish_err) =
            crate::publish_raw_group_catalog(storage_path, input_name, cluster, groups, &app_config.file_locks).await
        {
            warn!(
                "Playlist data for input '{input_name}' was persisted, but publishing its raw group catalog for cluster {cluster:?} failed: {publish_err}"
            );
        }
    }
    (persisted_playlist, None)
}
