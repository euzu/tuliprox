//! Replay links in the published Xtream guide, resolved against the requesting user's movie catalogue.
use crate::{
    epg_repository::epg_query_channel_results_by_storage_key, xtream_get_epg_file_path_for_target,
    xtream_get_storage_path, PlaylistStorageState, XtreamPlaylistIterator, XtreamUserItemLookup,
};
use futures::StreamExt;
use shared::model::{ClusterFlags, EpgChannel, EpgProgramme, VirtualId, XtreamCluster, XtreamPlaylistItem};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_core::model::{
    vod_replay::{AdvertisedAirings, MovieLink, NoReplay, ReplayCandidates, ReplayStart},
    AppConfig, ConfigTarget, ProxyUserCredentials, VodCatchupChannels,
};

impl XtreamUserItemLookup<'_> {
    /// Resolve each distinct link once. Guides keep only edition IDs; a playback request
    /// keeps the few rows for its start, so it can serve the chosen edition without a second read.
    async fn visible_movies<T>(
        &self,
        links: HashSet<MovieLink>,
        keep: impl Fn(XtreamPlaylistItem) -> T,
    ) -> HashMap<MovieLink, T> {
        let mut visible = HashMap::new();
        for link in links {
            if let Some(item) = self.first_visible_movie_edition(&link.editions, link.tmdb).await {
                visible.insert(link, keep(item));
            }
        }
        visible
    }
}

/// Replay lookup for a user who can see the published live entry and may access VOD.
pub struct ChannelReplay<'a> {
    lookup: XtreamUserItemLookup<'a>,
}

impl<'a> ChannelReplay<'a> {
    pub async fn for_live_channel(
        app: &'a Arc<AppConfig>,
        playlists: &'a PlaylistStorageState,
        target: &'a ConfigTarget,
        user: &ProxyUserCredentials,
        live_vid: VirtualId,
    ) -> Option<Self> {
        if !user.allows_cluster(XtreamCluster::Video) {
            return None;
        }
        let lookup =
            XtreamUserItemLookup::new(app, playlists, target, user, &[XtreamCluster::Live, XtreamCluster::Video]).await;
        lookup.get(live_vid.get(), XtreamCluster::Live).await?;
        Some(Self { lookup })
    }

    pub async fn replay_movie(
        &self,
        programmes: &[EpgProgramme],
        start: ReplayStart,
        days: u16,
        now: i64,
    ) -> Result<XtreamPlaylistItem, NoReplay> {
        let slot = start.select(programmes, days, now)?;
        let movies = self.lookup.visible_movies(slot.movies().cloned().collect(), std::convert::identity).await;
        let edition = slot.decide(|link| movies.get(link).map(|item| item.virtual_id))?;
        movies.into_values().find(|item| item.virtual_id == edition).ok_or(NoReplay::Unavailable)
    }
}

pub struct VodChannelArchive {
    days: u16,
    airings: AdvertisedAirings,
}

impl VodChannelArchive {
    #[allow(clippy::too_many_arguments)]
    pub async fn for_user(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        live_vid: u32,
        programmes: &[EpgProgramme],
        days: u16,
        now: i64,
    ) -> Self {
        let candidates = ReplayCandidates::new(programmes, days, now);
        let empty = Self { days, airings: AdvertisedAirings::default() };
        if candidates.is_empty() {
            return empty;
        }
        let Some(replay) =
            ChannelReplay::for_live_channel(app, playlists, target, user, VirtualId::new(live_vid)).await
        else {
            return empty;
        };
        let visible =
            replay.lookup.visible_movies(candidates.movies().cloned().collect(), |item| item.virtual_id).await;
        Self { days, airings: candidates.advertised(|link| visible.get(link).copied()) }
    }

    pub fn effective_days(&self) -> Option<u16> { (!self.airings.is_empty()).then_some(self.days) }

    pub fn has(&self, programme: &EpgProgramme) -> bool { self.airings.contains(programme) }
}

#[derive(Default)]
pub(crate) struct VodCatchupChannelDays {
    channels: Option<VodCatchupChannels<'static>>,
    playable_keys: HashSet<Arc<str>>,
}

impl VodCatchupChannelDays {
    pub(crate) fn configured(channels: &VodCatchupChannels<'_>) -> Self {
        Self { channels: Some(channels.clone().into_owned()), ..Self::default() }
    }

    fn playlist_window(&self, id: &str) -> Option<(&str, u16)> { self.channels.as_ref()?.for_playlist_id(id) }

    fn effective_days(&self, key: &str, days: u16) -> u16 {
        // A configured channel without a playable airing must still override provider archive flags.
        if self.playable_keys.contains(key) {
            days
        } else {
            0
        }
    }

    pub(crate) fn for_playlist_id(&self, id: &str) -> Option<u16> {
        let (key, days) = self.playlist_window(id)?;
        Some(self.effective_days(key, days))
    }
}

#[derive(Default)]
pub struct VodCatchupGuide {
    pub(crate) channel_days: VodCatchupChannelDays,
    visible_editions: HashMap<MovieLink, VirtualId>,
    now: i64,
}

impl VodCatchupGuide {
    /// XMLTV identifies a channel by EPG ID, not stream ID. At least one published live
    /// entry with that ID must be visible. A live playlist listing already filters its own entries.
    pub async fn for_xmltv(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        now: i64,
    ) -> Self {
        let Some(channels) = target.vod_catchup_channels() else { return Self::default() };
        let keys = channels.published_keys().map(Arc::from).collect();
        let mut guide = Self::for_keys(app, playlists, target, user, &channels, keys, now).await;
        let mut pending = std::mem::take(&mut guide.channel_days.playable_keys);
        if pending.is_empty() {
            return guide;
        }
        if let Ok(mut live) = XtreamPlaylistIterator::new(XtreamCluster::Live, app, playlists, target, None, user).await
        {
            while let Some(Ok((item, _))) = live.next().await {
                let Some((key, _)) =
                    item.epg_channel_id.as_deref().and_then(|id| guide.channel_days.playlist_window(id))
                else {
                    continue;
                };
                if let Some(key) = pending.take(key) {
                    guide.channel_days.playable_keys.insert(key);
                    if pending.is_empty() {
                        break;
                    }
                }
            }
        }
        guide
    }

    pub fn archive(&self, channel: &EpgChannel) -> Option<VodChannelArchive> {
        let id = channel.id.as_ref();
        let (key, days) = self.channel_days.channels.as_ref()?.for_guide_id(id)?;
        // This ID was read from the database, so only an exact published key qualifies.
        if key != id {
            return None;
        }
        let days = self.channel_days.effective_days(key, days);
        let airings = ReplayCandidates::new(&channel.programmes, days, self.now)
            .advertised(|link| self.visible_editions.get(link).copied());
        Some(VodChannelArchive { days, airings })
    }

    /// Resolve replay for these exact guide storage keys. Callers must release any long-lived
    /// playlist or guide reader before this lookup, which reads EPG and Video separately.
    pub(crate) async fn for_keys(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        channels: &VodCatchupChannels<'_>,
        keys: Vec<Arc<str>>,
        now: i64,
    ) -> Self {
        let mut guide = Self { channel_days: VodCatchupChannelDays::configured(channels), now, ..Self::default() };
        if keys.is_empty()
            || !user.allows_cluster(XtreamCluster::Video)
            || !user.allows_cluster(XtreamCluster::Live)
            || app.skipped_playlist_clusters(&target.name).contains(ClusterFlags::Live)
        {
            return guide;
        }
        let Some(storage) = xtream_get_storage_path(&app.config.load(), &target.name) else {
            return guide;
        };
        let path = xtream_get_epg_file_path_for_target(&storage);
        let guides = match epg_query_channel_results_by_storage_key(&app.file_locks, &path, keys).await {
            Ok(guides) => guides,
            Err(err) => {
                log::debug!("{err}");
                return guide;
            }
        };
        let mut by_channel = Vec::new();
        let mut all_links = HashSet::new();
        for (key, result) in guides {
            let channel = match result {
                Ok(Some(channel)) => channel,
                Ok(None) => continue,
                Err(err) => {
                    log::warn!("Skipping unreadable EPG channel {key}: {err}");
                    continue;
                }
            };
            if let Some((_, days)) = channels.for_guide_id(&key) {
                let candidates = ReplayCandidates::new(&channel.programmes, days, now);
                all_links.extend(candidates.movies().cloned());
                by_channel.push((key, candidates));
            }
        }
        if all_links.is_empty() {
            return guide;
        }
        let lookup = XtreamUserItemLookup::new(app, playlists, target, user, &[XtreamCluster::Video]).await;
        guide.visible_editions = lookup.visible_movies(all_links, |item| item.virtual_id).await;
        guide.channel_days.playable_keys = by_channel
            .into_iter()
            .filter_map(|(key, candidates)| {
                candidates.has_playable(|link| guide.visible_editions.get(link).copied()).then_some(key)
            })
            .collect();
        guide
    }
}
