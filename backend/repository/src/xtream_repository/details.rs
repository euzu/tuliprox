use super::xtream_get_file_path;
use crate::bplustree::{ensure_distinct_sidecar_lock_domains, BPlusTreeQuery, BPlusTreeUpdate};
use log::error;
use shared::{
    error::TuliproxError,
    model::{
        known_tmdb_id, tmdb_ids_compatible, ClusterFlags, LiveStreamProperties, SeriesStreamProperties,
        StreamProperties, VideoStreamProperties, XtreamCluster, XtreamPlaylistItem,
    },
};
use std::{collections::HashMap, io, io::Error, path::Path, sync::Arc};
use tuliprox_core::model::AppConfig;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum PreserveDetailsOutcome {
    SourceMissing,
    Merged { scanned: usize, updated: usize },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum DetailPreservationOperation {
    Query,
    Update,
    Rewrite,
}

pub(super) fn preserve_details_input_xtream_playlist_cluster_to_disk(
    published_path: &Path,
    staging_path: &Path,
) -> Result<PreserveDetailsOutcome, TuliproxError> {
    preserve_details_input_xtream_playlist_cluster_to_disk_with_hook(published_path, staging_path, |_| Ok(()))
}

fn preserve_details_input_xtream_playlist_cluster_to_disk_with_hook<F>(
    published_path: &Path,
    staging_path: &Path,
    mut before_operation: F,
) -> Result<PreserveDetailsOutcome, TuliproxError>
where
    F: FnMut(DetailPreservationOperation) -> io::Result<()>,
{
    ensure_distinct_sidecar_lock_domains(published_path, staging_path)
        .map_err(|error| TuliproxError::RepositoryXtream(error.to_string()))?;

    let mut published_tree = match BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(published_path) {
        Ok(tree) => tree,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(PreserveDetailsOutcome::SourceMissing);
        }
        Err(error) => {
            return Err(TuliproxError::RepositoryXtream(format!(
                "Failed to open published Xtream tree {} for detail preservation: {error}",
                published_path.display()
            )));
        }
    };

    let staging_error = |error: io::Error| {
        TuliproxError::RepositoryXtream(format!(
            "Failed to preserve details in staging Xtream tree {}: {error}",
            staging_path.display()
        ))
    };
    let mut staging_tree =
        BPlusTreeUpdate::<u32, XtreamPlaylistItem>::try_new_with_backoff(staging_path).map_err(|error| {
            TuliproxError::RepositoryXtream(format!(
                "Failed to open staging Xtream tree {} for detail preservation: {error}",
                staging_path.display()
            ))
        })?;
    before_operation(DetailPreservationOperation::Rewrite).map_err(staging_error)?;

    // Both trees are sorted by provider id, so one pass over each finds every pair.
    let mut published = published_tree.iter().peekable();
    let mut scanned = 0usize;
    let mut updated = 0usize;
    staging_tree
        .rewrite(|provider_id, new_item| {
            while published.next_if(|entry| entry.as_ref().is_ok_and(|(old_id, _)| old_id < provider_id)).is_some() {
                scanned = scanned.saturating_add(1);
            }
            let Some(entry) =
                published.next_if(|entry| entry.as_ref().map_or(true, |(old_id, _)| old_id == provider_id))
            else {
                return Ok(());
            };
            before_operation(DetailPreservationOperation::Query)?;
            let (_, old_item) = entry.map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot read published Xtream tree {}: {error}", published_path.display()),
                )
            })?;
            scanned = scanned.saturating_add(1);
            let (Some(old_props), Some(new_props)) =
                (old_item.additional_properties.as_ref(), new_item.additional_properties.as_mut())
            else {
                return Ok(());
            };
            // The TMDB facts of a series are stored beside its details and are kept without them too.
            if (old_props.has_details() || matches!(old_props, StreamProperties::Series(_)))
                && merge_preserved_stream_properties(new_props, old_props)
            {
                before_operation(DetailPreservationOperation::Update)?;
                updated = updated.saturating_add(1);
            }
            Ok(())
        })
        .map_err(staging_error)?;

    // Count and validate published entries that sit beyond the last staging key.
    for entry in published {
        let _ = entry
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot read published Xtream tree {}: {error}", published_path.display()),
                )
            })
            .map_err(staging_error)?;
        scanned = scanned.saturating_add(1);
    }

    Ok(PreserveDetailsOutcome::Merged { scanned, updated })
}

#[cfg(test)]
pub(super) fn preserve_details_with_injected_operation_failure(
    published_path: &Path,
    staging_path: &Path,
    failure: DetailPreservationOperation,
) -> Result<PreserveDetailsOutcome, TuliproxError> {
    preserve_details_input_xtream_playlist_cluster_to_disk_with_hook(published_path, staging_path, move |operation| {
        if operation == failure {
            Err(io::Error::other(format!("injected {failure:?} failure")))
        } else {
            Ok(())
        }
    })
}

pub(super) const fn cluster_flag(cluster: XtreamCluster) -> ClusterFlags {
    match cluster {
        XtreamCluster::Live => ClusterFlags::Live,
        XtreamCluster::Video => ClusterFlags::Vod,
        XtreamCluster::Series => ClusterFlags::Series,
    }
}

// Checks if the info has changed after the last update
pub fn needs_update_info_details(new_stream_props: &StreamProperties, old_stream_props: &StreamProperties) -> bool {
    let new_modified = new_stream_props.get_last_modified();
    let old_modified = old_stream_props.get_last_modified();

    match (new_modified, old_modified) {
        (Some(new_ts), Some(old_ts)) => new_ts > old_ts,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Merges persisted fields from old stream properties into freshly fetched properties.
///
/// This keeps long-lived metadata stable across full playlist rewrites:
/// - VOD/Series `details` are preserved when incoming provider metadata is not newer.
/// - Learned Live fields are merged through [`LiveStreamProperties::merge_learned_metadata_from`].
/// - Live catchup remains separate provider metadata and is copied only when missing.
pub fn merge_preserved_stream_properties(
    new_stream_props: &mut StreamProperties,
    old_stream_props: &StreamProperties,
) -> bool {
    let preserve_info_details =
        old_stream_props.has_details() && !needs_update_info_details(new_stream_props, old_stream_props);

    match (new_stream_props, old_stream_props) {
        (StreamProperties::Video(v_new), StreamProperties::Video(v_old)) => {
            let mut changed = false;
            let same_title = tmdb_ids_compatible(v_new.tmdb, v_old.tmdb);

            if preserve_info_details && v_old.details.is_some() && v_new.details != v_old.details {
                v_new.details.clone_from(&v_old.details);
                changed = true;
            }

            if known_tmdb_id(v_new.tmdb).is_none() && known_tmdb_id(v_old.tmdb).is_some() {
                v_new.tmdb = v_old.tmdb;
                changed = true;
            }

            if same_title && v_new.year.is_none() && v_old.year.is_some() {
                v_new.year = v_old.year;
                changed = true;
            }

            changed
        }
        (StreamProperties::Series(s_new), StreamProperties::Series(s_old)) => {
            let mut changed = false;
            let same_title = tmdb_ids_compatible(s_new.tmdb, s_old.tmdb);

            if preserve_info_details && s_old.details.is_some() && s_new.details != s_old.details {
                s_new.details.clone_from(&s_old.details);
                changed = true;
            }

            if known_tmdb_id(s_new.tmdb).is_none() && known_tmdb_id(s_old.tmdb).is_some() {
                s_new.tmdb = s_old.tmdb;
                changed = true;
            }

            if same_title && s_new.release_date.is_none() && s_old.release_date.is_some() {
                s_new.release_date.clone_from(&s_old.release_date);
                changed = true;
            }

            changed |= s_new.fill_genre_from(s_old);

            changed
        }
        (StreamProperties::Live(l_new), StreamProperties::Live(l_old)) => {
            let mut changed = l_new.merge_learned_metadata_from(l_old);

            if l_new.catchup.is_none() && !l_new.catchup_disabled && l_old.catchup.is_some() {
                l_new.catchup.clone_from(&l_old.catchup);
                changed = true;
            }

            changed
        }
        _ => false,
    }
}

async fn persist_input_info(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    provider_id: u32,
    mut props: StreamProperties,
) -> Result<(), Error> {
    let xtream_path = xtream_get_file_path(storage_path, cluster);
    if xtream_path.exists() {
        let file_lock = app_config.file_locks.write_lock(&xtream_path).await;
        let xtream_path_clone = xtream_path.clone();
        let input_name_owned = input_name.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), Error> {
            let _guard = file_lock;
            let mut tree: BPlusTreeUpdate<u32, XtreamPlaylistItem> =
                BPlusTreeUpdate::try_new_with_backoff(&xtream_path_clone).map_err(|err| {
                    Error::other(format!("failed to open BPlusTree for input {input_name_owned}: {err}"))
                })?;
            match tree.query(&provider_id) {
                Ok(Some(mut pli)) => {
                    // The provider info of a client request can lack the TMDB id and the genre that TMDB
                    // supplied before. The genre stays valid only together with the id it belongs to.
                    match (&mut props, pli.additional_properties.as_ref()) {
                        (StreamProperties::Video(new), Some(StreamProperties::Video(stored))) => {
                            new.tmdb = known_tmdb_id(new.tmdb).or(known_tmdb_id(stored.tmdb));
                            new.fill_genre_from(stored);
                        }
                        (StreamProperties::Series(new), Some(StreamProperties::Series(stored))) => {
                            new.tmdb = known_tmdb_id(new.tmdb).or(known_tmdb_id(stored.tmdb));
                            new.fill_genre_from(stored);
                        }
                        _ => {}
                    }
                    pli.additional_properties = Some(props);
                    tree.update(&provider_id, pli).map_err(|err| {
                        Error::other(format!("failed to write {cluster} info for input {input_name_owned}: {err}"))
                    })?;
                    //rebuild_source_ordinal_index_if_present(&xtream_path_clone)
                    //    .map_err(|err| Error::other(format!("failed to rebuild sorted index for input {input_name_owned}: {err}")))?;
                }
                Ok(None) => {
                    error!("Could not find input entry for provider_id: {provider_id} and input: {input_name_owned}");
                }
                Err(err) => {
                    error!(
                        "Failed to query BPlusTree for provider_id: {provider_id} and input: {input_name_owned}: {err}"
                    );
                }
            }
            Ok(())
        })
        .await
        .map_err(|err| Error::other(format!("failed to join blocking input info persist for {input_name}: {err}")))??;
    }
    Ok(())
}

/// Details that a client asked for while the batch was collected stay, unless the batch brings its own.
fn keep_stored_details(new: &mut StreamProperties, stored: &StreamProperties) {
    match (new, stored) {
        (StreamProperties::Video(new), StreamProperties::Video(stored)) if new.details.is_none() => {
            new.details.clone_from(&stored.details);
        }
        (StreamProperties::Series(new), StreamProperties::Series(stored)) if new.details.is_none() => {
            new.details.clone_from(&stored.details);
        }
        _ => {}
    }
}

pub async fn persist_input_info_batch(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    updates: Vec<(u32, StreamProperties)>,
) -> Result<(), Error> {
    if updates.is_empty() {
        return Ok(());
    }
    let xtream_path = xtream_get_file_path(storage_path, cluster);
    if xtream_path.exists() {
        let file_lock = app_config.file_locks.write_lock(&xtream_path).await;
        let xtream_path_clone = xtream_path.clone();
        let input_name_owned = input_name.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), Error> {
            let _guard = file_lock;
            let mut tree: BPlusTreeUpdate<u32, XtreamPlaylistItem> = BPlusTreeUpdate::try_new_with_backoff(&xtream_path_clone)
                .map_err(|err| Error::other(format!("failed to open BPlusTree for input {input_name_owned}: {err}")))?;

            // Keep only the latest update per provider id to avoid duplicate reads/writes.
            let mut deduped_updates: HashMap<u32, StreamProperties> = HashMap::with_capacity(updates.len());
            for (provider_id, props) in updates {
                deduped_updates.insert(provider_id, props);
            }

            let mut updated_plis = Vec::with_capacity(deduped_updates.len());
            for (provider_id, mut props) in deduped_updates {
                match tree.query(&provider_id) {
                    Ok(Some(mut pli)) => {
                        if let Some(stored) = &pli.additional_properties {
                            keep_stored_details(&mut props, stored);
                        }
                        pli.additional_properties = Some(props);
                        updated_plis.push((provider_id, pli));
                    }
                    Ok(None) => {
                        error!("Could not find input entry for provider_id: {provider_id} and input: {input_name_owned}");
                    }
                    Err(err) => {
                        error!("Failed to query BPlusTree for provider_id: {provider_id} and input: {input_name_owned}: {err}");
                    }
                }
            }

            if !updated_plis.is_empty() {
                let refs: Vec<(&u32, &XtreamPlaylistItem)> = updated_plis.iter()
                    .map(|(id, pli)| (id, pli))
                    .collect();
                tree.update_batch(&refs).map_err(|err| Error::other(format!("failed to write batch {cluster} info for input {input_name_owned}: {err}")))?;
                //rebuild_source_ordinal_index_if_present(&xtream_path_clone)
                //    .map_err(|err| Error::other(format!("failed to rebuild sorted index for input {input_name_owned}: {err}")))?;
            }
            Ok(())
        }).await.map_err(|err| Error::other(format!("failed to join blocking input info batch persist for {input_name}: {err}")))??;
    }
    Ok(())
}

pub async fn persist_input_vod_info(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    provider_id: u32,
    props: &VideoStreamProperties,
) -> Result<(), Error> {
    persist_input_info(
        app_config,
        storage_path,
        cluster,
        input_name,
        provider_id,
        StreamProperties::Video(Box::new(props.clone())),
    )
    .await
}

pub async fn persist_input_live_info(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    provider_id: u32,
    props: &LiveStreamProperties,
) -> Result<(), Error> {
    persist_input_info(
        app_config,
        storage_path,
        cluster,
        input_name,
        provider_id,
        StreamProperties::Live(Box::new(props.clone())),
    )
    .await
}

pub async fn persist_input_live_info_batch(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    updates: Vec<(u32, LiveStreamProperties)>,
) -> Result<(), Error> {
    let batch = updates.into_iter().map(|(id, props)| (id, StreamProperties::Live(Box::new(props)))).collect();
    persist_input_info_batch(app_config, storage_path, cluster, input_name, batch).await
}

pub async fn persist_input_vod_info_batch(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    updates: Vec<(u32, VideoStreamProperties)>,
) -> Result<(), Error> {
    let batch = updates.into_iter().map(|(id, props)| (id, StreamProperties::Video(Box::new(props)))).collect();
    persist_input_info_batch(app_config, storage_path, cluster, input_name, batch).await
}

pub async fn persists_input_series_info(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    provider_id: u32,
    props: &SeriesStreamProperties,
) -> Result<(), Error> {
    persist_input_info(
        app_config,
        storage_path,
        cluster,
        input_name,
        provider_id,
        StreamProperties::Series(Box::new(props.clone())),
    )
    .await
}

pub async fn persist_input_series_info_batch(
    app_config: &Arc<AppConfig>,
    storage_path: &Path,
    cluster: XtreamCluster,
    input_name: &str,
    updates: Vec<(u32, SeriesStreamProperties)>,
) -> Result<(), Error> {
    let batch = updates.into_iter().map(|(id, props)| (id, StreamProperties::Series(Box::new(props)))).collect();
    persist_input_info_batch(app_config, storage_path, cluster, input_name, batch).await
}

#[cfg(test)]
mod tests {
    use super::keep_stored_details;
    use shared::model::{StreamProperties, VideoStreamDetailProperties, VideoStreamProperties};

    fn movie(plot: Option<&str>) -> StreamProperties {
        StreamProperties::Video(Box::new(VideoStreamProperties {
            details: plot.map(|plot| VideoStreamDetailProperties {
                plot: Some(plot.into()),
                ..VideoStreamDetailProperties::default()
            }),
            ..VideoStreamProperties::default()
        }))
    }

    #[test]
    fn a_batch_without_details_keeps_the_stored_ones() {
        for (new, stored, kept) in
            [(None, Some("stored"), Some("stored")), (Some("new"), Some("stored"), Some("new")), (None, None, None)]
        {
            let mut props = movie(new);
            keep_stored_details(&mut props, &movie(stored));
            assert_eq!(props, movie(kept));
        }
    }
}
