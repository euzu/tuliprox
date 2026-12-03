use crate::{
    build_epg_group_index, epg_group_index_remove, epg_group_index_store,
    error_macros::{cant_open_result, cant_query_result},
    m3u_get_epg_file_path_for_target, xtream_get_epg_file_path_for_target, xtream_get_storage_path,
    xtream_repository::target_publish::{write_target_staging, TargetFileReplacement},
    BPlusTree, BPlusTreeQuery,
};
use shared::{
    error::TuliproxError,
    model::{ClusterFlags, EpgChannel, EpgOutputOptions, PlaylistGroup},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task;
use tuliprox_core::{
    model::{Config, ConfigTarget, Epg, TargetOutput},
    utils::{canonicalize_output_epg_id, debug_if_enabled, EpgIdOutputCase, FileLockManager},
};

mod guide_publication;
use guide_publication::{project_guide_for_output, retained_video_db_for_refresh};

pub const XML_PREAMBLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<!DOCTYPE tv SYSTEM "xmltv.dtd">
"#;

// Due to a bug in quick_xml we cannot write the DOCTYPE via event; quotes are escaped and the XML becomes invalid.
// Keep the manual header/doctype write workaround below.
//
// // XML Header via events (DO NOT USE, kept for documentation):
// writer.write_event_async(quick_xml::events::Event::Decl(quick_xml::events::BytesDecl::new("1.0", Some("utf-8"), None)))
//     .await.map_err(|e| TuliproxError::RepositoryEpg(format!("failed to write XML header: {}", e)))?;
//
// // DOCTYPE via events (DO NOT USE):
// writer.write_event_async(quick_xml::events::Event::DocType(quick_xml::events::BytesText::new(r#"tv SYSTEM "xmltv.dtd""#)))
//     .await.map_err(|e| TuliproxError::RepositoryEpg(format!("failed to write doctype: {}", e)))?;
type EpgRenameMap = HashMap<Arc<str>, Arc<str>>;
type EpgOrderMap = HashMap<Arc<str>, u64>;
type EpgMaps = (EpgRenameMap, EpgOrderMap);

/// Keeps the source ordinal as the primary order while traversal order makes equal or synthesized ordinals unique.
fn epg_order_rank(source_ordinal: u32, traversal_ordinal: u32) -> u64 {
    let ordinal = if source_ordinal > 0 { source_ordinal } else { traversal_ordinal };
    (u64::from(ordinal) << u32::BITS) | u64::from(traversal_ordinal)
}

/// A channel is written to the target EPG db only when it has programmes.
fn is_written_epg_channel(channel: &EpgChannel) -> bool { !channel.programmes.is_empty() }

/// Canonical keys `epg_write_file` writes for `epg`, or `None` when it writes nothing.
fn epg_written_keys(epg: &Epg, output_case: EpgIdOutputCase) -> Option<HashSet<Arc<str>>> {
    if epg.children.is_empty() {
        return None;
    }
    Some(
        epg.children
            .iter()
            .filter(|channel| is_written_epg_channel(channel))
            .map(|channel| canonicalize_output_epg_id(&channel.id, output_case))
            .collect(),
    )
}

pub fn epg_write_file<S: std::hash::BuildHasher>(
    target_name: &str,
    epg: &Epg,
    path: &Path,
    rename_map: &HashMap<Arc<str>, Arc<str>, S>,
    order_map: Option<&HashMap<Arc<str>, u64, S>>,
    epg_output: &EpgOutputOptions,
) -> Result<(), TuliproxError> {
    if epg.children.is_empty() {
        return Ok(());
    }

    let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
    let output_case = EpgIdOutputCase::from_lowercase(epg_output.lowercase_ids);
    for channel in &epg.children {
        if !is_written_epg_channel(channel) {
            continue;
        }

        let mut chan = (**channel).clone();
        let output_id = canonicalize_output_epg_id(&chan.id, output_case);
        if let Some(title) = rename_map.get(&output_id) {
            chan.title = Some(Arc::clone(title));
        }

        chan.id = Arc::clone(&output_id);
        chan.programmes.sort_by_key(|programme| programme.start);
        tree.insert(output_id, chan);
    }

    let result = if let Some(order) = order_map {
        tree.store_with_index(path, |chan| order.get(&chan.id).copied().unwrap_or(u64::MAX))
    } else {
        tree.store(path)
    };

    result.map_err(|err| {
        TuliproxError::RepositoryEpg(format!(
            "Failed to write epg for target {}: {} - {err}",
            target_name,
            path.display()
        ))
    })?;

    debug_if_enabled!("Epg for target {} written to {}", target_name, path.display());
    Ok(())
}

fn build_epg_maps(playlist: Option<&[PlaylistGroup]>, output_case: EpgIdOutputCase) -> EpgMaps {
    let estimated_len = playlist.map_or(0, |groups| groups.iter().map(|g| g.channels.len()).sum());
    let mut rename_map = HashMap::with_capacity(estimated_len);
    let mut order_map = HashMap::with_capacity(estimated_len);
    let mut sequential_ordinal = 0u32;
    if let Some(pl) = playlist {
        for group in pl {
            for channel in &group.channels {
                sequential_ordinal += 1;
                let rank = epg_order_rank(channel.header.source_ordinal, sequential_ordinal);
                if let Some(epg_id) = &channel.header.epg_channel_id {
                    if !epg_id.is_empty() {
                        let output_id = canonicalize_output_epg_id(epg_id, output_case);
                        match output_case {
                            // Preserve the legacy exact-key last-match behavior when the feature is disabled.
                            EpgIdOutputCase::Preserve => {
                                rename_map.insert(Arc::clone(&output_id), Arc::clone(&channel.header.name));
                            }
                            // Canonical collisions use playlist traversal order: the first entry wins.
                            EpgIdOutputCase::LowercaseAscii => {
                                rename_map
                                    .entry(Arc::clone(&output_id))
                                    .or_insert_with(|| Arc::clone(&channel.header.name));
                            }
                        }
                        order_map
                            .entry(output_id)
                            .and_modify(|current: &mut u64| *current = (*current).min(rank))
                            .or_insert(rank);
                    }
                }
            }
        }
    }
    (rename_map, order_map)
}

#[cfg(test)]
fn build_epg_rename_map(
    playlist: Option<&[PlaylistGroup]>,
    output_case: EpgIdOutputCase,
) -> HashMap<Arc<str>, Arc<str>> {
    build_epg_maps(playlist, output_case).0
}

/// Writes the EPG db (and group index) of one target output.
///
/// The write holds the file write lock of the EPG db: readers take the matching read lock, and the
/// fair lock queue keeps a steady stream of readers from delaying the write indefinitely. Callers
/// must not hold a read or write lock of the same EPG path.
pub async fn epg_write_for_target(
    cfg: &Config,
    file_locks: &FileLockManager,
    target: &ConfigTarget,
    target_path: &Path,
    epg: Option<&Epg>,
    output: &TargetOutput,
    playlist: Option<&[PlaylistGroup]>,
) -> Result<(), TuliproxError> {
    epg_write_for_target_tracked(
        cfg,
        file_locks,
        target,
        target_path,
        epg,
        output,
        playlist,
        ClusterFlags::empty(),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn epg_write_for_target_tracked(
    cfg: &Config,
    file_locks: &FileLockManager,
    target: &ConfigTarget,
    target_path: &Path,
    epg: Option<&Epg>,
    output: &TargetOutput,
    playlist: Option<&[PlaylistGroup]>,
    replace_empty_clusters: ClusterFlags,
    publication: Option<&crate::playlist_repository::OrdinaryPublication>,
) -> Result<(), TuliproxError> {
    if !output.target_type().supports_epg() {
        // Formats without EPG support are skipped here via the shared capability
        // table rather than a silent empty match arm.
        return Ok(());
    }
    if let Some(epg_data) = epg {
        let epg_output =
            target.options.as_ref().map_or_else(EpgOutputOptions::default, |options| options.epg_output.clone());
        let output_case = EpgIdOutputCase::from_lowercase(epg_output.lowercase_ids);
        let (rename_map, order_map) = build_epg_maps(playlist, output_case);
        let (epg_path, retained_video) = match output {
            TargetOutput::Xtream(_) => match xtream_get_storage_path(cfg, &target.name) {
                Some(path) => (
                    xtream_get_epg_file_path_for_target(&path),
                    retained_video_db_for_refresh(file_locks, &path, replace_empty_clusters),
                ),
                None => {
                    return Err(TuliproxError::RepositoryEpg(format!(
                        "failed to write epg for target: {}, storage path not found",
                        target.name
                    )))
                }
            },
            TargetOutput::M3u(_) => (m3u_get_epg_file_path_for_target(target_path), None),
            TargetOutput::Strm(_) | TargetOutput::HdHomeRun(_) | TargetOutput::Plugin(_) => return Ok(()),
        };
        debug_if_enabled!("writing {} epg to {}", output.target_type(), epg_path.display());
        // The group index is small and built from the borrowed playlist here, so the playlist is
        // not cloned into the blocking task. It is only written together with the EPG db.
        let group_index = playlist
            .zip(epg_written_keys(epg_data, output_case))
            .map(|(playlist, keys)| build_epg_group_index(playlist, &keys, output_case));
        let target_name = target.name.clone();
        let target_name_err = target_name.clone();
        let epg_data = project_guide_for_output(
            epg_data,
            target,
            output.target_type(),
            playlist.unwrap_or_default(),
            retained_video,
        )
        .await?;
        // Acquired before the blocking task so the wait does not occupy a blocking thread; the guard
        // moves into the task and is released only after the db and its index are written.
        let file_lock = file_locks.write_lock(&epg_path).await;
        crate::playlist_repository::OrdinaryPublication::begin(publication)?;
        tokio::task::spawn_blocking(move || {
            let _guard = file_lock;
            // The old index goes before the EPG db is replaced and the new one is published after
            // it, so a failure at any step leaves no index rather than one of another EPG db.
            // Readers treat a missing index as "not built yet". An empty EPG keeps the old db.
            if !epg_data.children.is_empty() {
                epg_group_index_remove(&epg_path)?;
            }
            epg_write_file(&target_name, &epg_data, &epg_path, &rename_map, Some(&order_map), &epg_output)?;
            if let Some(group_index) = group_index {
                epg_group_index_store(group_index, &epg_path)?;
            }
            Ok::<_, TuliproxError>(())
        })
        .await
        .map_err(|err| {
            TuliproxError::RepositoryEpg(format!("Failed to write epg for target {target_name_err}: {err}"))
        })??;
    }
    Ok(())
}

/// Stages one guide and both group trees for a whole-target publication.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stage_replacement_epg(
    target: &ConfigTarget,
    output: &TargetOutput,
    epg: &Epg,
    playlist: &[PlaylistGroup],
    database: PathBuf,
    group_index: PathBuf,
    group_channels: PathBuf,
    artifacts: Vec<TargetFileReplacement>,
) -> Result<Vec<TargetFileReplacement>, TuliproxError> {
    let options = target.options.as_ref().map_or_else(EpgOutputOptions::default, |options| options.epg_output.clone());
    let output_case = EpgIdOutputCase::from_lowercase(options.lowercase_ids);
    let (rename, order) = build_epg_maps(Some(playlist), output_case);
    let keys = epg_written_keys(epg, output_case).unwrap_or_default();
    let (mut groups, mut channels) = build_epg_group_index(playlist, &keys, output_case);
    let target_name = target.name.clone();
    let epg = project_guide_for_output(epg, target, output.target_type(), playlist, None).await?;
    let (artifacts, ()) = write_target_staging(artifacts, move || {
        epg_write_file(&target_name, &epg, &database, &rename, Some(&order), &options)?;
        groups.store(&group_index).and_then(|_| channels.store(&group_channels)).map_err(|error| {
            TuliproxError::RepositoryEpg(format!("Failed to stage EPG group index for target '{target_name}': {error}"))
        })?;
        Ok(())
    })
    .await?;
    Ok(artifacts)
}

/// Queries one EPG channel by its exact target-storage key, without folding the key's case.
pub async fn epg_query_channel_by_storage_key(
    file_locks: &FileLockManager,
    epg_path: &Path,
    storage_key: &Arc<str>,
) -> Result<Option<EpgChannel>, TuliproxError> {
    let mut rows = epg_query_channels_by_storage_key(file_locks, epg_path, vec![Arc::clone(storage_key)]).await?;
    Ok(rows.pop().and_then(|(_, channel)| channel))
}

/// Queries EPG channels by exact target-storage keys.
///
/// Callers must prepare each key according to the target's configured output case. Results preserve
/// the order of `storage_keys` and contain `None` for missing keys. An unreadable row fails the batch.
pub async fn epg_query_channels_by_storage_key(
    file_locks: &FileLockManager,
    epg_path: &Path,
    storage_keys: Vec<Arc<str>>,
) -> Result<Vec<(Arc<str>, Option<EpgChannel>)>, TuliproxError> {
    map_epg_channels_by_storage_key(file_locks, epg_path, storage_keys, |key, result| {
        result.map(|channel| (key, channel))
    })
    .await
}

type EpgChannelQueryResult = Result<Option<EpgChannel>, TuliproxError>;

/// Reports missing and unreadable rows per key. A failure to open the database still fails the batch.
pub(crate) async fn epg_query_channel_results_by_storage_key(
    file_locks: &FileLockManager,
    epg_path: &Path,
    storage_keys: Vec<Arc<str>>,
) -> Result<Vec<(Arc<str>, EpgChannelQueryResult)>, TuliproxError> {
    map_epg_channels_by_storage_key(file_locks, epg_path, storage_keys, |key, result| Ok((key, result))).await
}

async fn map_epg_channels_by_storage_key<T: Send + 'static>(
    file_locks: &FileLockManager,
    epg_path: &Path,
    storage_keys: Vec<Arc<str>>,
    map_row: impl Fn(Arc<str>, EpgChannelQueryResult) -> Result<T, TuliproxError> + Send + 'static,
) -> Result<Vec<T>, TuliproxError> {
    let file_lock = file_locks.read_lock(epg_path).await;
    let epg_path = epg_path.to_path_buf();

    task::spawn_blocking(move || {
        let _guard = file_lock;
        let mut query = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&epg_path)
            .map_err(|e| cant_open_result!(RepositoryEpg, "epg", &epg_path, e))?;

        storage_keys
            .into_iter()
            .map(|storage_key| {
                let result =
                    query.query(&storage_key).map_err(|e| cant_query_result!(RepositoryEpg, "epg", &epg_path, e));
                map_row(storage_key, result)
            })
            .collect()
    })
    .await
    .map_err(|e| TuliproxError::RepositoryEpg(format!("epg query task panicked: {e}")))?
}

/// Every channel of the target's published guide (the first EPG-capable output), with programme channel ids
/// restored. Empty when the target has no published guide.
pub async fn read_target_epg_channels(
    cfg: &Config,
    file_locks: &FileLockManager,
    target: &ConfigTarget,
) -> Result<Vec<EpgChannel>, TuliproxError> {
    let path = if target.output.iter().any(|output| matches!(output, TargetOutput::Xtream(_))) {
        xtream_get_storage_path(cfg, &target.name).map(|path| xtream_get_epg_file_path_for_target(&path))
    } else if target.output.iter().any(|output| matches!(output, TargetOutput::M3u(_))) {
        crate::get_target_storage_path(cfg, &target.name).map(|path| m3u_get_epg_file_path_for_target(&path))
    } else {
        None
    };
    let Some(path) = path.filter(|path| path.is_file()) else { return Ok(Vec::new()) };
    let _read_lock = file_locks.read_lock(&path).await;
    task::spawn_blocking(move || {
        let mut tree = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&path)
            .map_err(|err| TuliproxError::RepositoryEpg(format!("Failed to open {}: {err}", path.display())))?;
        let mut channels = Vec::new();
        for entry in tree.iter() {
            let (_, mut channel) = entry
                .map_err(|err| TuliproxError::RepositoryEpg(format!("Failed to read {}: {err}", path.display())))?;
            let id = Arc::clone(&channel.id);
            for programme in &mut channel.programmes {
                programme.set_transient_channel_id(Arc::clone(&id));
            }
            channels.push(channel);
        }
        Ok(channels)
    })
    .await
    .map_err(|err| TuliproxError::RepositoryEpg(format!("EPG read task failed: {err}")))?
}

/// Outcome of a guide-only target commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetEpgCommit {
    /// The guide of every EPG-capable output was replaced.
    Committed,
    /// A playlist publication happened after `expected_generation` was read; nothing was written.
    Stale { current_generation: u64 },
}

/// A guide match a standalone EPG update found for a live channel published without an EPG id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveEpgIdPatch {
    pub virtual_id: u32,
    pub epg_channel_id: Arc<str>,
}

/// Replaces only the guide (`epg.db` + group index) of every EPG-capable output of `target`, and fills in the
/// EPG id of published live channels that had none (`live_patches`).
///
/// Used by standalone EPG updates. Runs under the target commit lock and only when the target's publication
/// generation still equals `expected_generation`, so a guide built from channels a newer playlist publication
/// has replaced is never committed. `playlist` is the target's persisted live view (already carrying the
/// patches), used for channel titles, ordering, the group index and catchup projection. A patch never replaces
/// an existing EPG id.
#[allow(clippy::too_many_arguments)]
pub async fn persist_target_epg_only(
    cfg: &Config,
    file_locks: &FileLockManager,
    target: &ConfigTarget,
    epg: &Epg,
    playlist: &[PlaylistGroup],
    live_patches: &[LiveEpgIdPatch],
    playlist_state: Option<&crate::PlaylistStorageState>,
    expected_generation: u64,
) -> Result<TargetEpgCommit, TuliproxError> {
    let target_path = crate::ensure_target_storage_path(cfg, &target.name).await?;
    let _commit_lock = crate::target_publication::acquire_target_commit_lock(file_locks, &target_path).await;
    let current_generation = crate::target_publication::read_target_publication_generation(&target_path);
    if current_generation != expected_generation {
        return Ok(TargetEpgCommit::Stale { current_generation });
    }
    if !live_patches.is_empty() {
        apply_live_epg_id_patches(cfg, file_locks, target, &target_path, live_patches, playlist_state).await?;
    }
    for output in &target.output {
        epg_write_for_target(cfg, file_locks, target, &target_path, Some(epg), output, Some(playlist)).await?;
    }
    Ok(TargetEpgCommit::Committed)
}

/// Writes the EPG ids of `patches` into the target's published live databases (Xtream and M3U views), the
/// memory cache, and drops the `HDHomeRun` guide-number index, whose numbers derive from EPG ids (readers fall
/// back to the playlist scan until the next publication rebuilds it).
async fn apply_live_epg_id_patches(
    cfg: &Config,
    file_locks: &FileLockManager,
    target: &ConfigTarget,
    target_path: &Path,
    patches: &[LiveEpgIdPatch],
    playlist_state: Option<&crate::PlaylistStorageState>,
) -> Result<(), TuliproxError> {
    let by_id: Arc<HashMap<u32, Arc<str>>> =
        Arc::new(patches.iter().map(|patch| (patch.virtual_id, Arc::clone(&patch.epg_channel_id))).collect());

    let xtream_db = xtream_get_storage_path(cfg, &target.name)
        .map(|path| crate::xtream_get_file_path(&path, shared::model::XtreamCluster::Live))
        .filter(|path| path.is_file());
    let mut patched_xtream = Vec::new();
    if let Some(path) = xtream_db {
        let lock = file_locks.write_lock(&path).await;
        let by_id = Arc::clone(&by_id);
        patched_xtream = task::spawn_blocking(move || {
            let _lock = lock;
            patch_live_tree::<shared::model::XtreamPlaylistItem>(&path, &by_id, |item| &mut item.epg_channel_id)
        })
        .await
        .map_err(|err| TuliproxError::RepositoryEpg(format!("live EPG id patch task failed: {err}")))??;
    }

    let m3u_db = crate::m3u_get_file_path_for_db(target_path);
    if m3u_db.is_file() {
        let lock = file_locks.write_lock(&m3u_db).await;
        let by_id = Arc::clone(&by_id);
        task::spawn_blocking(move || {
            let _lock = lock;
            patch_live_tree::<shared::model::M3uPlaylistItem>(&m3u_db, &by_id, |item| &mut item.epg_channel_id)
        })
        .await
        .map_err(|err| TuliproxError::RepositoryEpg(format!("live EPG id patch task failed: {err}")))??;
    }

    if let Some(state) = playlist_state {
        if !patched_xtream.is_empty() {
            let refs: Vec<&shared::model::XtreamPlaylistItem> = patched_xtream.iter().collect();
            state.update_playlist_items(target, &refs).await;
        }
        state.drop_item_index(&target.name);
    }

    let mut lineup_indexes = vec![crate::m3u_lineup_guide_index_path(target_path)];
    lineup_indexes.extend(crate::xtream_lineup_guide_index_path(cfg, &target.name));
    crate::lineup_guide_index_remove(file_locks, &lineup_indexes).await?;
    log::info!("EPG update assigned a guide to {} live channel(s) of target {}", patches.len(), target.name);
    Ok(())
}

/// Sets the EPG id of the items in `by_id` whose id is empty and returns the changed items.
fn patch_live_tree<V>(
    path: &Path,
    by_id: &HashMap<u32, Arc<str>>,
    epg_id: impl Fn(&mut V) -> &mut Option<Arc<str>>,
) -> Result<Vec<V>, TuliproxError>
where
    V: serde::Serialize + for<'de> serde::Deserialize<'de> + Clone,
{
    let error = |err: &dyn std::fmt::Display| TuliproxError::RepositoryEpg(format!("{}: {err}", path.display()));
    let mut tree = crate::BPlusTreeUpdate::<u32, V>::try_new_with_backoff(path).map_err(|err| error(&err))?;
    let mut changed: Vec<(u32, V)> = Vec::new();
    for (virtual_id, new_id) in by_id {
        let Some(mut item) = tree.query(virtual_id).map_err(|err| error(&err))? else {
            continue;
        };
        let slot = epg_id(&mut item);
        if slot.as_deref().is_some_and(|id| !id.is_empty()) {
            continue;
        }
        *slot = Some(Arc::clone(new_id));
        changed.push((*virtual_id, item));
    }
    if !changed.is_empty() {
        let refs: Vec<(&u32, &V)> = changed.iter().map(|(id, item)| (id, item)).collect();
        tree.update_batch(&refs).map_err(|err| error(&err))?;
        tree.commit().map_err(|err| error(&err))?;
    }
    Ok(changed.into_iter().map(|(_, item)| item).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{xtream_get_file_path, BPlusTree};
    use arc_swap::ArcSwapOption;
    use shared::{
        error::ErrorKind,
        model::{
            EpgCategory, EpgChannel, EpgProgramme, PlaylistItem, PlaylistItemHeader, ProcessingOrder, StreamProperties,
            TargetType, VirtualId, VodMovieIds, XtreamCluster,
        },
        utils::Internable,
    };
    use tempfile::TempDir;
    use tuliprox_core::{
        model::{IcsEpgSourceConfig, M3uTargetOutput, XtreamTargetFlagsSet, XtreamTargetOutput},
        utils::FileLockManager,
    };
    use tuliprox_parser::ics::parse_ics_file_to_channel;

    fn target_with_m3u_and_xtream() -> ConfigTarget {
        ConfigTarget {
            curation: None,
            managed_channels: Vec::new(),
            id: 1,
            enabled: true,
            name: "ics-target".to_string(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: vec![
                TargetOutput::M3u(M3uTargetOutput {
                    filename: None,
                    include_type_in_url: false,
                    mask_redirect_url: false,
                    filter: None,
                }),
                TargetOutput::Xtream(XtreamTargetOutput {
                    flags: XtreamTargetFlagsSet::new(),
                    trakt: None,
                    filter: None,
                }),
            ],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(ArcSwapOption::new(None)),
            favourites: None,
            processing_order: ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        }
    }

    #[tokio::test]
    async fn epg_query_channels_by_storage_key_returns_found_channels_in_order() {
        let tmp = TempDir::new().expect("temp dir created");
        let path = tmp.path().join("epg.db");

        // Write two channels directly via BPlusTree
        let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
        tree.insert(
            "ch1".intern(),
            EpgChannel { id: "ch1".intern(), title: Some("Channel 1".intern()), icon: None, programmes: Vec::new() },
        );
        tree.insert(
            "ch2".intern(),
            EpgChannel { id: "ch2".intern(), title: Some("Channel 2".intern()), icon: None, programmes: Vec::new() },
        );
        tree.store(&path).expect("store epg");

        let file_locks = FileLockManager::new();
        let storage_keys = vec!["ch1".intern(), "ch2".intern(), "ch3".intern()];

        let results = epg_query_channels_by_storage_key(&file_locks, &path, storage_keys)
            .await
            .expect("EPG storage-key query succeeds");

        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0.as_ref(), "ch1");
        assert!(results[0].1.is_some());
        assert_eq!(results[1].0.as_ref(), "ch2");
        assert!(results[1].1.is_some());
        assert_eq!(results[2].0.as_ref(), "ch3");
        assert!(results[2].1.is_none());
    }

    #[tokio::test]
    async fn epg_query_channel_results_distinguish_unreadable_missing_and_found_rows() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("epg.db");
        let locks = FileLockManager::new();
        let channel = EpgChannel::new("healthy".intern());
        let mut tree = BPlusTree::<Arc<str>, serde_json::Value>::new();
        tree.insert("unreadable".intern(), serde_json::Value::Bool(false));
        tree.insert(channel.id.clone(), serde_json::to_value(&channel).unwrap());
        tree.store(&path).unwrap();

        let keys = vec!["unreadable".intern(), "missing".intern(), channel.id.clone()];
        let rows = epg_query_channel_results_by_storage_key(&locks, &path, keys.clone()).await.unwrap();
        assert!(rows.iter().map(|(key, _)| key).eq(&keys));
        assert!(rows[0].1.is_err());
        assert!(matches!(rows[1].1, Ok(None)));
        assert!(matches!(&rows[2].1, Ok(Some(found)) if found.id == channel.id));
        assert!(epg_query_channels_by_storage_key(&locks, &path, keys.clone()).await.is_err());
        assert!(epg_query_channel_results_by_storage_key(&locks, &path.with_file_name("absent.db"), keys)
            .await
            .is_err());
    }

    fn epg_with_channels(ids: &[&str]) -> Epg {
        Epg {
            priority: 0,
            logo_override: false,
            attributes: None,
            children: ids
                .iter()
                .map(|id| {
                    Arc::new(EpgChannel {
                        id: id.intern(),
                        title: None,
                        icon: None,
                        programmes: vec![EpgProgramme::new(0, 60, id.intern())],
                    })
                })
                .collect(),
            channel_sources: None,
            input_name: None,
        }
    }

    #[tokio::test]
    async fn vod_catchup_is_scoped_to_the_xtream_view_and_recomputed_on_refresh() {
        use shared::model::{EpgEpisodeNum, PlaylistItemType, VideoStreamProperties};
        let mut guide = epg_with_channels(&["Festival", "ordinary"]);
        for channel in &mut guide.children {
            let p = &mut Arc::make_mut(channel).programmes[0];
            p.episode_nums
                .push(EpgEpisodeNum { system: Some("themoviedb.org".intern()), value: "movie/1356670".intern() });
            p.catchup_id = Some("original".intern());
        }
        let mut target = target_with_m3u_and_xtream();
        let options = &mut target.options.get_or_insert_with(Default::default).epg_output;
        options.lowercase_ids = true;
        options.vod_catchup.insert("festival".into(), std::num::NonZeroU16::new(7).unwrap());
        let movies = PlaylistGroup {
            id: 2,
            title: "VOD".intern(),
            xtream_cluster: XtreamCluster::Video,
            channels: [(17, 1), (8, 2)]
                .map(|(vid, ordinal)| PlaylistItem {
                    header: PlaylistItemHeader {
                        virtual_id: VirtualId::new(vid),
                        source_ordinal: ordinal,
                        item_type: PlaylistItemType::Video,
                        xtream_cluster: XtreamCluster::Video,
                        additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                            tmdb: Some(1_356_670),
                            ..Default::default()
                        }))),
                        ..Default::default()
                    },
                })
                .into(),
        };
        let pl = [movies];
        let m3u = project_guide_for_output(&guide, &target, TargetType::M3u, &pl, None).await.unwrap();
        let xc = project_guide_for_output(&guide, &target, TargetType::Xtream, &pl, None).await.unwrap();
        let removed = project_guide_for_output(&xc, &target, TargetType::Xtream, &[], None).await.unwrap();
        assert_eq!(
            xc.children[0].programmes[0].vod_movie_ids.as_ref().unwrap().as_slice(),
            [17, 8].map(VirtualId::new)
        );
        assert!(xc.children[0].programmes[0].catchup_id.is_none());
        assert!(removed.children[0].programmes[0].vod_movie_ids.is_none());
        assert!(Arc::ptr_eq(&m3u.children[0], &guide.children[0]));
        assert_eq!(guide.children[0].programmes[0].catchup_id.as_deref(), Some("original"));
        assert!(Arc::ptr_eq(&xc.children[1], &guide.children[1]));

        // The conflict must survive to the Xtream user, but the same target's M3U
        // guide still backfills one provider row in priority order.
        let rows = &mut Arc::make_mut(&mut guide.children[0]).programmes;
        let mut other = rows[0].clone();
        other.episode_nums[0].value = "movie/71".intern();
        other.desc = Some("lower-priority description".intern());
        rows.push(other);
        let m3u = project_guide_for_output(&guide, &target, TargetType::M3u, &pl, None).await.unwrap();
        let xc = project_guide_for_output(&guide, &target, TargetType::Xtream, &pl, None).await.unwrap();
        let provider = &m3u.children[0].programmes;
        assert_eq!(provider.len(), 1);
        assert_eq!(provider[0].tmdb_movie_id(), Some(1_356_670));
        assert_eq!(provider[0].catchup_id.as_deref(), Some("original"));
        assert_eq!(provider[0].desc.as_deref(), Some("lower-priority description"));
        assert_eq!(xc.children[0].programmes.len(), 2);
        assert_eq!(xc.children[0].programmes[1].tmdb_movie_id(), Some(71));
    }

    #[tokio::test]
    async fn vod_catchup_ordinary_refresh_links_the_retained_cluster_but_not_a_cleared_one() {
        use crate::{
            persist_playlist, persist_playlist_views, test_config::app_config_in, TargetPlaylistPersistOptions,
        };
        use shared::model::{ClusterFlags, EpgEpisodeNum, PlaylistItemType, VideoStreamProperties};
        let tmp = TempDir::new().unwrap();
        let app = app_config_in(tmp.path());
        let mut target = target_with_m3u_and_xtream();
        target.output.retain(|output| matches!(output, TargetOutput::Xtream(_)));
        target
            .options
            .get_or_insert_with(Default::default)
            .epg_output
            .vod_catchup
            .insert("festival".into(), 7u16.try_into().unwrap());
        let mut guide = epg_with_channels(&["festival"]);
        Arc::make_mut(&mut guide.children[0]).programmes[0]
            .episode_nums
            .push(EpgEpisodeNum { system: Some("themoviedb.org".intern()), value: "movie/42".intern() });
        let mut movies =
            PlaylistGroup { id: 2, title: "Movies".intern(), xtream_cluster: XtreamCluster::Video, channels: vec![] };
        for (provider_id, edition) in [("101", "first"), ("202", "second")] {
            let mut header = PlaylistItemHeader {
                id: provider_id.intern(),
                name: edition.intern(),
                input_name: "movies".intern(),
                group: movies.title.clone(),
                url: format!("http://example.invalid/{edition}.mp4").intern(),
                xtream_cluster: XtreamCluster::Video,
                item_type: PlaylistItemType::Video,
                additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                    tmdb: Some(42),
                    ..Default::default()
                }))),
                ..Default::default()
            };
            header.gen_uuid();
            movies.channels.push(PlaylistItem { header });
        }
        let mut groups = [live_group("Live", &[(1, "festival")]), movies];
        let storage = xtream_get_storage_path(&app.config.load(), &target.name).unwrap();
        let path = xtream_get_epg_file_path_for_target(&storage);
        let vod_path = xtream_get_file_path(&storage, XtreamCluster::Video);
        persist_playlist(&app, &mut groups, Some(&guide), &target, None, TargetPlaylistPersistOptions::default())
            .await
            .unwrap();
        // The base still contains a film even on a live-only Xtream update. In the
        // Xtream view A, B, A publishes B, A: the last row for A owns its ordinal.
        let mut base = groups.clone();
        base[1].channels.truncate(1);
        let first = groups[1].channels[0].clone();
        let order = [groups[1].channels[1].header.virtual_id, first.header.virtual_id];
        assert!(order[0] > order[1]);
        groups[1].channels.push(first);
        let clear = TargetPlaylistPersistOptions { accepted_empty_clusters: ClusterFlags::Vod, ..Default::default() };
        let replace = TargetPlaylistPersistOptions { replace_target_contents: true, ..Default::default() };
        for (count, options, linked) in [
            (2, TargetPlaylistPersistOptions::default(), true),
            (1, TargetPlaylistPersistOptions::default(), true),
            (1, clear, false),
            (2, replace.clone(), true),
            (1, replace, false),
        ] {
            persist_playlist_views(&app, &mut base, Some(&mut groups[..count]), Some(&guide), &target, None, options)
                .await
                .unwrap();
            let rows =
                epg_query_channels_by_storage_key(&app.file_locks, &path, vec!["festival".intern()]).await.unwrap();
            let links = rows[0].1.as_ref().unwrap().programmes[0].vod_movie_ids.as_ref();
            let mut published = Vec::new();
            crate::visit_xtream_cluster_entries(
                &vod_path,
                &crate::get_file_path_for_db_index(&vod_path),
                XtreamCluster::Video,
                |key, _| {
                    published.push(VirtualId::new(key));
                    true
                },
            )
            .unwrap();
            assert_eq!(published.as_slice(), if linked { order.as_slice() } else { &[] });
            assert_eq!(links.map(VodMovieIds::as_slice), linked.then_some(published.as_slice()));
        }
    }

    #[tokio::test]
    async fn vod_catchup_retained_catalogue_skips_unreadable_movies_but_not_open_errors() {
        use shared::model::{EpgEpisodeNum, PlaylistItemType, VideoStreamProperties};
        let tmp = TempDir::new().unwrap();
        let cfg = Config { storage_dir: tmp.path().to_string_lossy().into_owned(), ..Default::default() };
        let mut target = target_with_m3u_and_xtream();
        target
            .options
            .get_or_insert_with(Default::default)
            .epg_output
            .vod_catchup
            .insert("festival".into(), 7u16.try_into().unwrap());
        let storage = crate::ensure_xtream_storage_path(&cfg, &target.name).await.unwrap();
        let vod_path = xtream_get_file_path(&storage, XtreamCluster::Video);
        let mut tree = BPlusTree::<u32, serde_json::Value>::new();
        for (vid, tmdb) in [(10, 42), (30, 71)] {
            let mut movie = crate::test_config::xtream_playlist_item(vid);
            movie.xtream_cluster = XtreamCluster::Video;
            movie.item_type = PlaylistItemType::Video;
            movie.additional_properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                tmdb: Some(tmdb),
                ..Default::default()
            })));
            tree.insert(vid, serde_json::to_value(movie).unwrap());
        }
        tree.insert(20, serde_json::Value::Bool(false)); // not an XtreamPlaylistItem
        tree.store_with_index(&vod_path, |_| 0u32).unwrap();

        let mut guide = epg_with_channels(&["festival", "ordinary"]);
        Arc::make_mut(&mut guide.children[0]).programmes = [42, 71]
            .into_iter()
            .enumerate()
            .map(|(i, id)| {
                let start = i64::try_from(i).unwrap() * 60;
                let mut p = EpgProgramme::new(start, start + 60, "festival".intern());
                p.episode_nums.push(EpgEpisodeNum {
                    system: Some("themoviedb.org".intern()),
                    value: format!("movie/{id}").into(),
                });
                p
            })
            .collect();
        let locks = FileLockManager::new();
        let root = crate::get_target_storage_path(&cfg, &target.name).unwrap();
        let write_guide = |view, replace_empty| {
            epg_write_for_target_tracked(
                &cfg,
                &locks,
                &target,
                &root,
                Some(&guide),
                &target.output[1],
                view,
                replace_empty,
                None,
            )
        };
        let epg_path = xtream_get_epg_file_path_for_target(&storage);
        let stored_links = || async {
            let rows =
                epg_query_channels_by_storage_key(&locks, &epg_path, vec!["festival".intern(), "ordinary".intern()])
                    .await
                    .unwrap();
            assert!(rows[1].1.is_some());
            rows[0].1.as_ref().unwrap().programmes.iter().map(|p| p.vod_movie_ids.clone()).collect::<Vec<_>>()
        };
        write_guide(None, ClusterFlags::empty()).await.unwrap();
        let retained = [Some(VodMovieIds::One(VirtualId::new(10))), Some(VodMovieIds::One(VirtualId::new(30)))];
        assert_eq!(stored_links().await, retained);
        // An open failure keeps the last guide. Only a refresh that actually retains Video
        // needs this DB; both an authorized clear and fresh unidentifiable movies must ignore it.
        std::fs::write(&vod_path, b"not a database").unwrap();
        assert!(write_guide(None, ClusterFlags::empty()).await.is_err());
        assert_eq!(stored_links().await, retained);
        write_guide(None, ClusterFlags::Vod).await.unwrap();
        assert_eq!(stored_links().await, [None, None]);
        let mut unlinked = live_group("Mixed", &[(1, "festival")]);
        unlinked.channels[0].header.xtream_cluster = XtreamCluster::Video;
        unlinked.channels[0].header.item_type = PlaylistItemType::Video;
        write_guide(Some(std::slice::from_ref(&unlinked)), ClusterFlags::empty()).await.unwrap();
        assert_eq!(stored_links().await, [None, None]);
    }

    fn live_group(title: &str, channels: &[(u32, &str)]) -> PlaylistGroup {
        PlaylistGroup {
            id: 1,
            title: title.intern(),
            channels: channels
                .iter()
                .map(|(virtual_id, epg_id)| PlaylistItem {
                    header: PlaylistItemHeader {
                        virtual_id: shared::model::VirtualId::new(*virtual_id),
                        name: format!("ch{virtual_id}").intern(),
                        epg_channel_id: Some(epg_id.intern()),
                        xtream_cluster: XtreamCluster::Live,
                        ..PlaylistItemHeader::default()
                    },
                })
                .collect(),
            xtream_cluster: XtreamCluster::Live,
        }
    }

    async fn write_target_epg(
        tmp: &TempDir,
        playlist: Option<&[PlaylistGroup]>,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let config = Config { storage_dir: tmp.path().to_string_lossy().into_owned(), ..Config::default() };
        let target = target_with_m3u_and_xtream();
        let target_path = crate::get_target_storage_path(&config, &target.name).expect("target storage path");
        let m3u_path = m3u_get_epg_file_path_for_target(&target_path);
        let xtream_storage = xtream_get_storage_path(&config, &target.name).expect("xtream storage path");
        let xtream_path = xtream_get_epg_file_path_for_target(&xtream_storage);
        std::fs::create_dir_all(m3u_path.parent().expect("m3u parent")).expect("create m3u storage");
        std::fs::create_dir_all(xtream_path.parent().expect("xtream parent")).expect("create xtream storage");
        let epg = epg_with_channels(&["a", "b"]);
        let locks = FileLockManager::new();
        for output in &target.output {
            epg_write_for_target(&config, &locks, &target, &target_path, Some(&epg), output, playlist)
                .await
                .expect("write target EPG");
        }
        (m3u_path, xtream_path)
    }

    #[tokio::test]
    async fn target_epg_write_creates_group_index_next_to_each_epg_db() {
        let tmp = TempDir::new().expect("temp dir created");
        let playlist = vec![live_group("Sport", &[(7, "b"), (8, "missing")]), live_group("News", &[(3, "a")])];
        let (m3u_path, xtream_path) = write_target_epg(&tmp, Some(&playlist)).await;

        for epg_path in [&m3u_path, &xtream_path] {
            let mut groups = BPlusTreeQuery::<u32, crate::EpgGroupEntry>::try_new(&crate::epg_groups_path(epg_path))
                .expect("groups index written");
            let names: Vec<_> = groups
                .iter()
                .map(|entry| entry.map(|(_, group)| (group.name.to_string(), group.channel_count)))
                .collect::<std::io::Result<_>>()
                .expect("groups readable");
            assert_eq!(names, vec![("Sport".to_string(), 1), ("News".to_string(), 1)]);
            assert!(crate::epg_group_channels_path(epg_path).exists());
        }
    }

    #[tokio::test]
    async fn target_epg_write_without_playlist_writes_no_group_index() {
        let tmp = TempDir::new().expect("temp dir created");
        let (m3u_path, xtream_path) = write_target_epg(&tmp, None).await;
        for epg_path in [&m3u_path, &xtream_path] {
            assert!(epg_path.exists());
            assert!(!crate::epg_groups_path(epg_path).exists());
            assert!(!crate::epg_group_channels_path(epg_path).exists());
        }
    }

    #[tokio::test]
    async fn target_epg_rewrite_without_playlist_removes_stale_group_index() {
        let tmp = TempDir::new().expect("temp dir created");
        let playlist = vec![live_group("News", &[(3, "a")])];
        write_target_epg(&tmp, Some(&playlist)).await;
        let (m3u_path, xtream_path) = write_target_epg(&tmp, None).await;
        for epg_path in [&m3u_path, &xtream_path] {
            assert!(epg_path.exists());
            assert!(!crate::epg_groups_path(epg_path).exists());
            assert!(!crate::epg_group_channels_path(epg_path).exists());
        }
    }

    #[tokio::test]
    async fn target_epg_write_keeps_old_db_when_stale_group_index_cannot_be_removed() {
        let tmp = TempDir::new().expect("temp dir created");
        let config = Config { storage_dir: tmp.path().to_string_lossy().into_owned(), ..Config::default() };
        let target = target_with_m3u_and_xtream();
        let target_path = crate::get_target_storage_path(&config, &target.name).expect("target storage path");
        let epg_path = m3u_get_epg_file_path_for_target(&target_path);
        // A directory cannot be removed as a file, so invalidating the old index fails.
        std::fs::create_dir_all(crate::epg_groups_path(&epg_path)).expect("create blocking groups path");
        let output = target.output.iter().find(|output| matches!(output, TargetOutput::M3u(_))).expect("m3u output");
        let playlist = vec![live_group("News", &[(3, "a")])];

        let result = epg_write_for_target(
            &config,
            &FileLockManager::new(),
            &target,
            &target_path,
            Some(&epg_with_channels(&["a"])),
            output,
            Some(&playlist),
        )
        .await;

        assert!(result.is_err());
        assert!(!epg_path.exists());
        assert!(!crate::epg_group_channels_path(&epg_path).exists());
    }

    #[tokio::test]
    async fn imported_ics_epg_uses_shared_m3u_and_xtream_target_write_read_path() {
        let tmp = TempDir::new().expect("temp dir created");
        let ics_path = tmp.path().join("calendar.ics");
        std::fs::write(
            &ics_path,
            concat!(
                "BEGIN:VCALENDAR\r\n",
                "VERSION:2.0\r\n",
                "BEGIN:VEVENT\r\n",
                "UID:f1-session\r\n",
                "DTSTART:20300101T120000Z\r\n",
                "DTEND:20300101T130000Z\r\n",
                "SUMMARY:Formula 1 Practice\r\n",
                "DESCRIPTION:Imported from ICS\r\n",
                "CATEGORIES:Motorsport,Practice\r\n",
                "END:VEVENT\r\n",
                "END:VCALENDAR\r\n",
            ),
        )
        .expect("write ICS fixture");

        let channel = parse_ics_file_to_channel(
            &ics_path,
            "f1.calendar".intern(),
            Some("Formula 1".intern()),
            &IcsEpgSourceConfig::default(),
        )
        .await
        .expect("parse ICS fixture");
        let epg = Epg {
            priority: 0,
            logo_override: false,
            attributes: None,
            children: vec![Arc::new(channel)],
            channel_sources: None,
            input_name: None,
        };

        let config = Config { storage_dir: tmp.path().to_string_lossy().into_owned(), ..Config::default() };
        let target = target_with_m3u_and_xtream();
        let target_path = crate::get_target_storage_path(&config, &target.name).expect("target storage path");
        let m3u_path = m3u_get_epg_file_path_for_target(&target_path);
        let xtream_storage = xtream_get_storage_path(&config, &target.name).expect("xtream storage path");
        let xtream_path = xtream_get_epg_file_path_for_target(&xtream_storage);
        std::fs::create_dir_all(m3u_path.parent().expect("m3u parent")).expect("create m3u storage");
        std::fs::create_dir_all(xtream_path.parent().expect("xtream parent")).expect("create xtream storage");

        let write_locks = FileLockManager::new();
        for output in &target.output {
            epg_write_for_target(&config, &write_locks, &target, &target_path, Some(&epg), output, None)
                .await
                .expect("write target EPG");
        }

        let locks = FileLockManager::new();
        for epg_path in [&m3u_path, &xtream_path] {
            let results = epg_query_channels_by_storage_key(&locks, epg_path, vec!["f1.calendar".intern()])
                .await
                .expect("read target EPG");
            let stored = results[0].1.as_ref().expect("stored ICS channel");
            assert_eq!(stored.title.as_deref(), Some("Formula 1"));
            assert_eq!(stored.programmes.len(), 1);
            assert_eq!(stored.programmes[0].title.as_deref(), Some("Formula 1 Practice"));
            assert_eq!(
                stored.programmes[0].categories,
                vec![
                    EpgCategory { value: "Motorsport".intern(), lang: None },
                    EpgCategory { value: "Practice".intern(), lang: None },
                ],
            );
            assert!(!stored.programmes[0].is_live);
            assert!(!stored.programmes[0].is_new);
        }
    }

    /// Config, M3U-only target, its target path and EPG db path, with the storage directory created.
    fn m3u_target_epg_fixture(tmp: &TempDir) -> (Config, ConfigTarget, std::path::PathBuf, std::path::PathBuf) {
        let config = Config { storage_dir: tmp.path().to_string_lossy().into_owned(), ..Config::default() };
        let mut target = target_with_m3u_and_xtream();
        target.output.retain(|output| matches!(output, TargetOutput::M3u(_)));
        let target_path = crate::get_target_storage_path(&config, &target.name).expect("target storage path");
        let epg_path = m3u_get_epg_file_path_for_target(&target_path);
        std::fs::create_dir_all(epg_path.parent().expect("epg parent")).expect("create epg storage");
        (config, target, target_path, epg_path)
    }

    fn temporary_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .expect("read storage dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".v3.tmp"))
            .collect()
    }

    #[tokio::test]
    async fn target_epg_write_waits_for_readers_and_blocks_later_readers() {
        const WAIT: std::time::Duration = std::time::Duration::from_secs(10);
        const PROBE: std::time::Duration = std::time::Duration::from_millis(20);

        let tmp = TempDir::new().expect("temp dir created");
        let (config, target, target_path, epg_path) = m3u_target_epg_fixture(&tmp);
        let locks = Arc::new(FileLockManager::new());
        let first_reader = locks.read_lock(&epg_path).await;

        let writer = tokio::spawn({
            let locks = Arc::clone(&locks);
            async move {
                let output = target.output.first().expect("m3u output");
                epg_write_for_target(
                    &config,
                    &locks,
                    &target,
                    &target_path,
                    Some(&epg_with_channels(&["a"])),
                    output,
                    None,
                )
                .await
            }
        });

        // The write lock is queued once a NEW read lock is no longer granted next to the held one:
        // the lock queue is fair, so later readers wait behind a queued writer.
        tokio::time::timeout(WAIT, async {
            while tokio::time::timeout(PROBE, locks.read_lock(&epg_path)).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("writer queued behind the held read lock");
        assert!(!writer.is_finished());
        assert!(!epg_path.exists());

        let late_reader = tokio::spawn({
            let locks = Arc::clone(&locks);
            let epg_path = epg_path.clone();
            async move {
                let _guard = locks.read_lock(&epg_path).await;
                epg_path.exists()
            }
        });

        drop(first_reader);
        tokio::time::timeout(WAIT, writer)
            .await
            .expect("writer completes once the reader is gone")
            .expect("writer task joined")
            .expect("target EPG written");
        let seen_written = tokio::time::timeout(WAIT, late_reader)
            .await
            .expect("queued reader is granted after the writer")
            .expect("reader task joined");
        assert!(seen_written, "the queued reader must only get the lock after the write finished");
    }

    #[tokio::test]
    async fn target_epg_write_to_unwritable_destination_fails_cleanly() {
        let tmp = TempDir::new().expect("temp dir created");
        let (config, target, target_path, epg_path) = m3u_target_epg_fixture(&tmp);
        let output = target.output.first().expect("m3u output");
        let locks = FileLockManager::new();

        // A valid EPG db next to the destination must survive the failed write untouched.
        let other_path = epg_path.with_file_name("other_epg.db");
        epg_write_file(
            "other",
            &epg_with_channels(&["x", "y"]),
            &other_path,
            &HashMap::new(),
            None,
            &EpgOutputOptions::default(),
        )
        .expect("write unrelated EPG db");

        // A non-empty directory cannot be replaced by a file, whoever runs the test.
        std::fs::create_dir_all(&epg_path).expect("create blocking directory");
        std::fs::write(epg_path.join("keep"), b"x").expect("fill blocking directory");

        let result = epg_write_for_target(
            &config,
            &locks,
            &target,
            &target_path,
            Some(&epg_with_channels(&["a"])),
            output,
            None,
        )
        .await;

        let err = result.expect_err("write onto a non-empty directory must fail");
        assert_eq!(err.kind(), ErrorKind::RepositoryEpg);
        assert!(err.message().contains("Failed to write epg"), "unexpected message: {}", err.message());
        let parent = epg_path.parent().expect("epg parent");
        assert!(temporary_files(parent).is_empty(), "leftover temporary files: {:?}", temporary_files(parent));
        let mut other =
            BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&other_path).expect("unrelated EPG db readable");
        assert_eq!(other.keys().count(), 2);
        // The failed write released its lock.
        drop(
            tokio::time::timeout(std::time::Duration::from_secs(10), locks.write_lock(&epg_path))
                .await
                .expect("lock released after failed write"),
        );
    }

    fn mixed_case_epg() -> Epg {
        Epg {
            priority: 0,
            logo_override: false,
            attributes: None,
            children: vec![Arc::new(EpgChannel {
                id: "Example.Channel".intern(),
                title: Some("Guide Name".intern()),
                icon: None,
                programmes: vec![
                    EpgProgramme::new(20, 30, "Example.Channel".intern()),
                    EpgProgramme::new(10, 20, "Example.Channel".intern()),
                ],
            })],
            channel_sources: None,
            input_name: None,
        }
    }

    fn rename_playlist(channels: &[(&str, &str)]) -> Vec<PlaylistGroup> {
        vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: channels
                .iter()
                .map(|(epg_id, name)| PlaylistItem {
                    header: PlaylistItemHeader {
                        name: name.intern(),
                        epg_channel_id: Some(epg_id.intern()),
                        xtream_cluster: XtreamCluster::Live,
                        ..PlaylistItemHeader::default()
                    },
                })
                .collect(),
            xtream_cluster: XtreamCluster::Live,
        }]
    }

    #[test]
    fn epg_write_file_lowercases_visible_id_and_renames_with_canonical_key() {
        let tmp = TempDir::new().expect("temp dir created");
        let path = tmp.path().join("epg.db");
        let playlist = rename_playlist(&[("example.CHANNEL", "Mapped Name")]);
        let rename_map = build_epg_rename_map(Some(&playlist), EpgIdOutputCase::LowercaseAscii);
        let options = EpgOutputOptions { lowercase_ids: true, ..EpgOutputOptions::default() };

        epg_write_file("target", &mixed_case_epg(), &path, &rename_map, None, &options)
            .expect("canonical EPG should be written");

        let mut query = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&path).expect("EPG DB should open");
        let channel = query
            .query(&"example.channel".intern())
            .expect("canonical EPG key should be queryable")
            .expect("canonical EPG channel should exist");
        assert_eq!(channel.id.as_ref(), "example.channel");
        assert_eq!(channel.title.as_deref(), Some("Mapped Name"));
        assert_eq!(channel.programmes.iter().map(|programme| programme.start).collect::<Vec<_>>(), vec![10, 20]);
        assert!(query.query(&"Example.Channel".intern()).expect("mixed-case EPG key query should succeed").is_none());
    }

    #[test]
    fn epg_write_file_preserves_guide_case_and_exact_rename_behavior_when_disabled() {
        let tmp = TempDir::new().expect("temp dir created");
        let path = tmp.path().join("epg.db");
        let playlist = rename_playlist(&[("example.channel", "Mapped Name")]);
        let rename_map = build_epg_rename_map(Some(&playlist), EpgIdOutputCase::Preserve);

        epg_write_file("target", &mixed_case_epg(), &path, &rename_map, None, &EpgOutputOptions::default())
            .expect("case-preserving EPG should be written");

        let mut query = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&path).expect("EPG DB should open");
        let channel = query
            .query(&"Example.Channel".intern())
            .expect("source-case EPG key should be queryable")
            .expect("guide-case EPG channel should exist");
        assert_eq!(channel.id.as_ref(), "Example.Channel");
        assert_eq!(channel.title.as_deref(), Some("Guide Name"));
        assert!(query.query(&"example.channel".intern()).expect("lowercase EPG key query should succeed").is_none());
    }

    #[test]
    fn epg_write_file_keeps_same_case_rename_behavior_when_disabled() {
        let tmp = TempDir::new().expect("temp dir created");
        let path = tmp.path().join("epg.db");
        let playlist = rename_playlist(&[("Example.Channel", "Mapped Name")]);
        let rename_map = build_epg_rename_map(Some(&playlist), EpgIdOutputCase::Preserve);

        epg_write_file("target", &mixed_case_epg(), &path, &rename_map, None, &EpgOutputOptions::default())
            .expect("case-preserving EPG should be written");

        let mut query = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&path).expect("EPG DB should open");
        let channel = query
            .query(&"Example.Channel".intern())
            .expect("source-case EPG key should be queryable")
            .expect("EPG channel should exist");
        assert_eq!(channel.id.as_ref(), "Example.Channel");
        assert_eq!(channel.title.as_deref(), Some("Mapped Name"));
    }

    #[test]
    fn epg_write_file_preserves_legacy_key_order_when_disabled() {
        let tmp = TempDir::new().expect("temp dir created");
        let path = tmp.path().join("epg.db");
        let epg = Epg {
            priority: 0,
            logo_override: false,
            attributes: None,
            children: vec![
                Arc::new(EpgChannel {
                    id: "Z.Channel".intern(),
                    title: Some("First Network".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "Z.Channel".intern())],
                }),
                Arc::new(EpgChannel {
                    id: "a.channel".intern(),
                    title: Some("Second Network".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "a.channel".intern())],
                }),
            ],
            channel_sources: None,
            input_name: None,
        };

        epg_write_file("target", &epg, &path, &HashMap::new(), None, &EpgOutputOptions::default())
            .expect("case-preserving EPG should be written");

        let mut query = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&path).expect("EPG DB should open");
        let stored_ids = query
            .iter()
            .collect::<std::io::Result<Vec<_>>>()
            .expect("EPG entries should be readable")
            .into_iter()
            .map(|(_, channel)| channel.id)
            .collect::<Vec<_>>();

        assert_eq!(stored_ids.iter().map(AsRef::as_ref).collect::<Vec<_>>(), vec!["Z.Channel", "a.channel"]);
    }

    #[test]
    fn epg_write_file_resolves_ordinal_collisions_and_places_unreferenced_channels_last() {
        use crate::{get_file_path_for_db_index, open_playlist_reader};

        let tmp = TempDir::new().expect("temp dir created");
        let path = tmp.path().join("epg.db");
        let epg = Epg {
            priority: 0,
            logo_override: false,
            attributes: None,
            children: vec![
                Arc::new(EpgChannel {
                    id: "Z.Channel".intern(),
                    title: Some("Z Channel".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "Z.Channel".intern())],
                }),
                Arc::new(EpgChannel {
                    id: "a.channel".intern(),
                    title: Some("A Channel".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "a.channel".intern())],
                }),
                Arc::new(EpgChannel {
                    id: "unreferenced.channel".intern(),
                    title: Some("Unreferenced Channel".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "unreferenced.channel".intern())],
                }),
            ],
            channel_sources: None,
            input_name: None,
        };

        let mut playlist = rename_playlist(&[
            ("Z.Channel", "Z Channel"),
            ("a.channel", "A Channel"),
            ("a.channel", "Duplicate A Channel"),
        ]);
        for (channel, ordinal) in playlist[0].channels.iter_mut().zip([0, 1, 3]) {
            channel.header.source_ordinal = ordinal;
        }
        let (rename_map, order_map) = build_epg_maps(Some(&playlist), EpgIdOutputCase::Preserve);

        assert_eq!(order_map.get("Z.Channel"), Some(&epg_order_rank(0, 1)));
        assert_eq!(order_map.get("a.channel"), Some(&epg_order_rank(1, 2)));
        assert_ne!(order_map.get("Z.Channel"), order_map.get("a.channel"));
        assert!(!order_map.contains_key("unreferenced.channel"));

        epg_write_file("target", &epg, &path, &rename_map, Some(&order_map), &EpgOutputOptions::default())
            .expect("EPG with index should be written");

        let index_path = get_file_path_for_db_index(&path);
        assert!(index_path.exists(), "epg.db.index sidecar file must exist");

        let reader = open_playlist_reader::<Arc<str>, EpgChannel, u64>(&path, &index_path, None)
            .expect("open_playlist_reader should open sorted index");
        let stored_ids = reader
            .collect::<std::io::Result<Vec<_>>>()
            .expect("EPG entries should be readable in sorted order")
            .into_iter()
            .map(|(_, channel)| channel.id)
            .collect::<Vec<_>>();

        assert_eq!(
            stored_ids.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            vec!["Z.Channel", "a.channel", "unreferenced.channel"],
            "Channels should follow playlist order with unreferenced EPG channels last"
        );
    }

    #[test]
    fn canonical_rename_collision_uses_first_playlist_entry() {
        let playlist = rename_playlist(&[("Example.Channel", "First Name"), ("example.channel", "Second Name")]);

        let rename_map = build_epg_rename_map(Some(&playlist), EpgIdOutputCase::LowercaseAscii);

        assert_eq!(rename_map.get("example.channel").map(AsRef::as_ref), Some("First Name"));
    }
}
