//! Request-scoped resolution of published guide links against the viewer's Live and Video listings.
use crate::{
    epg_repository::{
        epg_resolve_playlist_aliases, query_epg_channel, with_epg_storage_reader, with_locked_epg_storage_reader,
    },
    xtream_get_epg_file_path_for_target, xtream_get_storage_path, PlaylistStorageState, VodCatchupGuide,
    VodChannelArchive, XtreamPlaylistIterator, XtreamUserItemLookup,
};
use shared::{
    error::TuliproxError,
    model::{CatalogMovieMetadataScope, ClusterFlags, EpgChannel, EpgProgramme, XtreamCluster},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::{
    model::{
        vod_replay::{ReplayCandidates, ReplaySchedule},
        AppConfig, ConfigTarget, GuideMovieEdition, MovieLink, ProxyUserCredentials, VodCatchupChannels,
    },
    utils::{canonicalize_output_epg_id, FileLockManager, FileReadGuard},
};

fn guide_path(app: &AppConfig, target: &ConfigTarget) -> Option<PathBuf> {
    xtream_get_storage_path(&app.config.load(), &target.name)
        .map(|storage| xtream_get_epg_file_path_for_target(&storage))
}

#[derive(Default)]
struct GuideCandidates {
    editorial: HashSet<MovieLink>,
    replay: Vec<(Arc<str>, ReplayCandidates)>,
}

/// The viewer's Live spellings survive a refresh; their resolved guide keys do not.
struct PlaylistAliases {
    live_ids: Arc<[Arc<str>]>,
    resolved_in: Option<([u8; 16], u64)>,
}

#[derive(Default)]
pub struct XtreamGuideMovies {
    replay: VodCatchupGuide,
    metadata_scope: CatalogMovieMetadataScope,
    /// A channel covered by the scope must be proven visible even for a viewer without VOD.
    visible_metadata: HashSet<Arc<str>>,
    /// Explicit replay keys for visible Live IDs in whole-guide alias mode, independent of editorial matches.
    visible_replay_keys: HashSet<Arc<str>>,
    aliases: Option<PlaylistAliases>,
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
        let replay_channels = target.vod_catchup_channels();
        let mut guide = Self {
            replay: replay_channels.as_ref().map(VodCatchupGuide::configured).unwrap_or_default(),
            metadata_scope: channels.metadata_scope().clone(),
            ..Self::default()
        };
        if guide.metadata_scope.is_disabled() && !user.allows_cluster(XtreamCluster::Video) {
            return guide;
        }
        let live = match XtreamPlaylistIterator::new(XtreamCluster::Live, app, playlists, target, None, user).await {
            Ok(live) => live,
            Err(err) => {
                log::debug!("No visible Live guide for {}: {err}", target.name);
                return guide;
            }
        };
        let (_, live_keys) = match channels.metadata_scope() {
            CatalogMovieMetadataScope::Channels(_) => {
                live.into_guide_scope(|id| channels.explicit_key_for_playlist_id(id)).await
            }
            CatalogMovieMetadataScope::All => {
                let case = target.epg_id_case();
                live.into_guide_scope(|id| (!id.is_empty()).then(|| canonicalize_output_epg_id(id, case))).await
            }
        };
        let keys = if !live_keys.is_empty() && channels.needs_published_aliases() {
            if let Some(replay) = replay_channels {
                guide.visible_replay_keys = live_keys
                    .iter()
                    .filter_map(|id| replay.for_playlist_id(id).map(|(key, _)| Arc::from(key)))
                    .collect();
            }
            guide.aliases = Some(PlaylistAliases { live_ids: live_keys.into(), resolved_in: None });
            let Some(path) = guide_path(app, target) else { return guide };
            if let Err(err) = guide.lock_xmltv_publication(&app.file_locks, &path).await {
                log::debug!("{err}");
                return guide;
            }
            guide.visible_metadata.union(&guide.visible_replay_keys).cloned().collect()
        } else {
            guide.visible_metadata = live_keys.iter().filter(|id| guide.metadata_scope.covers(id)).cloned().collect();
            live_keys
        };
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

    /// Bind visibility to the EPG that XMLTV will read. Keep the guard through both document passes.
    pub async fn lock_xmltv_publication(
        &mut self,
        locks: &FileLockManager,
        path: &Path,
    ) -> Result<FileReadGuard, TuliproxError> {
        let Some(aliases) = &mut self.aliases else { return Ok(locks.read_lock(path).await) };
        let previous = aliases.resolved_in;
        let live_ids = Arc::clone(&aliases.live_ids);
        let (update, guard) = with_locked_epg_storage_reader(locks, path, move |reader| {
            let publication = reader.snapshot_identity();
            // A new database can start at the same generation. Compare its ID as well before reusing aliases.
            if previous == Some(publication) {
                return Ok(None);
            }
            Ok(Some((publication, epg_resolve_playlist_aliases(reader, &live_ids)?)))
        })
        .await?;
        if let Some((publication, keys)) = update {
            self.visible_metadata = keys;
            aliases.resolved_in = Some(publication);
        }
        Ok(guard)
    }

    pub fn includes_channel(&self, id: &str) -> bool {
        !self.metadata_scope.covers(id) || self.visible_metadata.contains(id) || self.visible_replay_keys.contains(id)
    }

    pub fn has_editions(&self) -> bool { !self.editions.is_empty() }

    pub fn edition(&self, channel_id: &str, programme: &EpgProgramme) -> Option<&GuideMovieEdition> {
        if !self.visible_metadata.contains(channel_id) {
            return None;
        }
        self.editions.get(&MovieLink::from_programme(programme)?)
    }

    pub fn archive(&self, channel: &EpgChannel) -> Option<VodChannelArchive> { self.replay.archive(channel) }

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
        let Some(path) = guide_path(app, target) else { return };
        let GuideCandidates { editorial, replay } = match self.read_candidates(&app.file_locks, &path, keys, now).await
        {
            Ok(links) => links,
            Err(err) => {
                log::debug!("{err}");
                return;
            }
        };
        if editorial.is_empty() && replay.is_empty() {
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

    /// Keep the links for Video lookup, not the schedules of every visible channel.
    async fn read_candidates(
        &self,
        locks: &FileLockManager,
        path: &Path,
        keys: Vec<Arc<str>>,
        now: i64,
    ) -> Result<GuideCandidates, TuliproxError> {
        let channels: Vec<_> = keys
            .into_iter()
            .map(|key| {
                let metadata = self.visible_metadata.contains(&key);
                let days = self.replay.days_for_guide_key(&key);
                (key, metadata, days)
            })
            .collect();
        with_epg_storage_reader(locks, path, move |reader| {
            let mut links = GuideCandidates::default();
            for (key, metadata, days) in channels {
                let channel = match query_epg_channel(reader, &key) {
                    Ok(Some(channel)) => channel,
                    Ok(None) => continue,
                    Err(err) => {
                        log::warn!("Skipping unreadable EPG channel {key}: {err}");
                        continue;
                    }
                };
                if metadata {
                    links.editorial.extend(channel.programmes.iter().filter_map(MovieLink::from_programme));
                }
                let Some(days) = days else { continue };
                let candidates = ReplaySchedule::new(&channel.programmes).candidates(days, now);
                if !candidates.is_empty() {
                    links.replay.push((key, candidates));
                }
            }
            Ok(links)
        })
        .await
    }
}
