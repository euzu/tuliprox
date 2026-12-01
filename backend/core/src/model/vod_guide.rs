use shared::model::{EpgChannel, ExactIntervalPolicy, PlaylistItemType, VirtualId, VodMovieIds};
use std::collections::HashMap;

/// The target's published movie editions, in playlist order per TMDB ID.
/// Linking an airing records candidates, not a viewer's permission to play them.
#[derive(Default)]
pub struct PublishedMovieEditions {
    by_tmdb: HashMap<u32, VodMovieIds>,
}

impl PublishedMovieEditions {
    pub fn record(&mut self, kind: PlaylistItemType, tmdb: Option<u32>, edition: VirtualId) {
        if !kind.is_video() || edition.is_unset() {
            return;
        }
        if let Some(movie) = tmdb.filter(|id| *id > 0) {
            self.by_tmdb.entry(movie).and_modify(|ids| ids.add_edition(edition)).or_insert(VodMovieIds::One(edition));
        }
    }

    /// Rebuild the links of a VOD-backed Xtream channel. Neither an old link nor a
    /// provider catchup ID is evidence that the airing names a currently published movie.
    pub fn project_channel(&self, channel: &mut EpgChannel) {
        channel.programmes.sort_by_key(|row| (row.start, row.stop));
        channel.merge_exact_intervals(ExactIntervalPolicy::PreserveDistinctAirings);
        for airing in &mut channel.programmes {
            airing.catchup_id = None;
            airing.vod_movie_ids = airing.tmdb_movie_id().and_then(|id| self.by_tmdb.get(&id).cloned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{EpgEpisodeNum, EpgProgramme};

    #[test]
    fn vod_catchup_projects_only_ordered_movie_editions_onto_their_own_airings() {
        let mut editions = PublishedMovieEditions::default();
        for (kind, tmdb, vid) in [
            (PlaylistItemType::Series, Some(42), 1),
            (PlaylistItemType::Video, Some(42), 0),
            (PlaylistItemType::Video, None, 2),
            (PlaylistItemType::LocalVideo, Some(42), 17),
            (PlaylistItemType::Video, Some(42), 8),
            (PlaylistItemType::Video, Some(42), 17),
        ] {
            editions.record(kind, tmdb, VirtualId::new(vid));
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
        editions.project_channel(&mut channel);
        let rows = &channel.programmes;
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row.catchup_id.is_none()));
        assert!(rows[0].vod_movie_ids.is_none());
        assert_eq!(rows[1].vod_movie_ids.as_ref().unwrap().as_slice(), [17, 8].map(VirtualId::new));
        assert!(rows[2].vod_movie_ids.is_none());
    }
}
