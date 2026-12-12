//! Replay links in the published Xtream guide, resolved against the requesting user's movie catalogue.
use crate::{PlaylistStorageState, XtreamUserItemLookup};
use shared::model::{EpgChannel, EpgProgramme, VirtualId, XtreamCluster, XtreamPlaylistItem};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_core::model::{
    vod_replay::{AdvertisedAirings, NoReplay, ReplayCandidates, ReplaySchedule, ReplayStart},
    AppConfig, ConfigTarget, MovieLink, ProxyUserCredentials, VodCatchupChannels,
};

/// Replay lookup for a user who can see the published live entry and may access VOD.
pub async fn vod_replay_lookup<'a>(
    app: &'a Arc<AppConfig>,
    playlists: &'a PlaylistStorageState,
    target: &'a ConfigTarget,
    user: &ProxyUserCredentials,
    live_vid: VirtualId,
) -> Option<XtreamUserItemLookup<'a>> {
    if !user.allows_cluster(XtreamCluster::Video) {
        return None;
    }
    let lookup =
        XtreamUserItemLookup::new(app, playlists, target, user, &[XtreamCluster::Live, XtreamCluster::Video]).await;
    lookup.get(live_vid.get(), XtreamCluster::Live).await?;
    Some(lookup)
}

pub async fn replay_vod_movie(
    lookup: &XtreamUserItemLookup<'_>,
    programmes: &[EpgProgramme],
    start: ReplayStart,
    days: u16,
    now: i64,
) -> Result<XtreamPlaylistItem, NoReplay> {
    let slot = ReplaySchedule::new(programmes).select(start, days, now)?;
    let movies = lookup.visible_movies(slot.movies(), |_, item| item.clone()).await;
    let edition = slot.decide(|link| movies.get(link).map(|item| item.virtual_id))?;
    movies.into_values().find(|item| item.virtual_id == edition).ok_or(NoReplay::Unavailable)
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
        let candidates = ReplaySchedule::new(programmes).candidates(days, now);
        let empty = Self { days, airings: AdvertisedAirings::default() };
        if candidates.is_empty() {
            return empty;
        }
        let Some(lookup) = vod_replay_lookup(app, playlists, target, user, VirtualId::new(live_vid)).await else {
            return empty;
        };
        let visible = lookup.visible_movies(candidates.movies(), |_, item| item.virtual_id).await;
        Self { days, airings: candidates.advertised(|link| visible.get(link).copied()) }
    }

    pub fn effective_days(&self) -> Option<u16> { (!self.airings.is_empty()).then_some(self.days) }

    pub fn has(&self, programme: &EpgProgramme) -> bool { self.airings.contains(programme) }
}

/// The Live listing needs only the configured policy and which channels have a playable airing.
#[derive(Default)]
pub(crate) struct ReplayAvailability {
    channels: Option<VodCatchupChannels<'static>>,
    playable_keys: HashSet<Arc<str>>,
}

impl ReplayAvailability {
    pub(crate) fn configured(channels: &VodCatchupChannels<'_>) -> Self {
        Self { channels: Some(channels.clone().into_owned()), ..Self::default() }
    }

    pub(crate) fn for_playlist_id(&self, id: &str) -> Option<u16> {
        let (key, days) = self.channels.as_ref()?.for_playlist_id(id)?;
        // A configured channel without a playable airing must still override provider archive flags.
        Some(if self.playable_keys.contains(key) { days } else { 0 })
    }
}

#[derive(Default)]
pub struct VodCatchupGuide {
    availability: ReplayAvailability,
    visible_editions: HashMap<MovieLink, VirtualId>,
    // Effective replay windows by published guide key, already capped by any
    // per-channel catch-up limit. A missing key keeps the configured window.
    windows: HashMap<Arc<str>, u16>,
    now: i64,
}

impl VodCatchupGuide {
    pub(crate) fn configured(channels: &VodCatchupChannels<'_>) -> Self {
        Self { availability: ReplayAvailability::configured(channels), ..Self::default() }
    }

    pub(crate) fn into_availability(self) -> ReplayAvailability { self.availability }

    pub(crate) fn set_windows(&mut self, windows: impl IntoIterator<Item = (Arc<str>, u16)>) {
        self.windows.extend(windows);
    }

    pub(crate) fn set_visible_airings(
        &mut self,
        by_channel: Vec<(Arc<str>, ReplayCandidates)>,
        visible: HashMap<MovieLink, VirtualId>,
        now: i64,
    ) {
        self.availability.playable_keys = by_channel
            .into_iter()
            .filter_map(|(key, candidates)| candidates.has_playable(|link| visible.get(link).copied()).then_some(key))
            .collect();
        self.visible_editions = visible;
        self.now = now;
    }

    pub fn archive(&self, channel: &EpgChannel) -> Option<VodChannelArchive> {
        let id = channel.id.as_ref();
        let (key, configured_days) = self.availability.channels.as_ref()?.for_guide_id(id)?;
        let days = self.windows.get(id).copied().unwrap_or(configured_days);
        // This ID was read from the database, so only an exact published key qualifies.
        if key != id {
            return None;
        }
        let airings = if self.availability.playable_keys.contains(id) {
            ReplaySchedule::new(&channel.programmes)
                .candidates(days, self.now)
                .advertised(|link| self.visible_editions.get(link).copied())
        } else {
            AdvertisedAirings::default()
        };
        Some(VodChannelArchive { days, airings })
    }
}
