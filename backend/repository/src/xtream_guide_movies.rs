//! Request-scoped resolution of published guide links against the viewer's Live and Video listings.
use crate::{
    epg_repository::epg_query_channel_results_by_storage_key, xtream_get_epg_file_path_for_target,
    xtream_get_storage_path, PlaylistStorageState, VodCatchupGuide, VodChannelArchive, XtreamPlaylistIterator,
    XtreamUserItemLookup,
};
use shared::model::{ClusterFlags, EpgChannel, EpgProgramme, XtreamCluster};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_core::model::{
    vod_replay::ReplaySchedule, AppConfig, ConfigTarget, GuideMovieEdition, MovieLink, ProxyUserCredentials,
    VodCatchupChannels,
};

#[derive(Default)]
pub struct XtreamGuideMovies {
    replay: VodCatchupGuide,
    /// A configured channel must be proven visible even when the viewer cannot see any films.
    metadata_channels: HashMap<Arc<str>, bool>,
    editions: HashMap<MovieLink, GuideMovieEdition>,
}

impl XtreamGuideMovies {
    pub async fn for_xmltv(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        now: i64,
    ) -> Self {
        let Some(channels) = target.movie_guide_channels() else { return Self::default() };
        let mut guide = Self {
            replay: target.vod_catchup_channels().as_ref().map(VodCatchupGuide::configured).unwrap_or_default(),
            metadata_channels: channels.metadata_keys().map(|id| (Arc::from(id), false)).collect(),
            editions: HashMap::new(),
        };
        if guide.metadata_channels.is_empty() && !user.allows_cluster(XtreamCluster::Video) {
            return guide;
        }
        let live = match XtreamPlaylistIterator::new(XtreamCluster::Live, app, playlists, target, None, user).await {
            Ok(live) => live,
            Err(err) => {
                log::debug!("No visible Live guide for {}: {err}", target.name);
                return guide;
            }
        };
        let (_, keys) = live.into_guide_scope(|id| channels.key_for_playlist_id(id)).await;
        for key in &keys {
            if let Some(visible) = guide.metadata_channels.get_mut(key) {
                *visible = true;
            }
        }
        guide.resolve(app, playlists, target, user, keys, now).await;
        guide
    }

    pub(crate) async fn for_replay_listing(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        channels: &VodCatchupChannels<'_>,
        keys: Vec<Arc<str>>,
        now: i64,
    ) -> VodCatchupGuide {
        let mut guide = Self { replay: VodCatchupGuide::configured(channels), ..Self::default() };
        guide.resolve(app, playlists, target, user, keys, now).await;
        guide.replay
    }

    pub fn includes_channel(&self, id: &str) -> bool { self.metadata_channels.get(id).copied().unwrap_or(true) }

    pub fn has_editions(&self) -> bool { !self.editions.is_empty() }

    pub fn edition(&self, channel_id: &str, programme: &EpgProgramme) -> Option<&GuideMovieEdition> {
        if self.metadata_channels.get(channel_id) != Some(&true) {
            return None;
        }
        self.editions.get(&MovieLink::from_programme(programme)?)
    }

    pub fn archive(&self, channel: &EpgChannel) -> Option<VodChannelArchive> { self.replay.archive(channel) }

    pub(crate) fn into_archive(self) -> VodCatchupGuide { self.replay }

    /// The Live reader has been released. Read guide links and then Video, without nested read guards.
    async fn resolve(
        &mut self,
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        keys: Vec<Arc<str>>,
        now: i64,
    ) {
        if keys.is_empty()
            || !user.allows_cluster(XtreamCluster::Video)
            || !user.allows_cluster(XtreamCluster::Live)
            || app.skipped_playlist_clusters(&target.name).contains(ClusterFlags::Live)
        {
            return;
        }
        let Some(storage) = xtream_get_storage_path(&app.config.load(), &target.name) else { return };
        let path = xtream_get_epg_file_path_for_target(&storage);
        let guides = match epg_query_channel_results_by_storage_key(&app.file_locks, &path, keys).await {
            Ok(guides) => guides,
            Err(err) => {
                log::debug!("{err}");
                return;
            }
        };
        let mut replay = Vec::new();
        let mut editorial = HashSet::new();
        for (key, result) in guides {
            let channel = match result {
                Ok(Some(channel)) => channel,
                Ok(None) => continue,
                Err(err) => {
                    log::warn!("Skipping unreadable EPG channel {key}: {err}");
                    continue;
                }
            };
            if self.metadata_channels.get(&key) == Some(&true) {
                editorial.extend(channel.programmes.iter().filter_map(MovieLink::from_programme));
            }
            if let Some(days) = self.replay.days_for_guide_key(&key) {
                replay.push((key, ReplaySchedule::new(&channel.programmes).candidates(days, now)));
            }
        }
        if editorial.is_empty() && replay.iter().all(|(_, rows)| rows.is_empty()) {
            return;
        }
        let replace_rating = !editorial.is_empty() && app.config.load().replace_xtream_rating();
        let lookup = XtreamUserItemLookup::new(app, playlists, target, user, &[XtreamCluster::Video]).await;
        let links = editorial.iter().chain(replay.iter().flat_map(|(_, rows)| rows.movies()));
        let visible = lookup
            .visible_movies(links, |link, item| {
                if editorial.contains(link) {
                    if let Some(edition) = GuideMovieEdition::from_published(item, replace_rating) {
                        self.editions.insert(link.clone(), edition);
                    }
                }
                item.virtual_id
            })
            .await;
        if !replay.is_empty() {
            self.replay.set_visible_airings(replay, visible, now);
        }
    }
}
