//! Request-scoped resolution of published guide links against the viewer's Live and Video listings.
use crate::{
    epg_repository::{
        movie_guide_storage_keys, query_epg_channel, with_epg_storage_reader, with_locked_epg_storage_reader, EpgReader,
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
    path::Path,
    sync::Arc,
};
use tuliprox_core::{
    model::{
        vod_replay::{ReplayCandidates, ReplaySchedule},
        AppConfig, ConfigTarget, GuideMovieEdition, MovieLink, ProxyUserCredentials, VodCatchupChannels,
    },
    utils::FileReadGuard,
};

#[cfg(feature = "test-support")]
tokio::task_local! {
    pub static BEFORE_XMLTV_DOCUMENT_LOCK: Arc<tokio::sync::Barrier>;
}

// A replacement database may start at the same generation as its predecessor.
type PublicationId = ([u8; 16], u64);
// Do not keep a request alive indefinitely when the publisher keeps replacing the guide.
const MAX_XMLTV_ATTEMPTS: usize = 3;

#[derive(Default)]
struct GuideCandidates {
    editorial: HashSet<MovieLink>,
    replay: Vec<(Arc<str>, ReplayCandidates)>,
}

/// Independent reasons to include a published key. An editorial alias never grants replay.
#[derive(Default, Clone, Copy)]
struct ChannelMovies {
    editorial: bool,
    replay_days: Option<u16>,
}

#[derive(Default)]
pub struct XtreamGuideMovies {
    replay: VodCatchupGuide,
    metadata_scope: CatalogMovieMetadataScope,
    visible: HashMap<Arc<str>, ChannelMovies>,
    editions: HashMap<MovieLink, GuideMovieEdition>,
}

impl XtreamGuideMovies {
    fn configured(scope: &CatalogMovieMetadataScope, replay: Option<&VodCatchupChannels<'_>>) -> Self {
        Self {
            metadata_scope: scope.clone(),
            replay: replay.map(VodCatchupGuide::configured).unwrap_or_default(),
            ..Self::default()
        }
    }

    /// Return the viewer's movies and the read guard for both XMLTV passes. Never hold a guide
    /// lock while reading Live or Video: a queued publisher may need all three files.
    pub async fn for_xmltv(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        path: &Path,
        now: i64,
    ) -> Result<(Self, FileReadGuard), TuliproxError> {
        let locks = &app.file_locks;
        let Some(channels) = target.movie_guide_channels() else {
            return Ok((Self::default(), locks.read_lock(path).await));
        };
        if channels.metadata_scope().is_disabled() && !can_read_movies(app, target, user) {
            let movies = Self::configured(channels.metadata_scope(), target.vod_catchup_channels().as_ref());
            return Ok((movies, locks.read_lock(path).await));
        }

        // Start before Live: in adopted-case mode its IDs are already in the spelling of the
        // publication that produced them, not aliases we may fold against a later publication.
        let mut publication = with_epg_storage_reader(locks, path, |r| Ok(r.snapshot_identity())).await?;
        for attempt in 1..=MAX_XMLTV_ATTEMPTS {
            let movies = Self::prepare_xmltv(app, playlists, target, user, path, now, publication).await?;
            #[cfg(feature = "test-support")]
            if attempt == 1 {
                if let Ok(barrier) = BEFORE_XMLTV_DOCUMENT_LOCK.try_with(Arc::clone) {
                    barrier.wait().await;
                    barrier.wait().await;
                }
            }
            let (current, guard) = with_locked_epg_storage_reader(locks, path, |r| Ok(r.snapshot_identity())).await?;
            if let Some(movies) = movies.filter(|_| current == publication) {
                return Ok((movies, guard));
            }
            // Nothing derived from this attempt survives, including Live visibility and replay.
            log::debug!("EPG for {} changed during XMLTV preparation (attempt {attempt})", target.name);
            publication = current;
        }
        Err(TuliproxError::RepositoryEpg(format!("EPG for {} kept changing while preparing XMLTV", target.name)))
    }

    /// `None` means the publication changed after reading Live. A prepared view is only safe to
    /// stream once `for_xmltv` pins that same publication after the Video lookup.
    pub(crate) async fn prepare_xmltv(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        path: &Path,
        now: i64,
        publication: PublicationId,
    ) -> Result<Option<Self>, TuliproxError> {
        let Some(channels) = target.movie_guide_channels() else { return Ok(Some(Self::default())) };
        let replay = target.vod_catchup_channels();
        let mut movies = Self::configured(channels.metadata_scope(), replay.as_ref());
        let live = match XtreamPlaylistIterator::new(XtreamCluster::Live, app, playlists, target, None, user).await {
            Ok(live) => live,
            Err(err) => {
                log::debug!("No visible Live guide for {}: {err}", target.name);
                return Ok(Some(movies));
            }
        };
        let (_, live_keys) = live
            .into_guide_scope(|id| {
                if let Some((key, days)) = replay.as_ref().and_then(|r| r.for_playlist_id(id)) {
                    movies.visible.entry(Arc::from(key)).or_default().replay_days = Some(days);
                }
                channels.metadata_key_for_playlist_id(id)
            })
            .await;
        if live_keys.is_empty() && movies.visible.is_empty() {
            return Ok(Some(movies));
        }
        let selection = channels.visible_metadata_keys(live_keys);
        let video = can_read_movies(app, target, user);
        let prepared = with_epg_storage_reader(&app.file_locks, path, move |reader| {
            if reader.snapshot_identity() != publication {
                return Ok(None);
            }
            for key in movie_guide_storage_keys(reader, selection)? {
                movies.visible.entry(key).or_default().editorial = true;
            }
            let links = if video {
                GuideCandidates::read(reader, movies.visible.iter().map(|(key, &role)| (key, role)), now)
            } else {
                GuideCandidates::default()
            };
            Ok(Some((movies, links)))
        })
        .await?;
        let Some((mut movies, links)) = prepared else { return Ok(None) };
        movies.resolve_editions(app, playlists, target, user, links, now).await;
        Ok(Some(movies))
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
        let guide = Self { replay: VodCatchupGuide::configured(channels), ..Self::default() };
        if keys.is_empty() || !can_read_movies(app, target, user) {
            return guide.replay;
        }
        let Some(storage) = xtream_get_storage_path(&app.config.load(), &target.name) else { return guide.replay };
        let path = xtream_get_epg_file_path_for_target(&storage);
        let result = with_epg_storage_reader(&app.file_locks, &path, move |reader| {
            let replay = keys.iter().filter_map(|key| {
                Some((
                    key,
                    ChannelMovies { editorial: false, replay_days: Some(guide.replay.days_for_guide_key(key)?) },
                ))
            });
            let links = GuideCandidates::read(reader, replay, now);
            Ok((guide, links))
        })
        .await;
        match result {
            Ok((mut guide, links)) => {
                guide.resolve_editions(app, playlists, target, user, links, now).await;
                guide.replay
            }
            Err(err) => {
                log::debug!("{err}");
                VodCatchupGuide::configured(channels)
            }
        }
    }

    pub fn includes_channel(&self, id: &str) -> bool {
        !self.metadata_scope.covers(id) || self.visible.contains_key(id)
    }

    pub fn has_editions(&self) -> bool { !self.editions.is_empty() }

    pub fn edition(&self, channel_id: &str, programme: &EpgProgramme) -> Option<&GuideMovieEdition> {
        if !self.visible.get(channel_id)?.editorial {
            return None;
        }
        self.editions.get(&MovieLink::from_programme(programme)?)
    }

    pub fn archive(&self, channel: &EpgChannel) -> Option<VodChannelArchive> { self.replay.archive(channel) }

    async fn resolve_editions(
        &mut self,
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        links: GuideCandidates,
        now: i64,
    ) {
        let GuideCandidates { editorial, replay } = links;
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
}

impl GuideCandidates {
    /// Keep the links for Video lookup, not the schedules of every visible channel.
    fn read<'a>(
        reader: &mut EpgReader,
        channels: impl Iterator<Item = (&'a Arc<str>, ChannelMovies)>,
        now: i64,
    ) -> Self {
        let mut links = Self::default();
        for (key, movies) in channels {
            let channel = match query_epg_channel(reader, key) {
                Ok(Some(channel)) => channel,
                Ok(None) => continue,
                Err(err) => {
                    log::warn!("Skipping unreadable EPG channel {key}: {err}");
                    continue;
                }
            };
            if movies.editorial {
                links.editorial.extend(channel.programmes.iter().filter_map(MovieLink::from_programme));
            }
            let Some(days) = movies.replay_days else { continue };
            let candidates = ReplaySchedule::new(&channel.programmes).candidates(days, now);
            if !candidates.is_empty() {
                links.replay.push((Arc::clone(key), candidates));
            }
        }
        links
    }
}

fn can_read_movies(app: &AppConfig, target: &ConfigTarget, user: &ProxyUserCredentials) -> bool {
    user.allows_cluster(XtreamCluster::Video)
        && user.allows_cluster(XtreamCluster::Live)
        && !app.skipped_playlist_clusters(&target.name).contains(ClusterFlags::Live)
}
