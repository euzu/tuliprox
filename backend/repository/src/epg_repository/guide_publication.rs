use crate::{get_file_path_for_db_index, visit_xtream_cluster_entries, xtream_get_file_path};
use shared::{
    error::TuliproxError,
    model::{ClusterFlags, ExactIntervalPolicy, PlaylistGroup, StreamProperties, VirtualId, XtreamCluster},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::{
    model::{ConfigTarget, Epg, PublishedMovieEditions},
    utils::FileLockManager,
};

/// Which catalogue this output can use to link guide airings. Only an ordinary Xtream
/// refresh that retains a missing Video cluster is allowed to read the published database.
pub(super) enum GuidePublication<'a> {
    Provider,
    XtreamOutputOnly,
    XtreamRetainMissing { locks: &'a FileLockManager, video_db: PathBuf },
}

impl<'a> GuidePublication<'a> {
    pub(super) fn xtream_refresh(
        locks: &'a FileLockManager,
        storage: &Path,
        replace_empty_clusters: ClusterFlags,
    ) -> Self {
        if replace_empty_clusters.contains(ClusterFlags::Vod) {
            Self::XtreamOutputOnly
        } else {
            Self::XtreamRetainMissing { locks, video_db: xtream_get_file_path(storage, XtreamCluster::Video) }
        }
    }

    pub(super) async fn project(
        self,
        guide: &Epg,
        target: &ConfigTarget,
        view: &[PlaylistGroup],
    ) -> Result<Epg, TuliproxError> {
        let mut guide = guide.clone();
        let Some(channels) = target.vod_catchup_channels() else { return Ok(guide) };
        let configured = |id: &str| channels.for_guide_id(id).is_some();
        if !guide.children.iter().any(|channel| configured(&channel.id)) {
            return Ok(guide);
        }
        let editions = match self {
            Self::Provider => {
                for channel in &mut guide.children {
                    if configured(&channel.id) && channel.has_exact_interval_duplicates() {
                        Arc::make_mut(channel).merge_exact_intervals(ExactIntervalPolicy::SourcePriority);
                    }
                }
                return Ok(guide);
            }
            Self::XtreamOutputOnly => editions_in_view(view).unwrap_or_default(),
            Self::XtreamRetainMissing { locks, video_db } => match editions_in_view(view) {
                Some(editions) => editions,
                None => read_retained_editions(locks, video_db).await?,
            },
        };
        for channel in &mut guide.children {
            if configured(&channel.id) {
                editions.project_channel(Arc::make_mut(channel));
            }
        }
        Ok(guide)
    }
}

/// None means the output has no Video rows, not that none of its movies have a TMDB ID.
fn editions_in_view(view: &[PlaylistGroup]) -> Option<PublishedMovieEditions> {
    // Match the Xtream writer: the last row for each VID owns its ordinal and metadata.
    let mut by_id = HashMap::new();
    for item in view.iter().flat_map(|group| &group.channels) {
        if item.header.xtream_cluster == XtreamCluster::Video {
            by_id.insert(item.header.virtual_id, item);
        }
    }
    if by_id.is_empty() {
        return None;
    }
    let mut video: Vec<_> = by_id.into_values().collect();
    video.sort_unstable_by_key(|item| (item.header.source_ordinal, item.header.virtual_id));
    let mut editions = PublishedMovieEditions::default();
    for item in video {
        editions.record(item.header.item_type, item.get_tmdb_id(), item.header.virtual_id);
    }
    Some(editions)
}

/// Read in `get_vod_streams` order, before acquiring the EPG lock. A missing database
/// has no editions; an existing database that cannot be opened is a publication error.
async fn read_retained_editions(
    locks: &FileLockManager,
    path: PathBuf,
) -> Result<PublishedMovieEditions, TuliproxError> {
    let lock = locks.read_lock(&path).await;
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let mut editions = PublishedMovieEditions::default();
        let read_error = |err| TuliproxError::RepositoryEpg(format!("Reading VOD catalogue {}: {err}", path.display()));
        if path.try_exists().map_err(read_error)? {
            let index = get_file_path_for_db_index(&path);
            visit_xtream_cluster_entries(&path, &index, XtreamCluster::Video, |key, item| {
                let tmdb = item.additional_properties.as_ref().and_then(StreamProperties::get_tmdb_id);
                editions.record(item.item_type, tmdb, VirtualId::new(key));
                true
            })?;
        }
        Ok(editions)
    })
    .await
    .map_err(|err| TuliproxError::RepositoryEpg(format!("Reading published movies: {err}")))?
}
