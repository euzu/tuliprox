//! Request-scoped resolution of published guide links against the viewer's Live and Video listings.
use crate::{
    epg_repository::{
        movie_guide_storage_keys, query_epg_channel, with_epg_storage_reader, with_locked_epg_storage_reader, EpgReader,
    },
    playlist_repository::observe_guide_publication,
    xtream_get_epg_file_path_for_target, xtream_get_storage_path, PlaylistStorageState, ReplayAvailability,
    VodCatchupGuide, VodChannelArchive, XtreamPlaylistIterator, XtreamUserItemLookup,
};
use shared::{
    error::TuliproxError,
    model::{CatalogMovieMetadataScope, ClusterFlags, EpgChannel, EpgProgramme, TargetType, XtreamCluster},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    num::NonZeroU16,
    path::{Path, PathBuf},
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
    pub static XMLTV_DOCUMENT_LOCK_PAUSE_ATTEMPTS: usize;
    pub static XMLTV_ATTEMPT_COUNT: Arc<std::sync::atomic::AtomicUsize>;
}

#[cfg(feature = "test-support")]
async fn pause_before_document_lock(attempt: usize) {
    let _ = XMLTV_ATTEMPT_COUNT.try_with(|count| count.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    if attempt <= XMLTV_DOCUMENT_LOCK_PAUSE_ATTEMPTS.try_with(|attempts| *attempts).unwrap_or(1) {
        if let Ok(barrier) = BEFORE_XMLTV_DOCUMENT_LOCK.try_with(Arc::clone) {
            barrier.wait().await;
            barrier.wait().await;
        }
    }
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

/// An editorial alias never grants replay; the window must come from the Live replay selection.
#[derive(Clone, Copy)]
enum ChannelMovies {
    CatalogMetadata { replay_days: Option<NonZeroU16> },
    ReplayOnly { days: NonZeroU16 },
}

#[derive(Default)]
pub struct XtreamGuideMovies {
    // The content filter covers all clusters, including channels outside the editorial selection.
    content_ids: Option<HashSet<String>>,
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

    /// An unenriched document still uses the content filter of the selected output.
    pub async fn broadcast_xmltv(
        app: &AppConfig,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        output: TargetType,
    ) -> Self {
        let content_ids = crate::guide_visibility::collect_visible_epg_channel_ids(app, target, user, output).await;
        Self { content_ids, ..Self::default() }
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
            return Self::for_broadcast_xmltv(app, target, user, TargetType::Xtream, path).await;
        };
        if user.t_filter.is_none() && channels.metadata_scope().is_disabled() && !can_read_movies(app, target, user) {
            let movies = Self::configured(channels.metadata_scope(), target.vod_catchup_channels().as_ref());
            return Ok((movies, locks.read_lock(path).await));
        }

        // Start before Live: in adopted-case mode its IDs are already in the spelling of the
        // publication that produced them, not aliases we may fold against a later publication.
        for attempt in 1..=MAX_XMLTV_ATTEMPTS {
            let target_view = observe_guide_publication(app, target).await?;
            let publication = with_epg_storage_reader(locks, path, |r| Ok(r.snapshot_identity())).await?;
            let movies = Self::prepare_xmltv(app, playlists, target, user, path, now, publication).await?;
            #[cfg(feature = "test-support")]
            pause_before_document_lock(attempt).await;
            let (current, guard) = with_locked_epg_storage_reader(locks, path, |r| Ok(r.snapshot_identity())).await?;
            if let Some(movies) = movies.filter(|_| current == publication && target_view.is_current()) {
                return Ok((movies, guard));
            }
            // Nothing derived from this attempt survives, including Live visibility and replay.
            log::debug!("Guide for {} changed during XMLTV preparation (attempt {attempt})", target.name);
        }
        Err(TuliproxError::RepositoryEpg(format!("Guide for {} kept changing while preparing XMLTV", target.name)))
    }

    /// Broadcast view without catalogue movie metadata, pinned to one target publication when a
    /// content filter selects the channels. Never holds a guide lock while scanning the rows.
    pub async fn for_broadcast_xmltv(
        app: &Arc<AppConfig>,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        output: TargetType,
        path: &Path,
    ) -> Result<(Self, FileReadGuard), TuliproxError> {
        let locks = &app.file_locks;
        let view = || Self::broadcast_xmltv(app, target, user, output);
        if user.t_filter.is_none() {
            return Ok((view().await, locks.read_lock(path).await));
        }
        let mut attempt = 1;
        loop {
            let target_view = match observe_guide_publication(app, target).await {
                Ok(target_view) => target_view,
                Err(err) => {
                    log::debug!("Cannot observe the guide publication for {}: {err}", target.name);
                    return Ok((view().await, locks.read_lock(path).await));
                }
            };
            let publication = with_epg_storage_reader(locks, path, |r| Ok(r.snapshot_identity())).await?;
            let movies = view().await;
            #[cfg(feature = "test-support")]
            pause_before_document_lock(attempt).await;
            let (current, guard) = with_locked_epg_storage_reader(locks, path, |r| Ok(r.snapshot_identity())).await?;
            if current == publication && target_view.is_current() {
                return Ok((movies, guard));
            }
            if attempt == MAX_XMLTV_ATTEMPTS {
                log::debug!(
                    "Guide for {} changed during XMLTV preparation (attempt {attempt}); serving the broadcast view",
                    target.name
                );
                return Ok((movies, guard));
            }
            log::debug!("Guide for {} changed during XMLTV preparation (attempt {attempt})", target.name);
            drop(guard);
            attempt += 1;
        }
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
        let Some(channels) = target.movie_guide_channels() else {
            return Ok(Some(Self::broadcast_xmltv(app, target, user, TargetType::Xtream).await));
        };
        let replay = target.vod_catchup_channels();
        let mut movies = Self::configured(channels.metadata_scope(), replay.as_ref());
        if !matches!(channels.metadata_scope(), CatalogMovieMetadataScope::All) {
            movies.content_ids =
                crate::guide_visibility::collect_visible_epg_channel_ids(app, target, user, TargetType::Xtream).await;
        }
        if channels.metadata_scope().is_disabled() && !can_read_movies(app, target, user) {
            return Ok(Some(movies));
        }
        let live = match XtreamPlaylistIterator::new(XtreamCluster::Live, app, playlists, target, None, user).await {
            Ok(live) => live,
            Err(err) => {
                log::debug!("No visible Live guide for {}: {err}", target.name);
                return Ok(Some(movies));
            }
        };
        let (_, scope) = live.into_guide_scope(Some(&channels), replay.as_ref()).await;
        if scope.metadata_ids.is_empty() && scope.replay_windows.is_empty() {
            return Ok(Some(movies));
        }
        let selection = channels.visible_metadata_keys(scope.metadata_ids.into_iter().collect());
        let video = can_read_movies(app, target, user);
        let prepared = with_epg_storage_reader(&app.file_locks, path, move |reader| {
            if reader.snapshot_identity() != publication {
                return Ok(None);
            }
            let mut replay_windows = scope.replay_windows;
            movies.replay.set_windows(replay_windows.iter().map(|(key, days)| (Arc::clone(key), days.get())));
            for key in movie_guide_storage_keys(reader, selection)? {
                let replay_days = replay_windows.remove(&key);
                movies.visible.insert(key, ChannelMovies::CatalogMetadata { replay_days });
            }
            for (key, days) in replay_windows {
                movies.visible.insert(key, ChannelMovies::ReplayOnly { days });
            }
            let mut links = GuideCandidates::default();
            if video {
                for (key, &role) in &movies.visible {
                    links.read_channel(reader, key, role, now);
                }
            }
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
        replay_windows: BTreeMap<Arc<str>, NonZeroU16>,
        now: i64,
    ) -> ReplayListingRead {
        let configured = || ReplayListingRead { availability: ReplayAvailability::configured(channels), epg: None };
        if replay_windows.is_empty() || !can_read_movies(app, target, user) {
            return configured();
        }
        let Some(storage) = xtream_get_storage_path(&app.config.load(), &target.name) else { return configured() };
        let path = xtream_get_epg_file_path_for_target(&storage);
        let result = with_epg_storage_reader(&app.file_locks, &path, move |reader| {
            let mut links = GuideCandidates::default();
            for (key, days) in replay_windows {
                links.read_channel(reader, &key, ChannelMovies::ReplayOnly { days }, now);
            }
            Ok((reader.snapshot_identity(), links))
        })
        .await;
        match result {
            Ok((publication, links)) => {
                let mut guide = Self { replay: VodCatchupGuide::configured(channels), ..Self::default() };
                guide.resolve_editions(app, playlists, target, user, links, now).await;
                ReplayListingRead { availability: guide.replay.into_availability(), epg: Some((path, publication)) }
            }
            Err(err) => {
                log::debug!("{err}");
                configured()
            }
        }
    }

    pub fn includes_channel(&self, id: &str) -> bool {
        (!self.metadata_scope.covers(id) || self.visible.contains_key(id))
            && self.content_ids.as_ref().is_none_or(|ids| ids.contains(&id.to_lowercase()))
    }

    pub fn has_editions(&self) -> bool { !self.editions.is_empty() }

    pub fn edition(&self, channel_id: &str, programme: &EpgProgramme) -> Option<&GuideMovieEdition> {
        let ChannelMovies::CatalogMetadata { .. } = self.visible.get(channel_id)? else { return None };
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

pub(crate) struct ReplayListingRead {
    availability: ReplayAvailability,
    epg: Option<(PathBuf, PublicationId)>,
}

impl ReplayListingRead {
    /// A guide-only refresh does not have to replace the Live or Video playlists.
    pub(crate) async fn checked(self, app: &AppConfig) -> Option<ReplayAvailability> {
        if let Some((path, expected)) = self.epg {
            let current = with_epg_storage_reader(&app.file_locks, &path, |r| Ok(r.snapshot_identity())).await;
            if !current.is_ok_and(|id| id == expected) {
                return None;
            }
        }
        Some(self.availability)
    }
}

impl GuideCandidates {
    /// Keep the links for Video lookup, not the schedules of every visible channel.
    fn read_channel(&mut self, reader: &mut EpgReader, key: &Arc<str>, role: ChannelMovies, now: i64) {
        let channel = match query_epg_channel(reader, key) {
            Ok(Some(channel)) => channel,
            Ok(None) => return,
            Err(err) => {
                log::warn!("Skipping unreadable EPG channel {key}: {err}");
                return;
            }
        };
        let replay_days = match role {
            ChannelMovies::CatalogMetadata { replay_days } => {
                self.editorial.extend(channel.programmes.iter().filter_map(MovieLink::from_programme));
                replay_days
            }
            ChannelMovies::ReplayOnly { days } => Some(days),
        };
        if let Some(days) = replay_days {
            let candidates = ReplaySchedule::new(&channel.programmes).candidates(days.get(), now);
            if !candidates.is_empty() {
                self.replay.push((Arc::clone(key), candidates));
            }
        }
    }
}

fn can_read_movies(app: &AppConfig, target: &ConfigTarget, user: &ProxyUserCredentials) -> bool {
    user.allows_cluster(XtreamCluster::Video)
        && user.allows_cluster(XtreamCluster::Live)
        && !app.skipped_playlist_clusters(&target.name).contains(ClusterFlags::Live)
}
