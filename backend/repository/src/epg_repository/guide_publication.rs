use crate::{get_file_path_for_db_index, visit_xtream_cluster_entries, xtream_get_file_path};
use shared::{
    error::TuliproxError,
    model::{
        ClusterFlags, EpgChannel, ExactIntervalPolicy, PlaylistGroup, PlaylistItemType, StreamProperties, TargetType,
        VirtualId, VodMovieIds, XtreamCluster,
    },
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::{
    model::{ConfigTarget, Epg, MovieGuideArchive},
    utils::FileLockManager,
};

type MovieEditions = HashMap<u32, VodMovieIds>;

fn record_movie_edition(editions: &mut MovieEditions, kind: PlaylistItemType, tmdb: Option<u32>, edition: VirtualId) {
    if !kind.is_video() || edition.is_unset() {
        return;
    }
    if let Some(movie) = tmdb.filter(|id| *id > 0) {
        editions.entry(movie).and_modify(|ids| ids.add_edition(edition)).or_insert(VodMovieIds::One(edition));
    }
}

/// Link each source airing before a provider merge can backfill episode numbers from a sibling.
/// Backfill preserves the winner's links. Only a catalogue-backed archive replaces provider markers.
fn project_channel(editions: &MovieEditions, channel: &mut EpgChannel, archive: MovieGuideArchive) {
    channel.programmes.sort_by_key(|row| (row.start, row.stop));
    for airing in &mut channel.programmes {
        airing.vod_movie_ids = airing.tmdb_movie_id().and_then(|id| editions.get(&id).cloned());
        if archive == MovieGuideArchive::VodCatalogue {
            airing.catchup_id = None;
        }
    }
    channel.merge_exact_intervals(match archive {
        MovieGuideArchive::Provider => ExactIntervalPolicy::SourcePriority,
        MovieGuideArchive::VodCatalogue => ExactIntervalPolicy::PreserveDistinctAirings,
    });
}

pub(super) fn retained_video_db_for_refresh<'a>(
    locks: &'a FileLockManager,
    storage: &Path,
    replace_empty_clusters: ClusterFlags,
) -> Option<(&'a FileLockManager, PathBuf)> {
    (!replace_empty_clusters.contains(ClusterFlags::Vod))
        .then(|| (locks, xtream_get_file_path(storage, XtreamCluster::Video)))
}

pub(super) async fn project_guide_for_output(
    guide: &Epg,
    target: &ConfigTarget,
    output_type: TargetType,
    view: &[PlaylistGroup],
    retained_video: Option<(&FileLockManager, PathBuf)>,
) -> Result<Epg, TuliproxError> {
    let mut guide = guide.clone();
    let Some(channels) = target.movie_guide_channels() else { return Ok(guide) };
    let configured = |id: &str| channels.archive_for_guide_id(id).is_some();
    if output_type != TargetType::Xtream {
        for channel in &mut guide.children {
            if configured(&channel.id) && channel.has_exact_interval_duplicates() {
                Arc::make_mut(channel).merge_exact_intervals(ExactIntervalPolicy::SourcePriority);
            }
        }
        return Ok(guide);
    }
    // A guide with no matching channel must not depend on the retained Video database.
    if !guide.children.iter().any(|channel| configured(&channel.id)) {
        return Ok(guide);
    }

    let editions = if let Some(editions) = editions_in_view(view) {
        editions
    } else if let Some((locks, video_db)) = retained_video {
        read_retained_editions(locks, video_db).await?
    } else {
        MovieEditions::new()
    };
    for channel in &mut guide.children {
        if let Some(archive) = channels.archive_for_guide_id(&channel.id) {
            project_channel(&editions, Arc::make_mut(channel), archive);
        }
    }
    Ok(guide)
}

/// None means the output has no Video rows, not that none of its movies have a TMDB ID.
fn editions_in_view(view: &[PlaylistGroup]) -> Option<MovieEditions> {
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
    let mut editions = MovieEditions::new();
    for item in video {
        record_movie_edition(&mut editions, item.header.item_type, item.get_tmdb_id(), item.header.virtual_id);
    }
    Some(editions)
}

/// Read in `get_vod_streams` order, before acquiring the EPG lock. A missing database
/// has no editions; an existing database that cannot be opened is a publication error.
async fn read_retained_editions(locks: &FileLockManager, path: PathBuf) -> Result<MovieEditions, TuliproxError> {
    let lock = locks.read_lock(&path).await;
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let mut editions = MovieEditions::new();
        let read_error = |err| TuliproxError::RepositoryEpg(format!("Reading VOD catalogue {}: {err}", path.display()));
        if path.try_exists().map_err(read_error)? {
            let index = get_file_path_for_db_index(&path);
            visit_xtream_cluster_entries(&path, &index, XtreamCluster::Video, |key, item| {
                let tmdb = item.additional_properties.as_ref().and_then(StreamProperties::get_tmdb_id);
                record_movie_edition(&mut editions, item.item_type, tmdb, VirtualId::new(key));
                true
            })?;
        }
        Ok(editions)
    })
    .await
    .map_err(|err| TuliproxError::RepositoryEpg(format!("Reading published movies: {err}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{EpgEpisodeNum, EpgProgramme};

    #[test]
    fn vod_catchup_projects_only_ordered_movie_editions_onto_their_own_airings() {
        let mut editions = MovieEditions::new();
        for (kind, tmdb, vid) in [
            (PlaylistItemType::Series, Some(42), 1),
            (PlaylistItemType::Video, Some(42), 0),
            (PlaylistItemType::Video, None, 2),
            (PlaylistItemType::LocalVideo, Some(42), 17),
            (PlaylistItemType::Video, Some(42), 8),
            (PlaylistItemType::Video, Some(42), 17),
        ] {
            record_movie_edition(&mut editions, kind, tmdb, VirtualId::new(vid));
        }
        let mut channel = EpgChannel::new("festival".into());
        for (title, reference) in [("News", None), ("Film", Some("movie/42")), ("Removed", Some("movie/71"))] {
            let mut airing =
                EpgProgramme::new_all(10, 20, channel.id.clone(), Some(title.into()), None, Some("provider".into()));
            airing.vod_movie_ids = Some(VodMovieIds::One(VirtualId::new(91)));
            if let Some(reference) = reference {
                airing
                    .episode_nums
                    .push(EpgEpisodeNum { system: Some("themoviedb.org".into()), value: reference.into() });
            }
            channel.programmes.push(airing);
        }
        project_channel(&editions, &mut channel, MovieGuideArchive::VodCatalogue);
        let rows = &channel.programmes;
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.catchup_id.is_none()));
        assert!(rows[0].vod_movie_ids.is_none());
        assert_eq!(rows[1].vod_movie_ids.as_ref().unwrap().as_slice(), [17, 8].map(VirtualId::new));
        assert!(rows[2].vod_movie_ids.is_none());
    }
}
