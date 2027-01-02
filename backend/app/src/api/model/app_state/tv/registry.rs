use super::{
    channel::TvChannel,
    now_ms, video_infos,
    viewers::TvTsListener,
    watch::{TvPlaylistTarget, TvWatchFacts},
    TvWatchError, CATALOG_TTL, IDLE_SWEEP_INTERVAL,
};
use crate::{
    api::model::AppState,
    model::{Config, TvChannel as TvChannelConfig},
};
use log::warn;
use shared::model::{default_max_channel_transcodes, TvChannelGuidePageDto, TvChannelStatusDto};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use tuliprox_channels::{clean_tv_channel_dirs, supervisor::SupervisorRuntimeState, TranscodeLimiter, TvVideoInfo};
use tuliprox_processing::processor::library::{load_tv_catalog, TvCatalogEntry};

/// The channels of the loaded sources, keyed by stable channel
/// id. Carries the input directory selection so a selection
/// change invalidates the channel playout in sync.
pub(super) fn desired_channels(state: &AppState) -> HashMap<String, (Arc<str>, TvChannelConfig, Vec<String>)> {
    let sources = state.app_config.sources.load();
    let mut desired = HashMap::new();
    for input in &sources.inputs {
        if !input.input_type.is_tv_channel() || !input.enabled {
            continue;
        }
        if let Some(tv) = input.channels.as_ref() {
            let directories: Vec<String> = input.directories.iter().map(std::string::ToString::to_string).collect();
            for channel in &tv.channels {
                let id = shared::model::tv_channel_id(&input.name, &channel.name);
                desired.insert(id, (Arc::clone(&input.name), channel.clone(), directories.clone()));
            }
        }
    }
    desired
}

/// Whether an active runtime origin directory sits under the
/// storage root (origin dirs are `<root>/channels/tv/<key>`).
pub(super) fn origin_dir_is_under(dir: &Path, storage_dir: &str) -> bool {
    dir.ancestors().nth(3).is_some_and(|root| root == Path::new(storage_dir))
}

pub(super) fn tv_permits(config: &Config) -> usize {
    config.library.as_ref().map_or_else(
        || usize::from(default_max_channel_transcodes()),
        |library| usize::from(library.max_channel_transcodes),
    )
}

/// One catalog snapshot: entries, their video map, and the
/// directory selection the snapshot was loaded under. Callers
/// fence installs against that selection, so a reload under a
/// changed selection never installs under the previous one.
pub(super) type CatalogVideos = (Arc<Vec<TvCatalogEntry>>, Arc<HashMap<String, TvVideoInfo>>, Vec<String>);

/// Cache identity of one catalog snapshot: the input name plus
/// its directory selection. A selection change under the same
/// name must never hit the previous selection's snapshot.
pub(super) type CatalogKey = (String, Vec<String>);

pub(super) fn catalog_key(input: &crate::model::ConfigInput) -> CatalogKey {
    (input.name.to_string(), input.directories.iter().map(std::string::ToString::to_string).collect())
}

pub(super) type CatalogCache =
    HashMap<CatalogKey, (tokio::time::Instant, Arc<Vec<TvCatalogEntry>>, Arc<HashMap<String, TvVideoInfo>>)>;

/// Shared TV state of the server: the channel registry, the global
/// transcode limiter, and per-input catalog snapshots.
pub struct TvRegistry {
    pub(super) channels: Mutex<HashMap<String, Arc<TvChannel>>>,
    pub(super) limiter: Mutex<TranscodeLimiter>,
    /// Per-input catalog snapshots. A snapshot stays resident for
    /// `CATALOG_TTL` after it is stored; the expiry timer armed at
    /// store time drops it then. Invalidation and shutdown clear
    /// every snapshot at once.
    pub(super) catalogs: Arc<Mutex<CatalogCache>>,
    /// Bumped by every invalidation. A scan that started before
    /// the bump never repopulates the cache afterwards. The
    /// counter itself stays resident for the registry lifetime.
    pub(super) catalog_generation: Arc<Mutex<u64>>,
    /// Serializes sync against shutdown so a reload landing during
    /// teardown cannot re-register drained channels.
    pub(super) lifecycle_lock: Mutex<()>,
    pub(super) shut_down: std::sync::atomic::AtomicBool,
    /// Published storage root: the root watches and restarts place
    /// writers below. A sync publishes a changed root only after
    /// cleaning its stale channel directories, so cleanup can
    /// never delete segments of a writer live under the new root.
    pub(super) storage_dir: Mutex<String>,
}

impl TvRegistry {
    pub fn new(permits: usize) -> Self {
        Self {
            channels: Mutex::new(HashMap::new()),
            limiter: Mutex::new(TranscodeLimiter::new(permits)),
            catalogs: Arc::new(Mutex::new(HashMap::new())),
            catalog_generation: Arc::new(Mutex::new(0)),
            lifecycle_lock: Mutex::new(()),
            shut_down: std::sync::atomic::AtomicBool::new(false),
            storage_dir: Mutex::new(String::new()),
        }
    }

    pub fn from_config(config: &Config) -> Self {
        let registry = Self::new(tv_permits(config));
        if let Ok(mut published) = registry.storage_dir.try_lock() {
            published.clone_from(&config.storage_dir);
        }
        registry
    }

    /// Releases idle channels until the token cancels.
    pub(crate) fn spawn_idle_sweep(self: &Arc<Self>, cancel_token: &tokio_util::sync::CancellationToken) {
        let registry = Arc::clone(self);
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(IDLE_SWEEP_INTERVAL);
            loop {
                tokio::select! {
                    () = cancel_token.cancelled() => break,
                    _ = interval.tick() => {
                        let channels: Vec<Arc<TvChannel>> = registry.channels.lock().await.values().cloned().collect();
                        for channel in channels {
                            channel.release_idle().await;
                        }
                    }
                }
            }
        });
    }

    pub(super) async fn limiter(&self) -> TranscodeLimiter { self.limiter.lock().await.clone() }

    /// The storage root placements use: the registry-published
    /// root, or the config root before the first sync publishes
    /// one. A config change alone never moves placement, so a
    /// sync cleanup of the new root hits no live writer.
    pub(super) async fn placement_storage_dir(&self, state: &AppState) -> String {
        let published = self.storage_dir.lock().await;
        if published.is_empty() {
            state.app_config.config.load().storage_dir.clone()
        } else {
            published.clone()
        }
    }

    /// The video catalog one input sees, refreshed outside its
    /// TTL. A disabled or unreadable library reads as an empty
    /// catalog: every channel then plays the error slate.
    pub async fn catalog(&self, state: &AppState, input: &crate::model::ConfigInput) -> Arc<Vec<TvCatalogEntry>> {
        self.catalog_with_videos(state, input).await.0
    }

    /// The catalog snapshot together with its video map. The map is
    /// built once per catalog load, so a poll against an unchanged
    /// snapshot installs the same Arc instead of cloning every entry.
    pub async fn catalog_with_videos(&self, state: &AppState, input: &crate::model::ConfigInput) -> CatalogVideos {
        let mut reloaded: Option<Arc<crate::model::ConfigInput>> = None;
        loop {
            let effective: &crate::model::ConfigInput = reloaded.as_deref().unwrap_or(input);
            let key = catalog_key(effective);
            {
                let cached = self.catalogs.lock().await;
                if let Some((at, entries, videos)) = cached.get(&key) {
                    if at.elapsed() < CATALOG_TTL {
                        return (Arc::clone(entries), Arc::clone(videos), key.1.clone());
                    }
                }
            }
            let generation = *self.catalog_generation.lock().await;
            let loaded = load_tv_catalog(&state.app_config, effective).await.unwrap_or_default();
            let entries = Arc::new(loaded);
            let videos = Arc::new(video_infos(&entries));
            let directories = key.1.clone();
            if self.store_catalog_if_current(generation, key, Arc::clone(&entries), Arc::clone(&videos)).await {
                return (entries, videos, directories);
            }
            // The scan lost its generation fence, so the input
            // selection may have changed under it: reload the
            // current input instead of rescanning the stale one
            // into the cache under the new generation.
            if let Some(current) = state.app_config.get_input_by_name(&input.name) {
                reloaded = Some(current);
            }
        }
    }

    pub(super) async fn store_catalog_if_current(
        &self,
        generation: u64,
        key: CatalogKey,
        entries: Arc<Vec<TvCatalogEntry>>,
        videos: Arc<HashMap<String, TvVideoInfo>>,
    ) -> bool {
        let current = self.catalog_generation.lock().await;
        if *current != generation {
            return false;
        }
        let stored_at = tokio::time::Instant::now();
        {
            let mut catalogs = self.catalogs.lock().await;
            catalogs.retain(|_, (at, _, _)| at.elapsed() < CATALOG_TTL);
            catalogs.insert(key.clone(), (stored_at, entries, videos));
        }
        drop(current);
        // Arm the TTL expiry at store time: an idle server must
        // not hold catalog snapshots between watches, and no later
        // call is guaranteed to run the expiry check. The timer
        // drops only the snapshot it was armed for, fenced on the
        // generation and the store instant, so a newer snapshot
        // under the same key keeps its own timer.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let catalogs = Arc::clone(&self.catalogs);
            let catalog_generation = Arc::clone(&self.catalog_generation);
            handle.spawn(async move {
                tokio::time::sleep_until(stored_at + CATALOG_TTL).await;
                if *catalog_generation.lock().await != generation {
                    return;
                }
                let mut catalogs = catalogs.lock().await;
                if catalogs.get(&key).is_some_and(|(at, _, _)| *at == stored_at) {
                    catalogs.remove(&key);
                }
            });
        }
        true
    }

    /// Drops the cached catalog snapshots so the next watch
    /// re-reads the scanned library. In-flight scans started
    /// earlier lose their store fence and rescan.
    pub async fn invalidate_catalogs(&self) {
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        self.catalogs.lock().await.clear();
    }

    /// Points every channel at the live app state so boundary
    /// rebuilds can re-resolve schedule facts after an edit.
    /// Owners holding the `Arc<AppState>` call this after `sync`.
    pub async fn bind_app_state(&self, state: &Arc<AppState>) {
        let channels: Vec<Arc<TvChannel>> = self.channels.lock().await.values().cloned().collect();
        for channel in channels {
            channel.set_app_state(Arc::downgrade(state));
        }
    }

    pub async fn channel(&self, channel_id: &str) -> Option<Arc<TvChannel>> {
        self.channels.lock().await.get(channel_id).cloned()
    }

    pub async fn channel_count(&self) -> usize { self.channels.lock().await.len() }

    /// Applies the loaded sources: removed channels stop and clean
    /// their directory, changed channels keep their pipeline and
    /// restart at the next item boundary, new channels register
    /// without starting anything.
    /// Stops every registered channel so encoders and remuxers reap
    /// and segment directories are removed before the server exits.
    pub async fn shutdown(&self, storage_dir: &str) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.shut_down.store(true, std::sync::atomic::Ordering::SeqCst);
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        self.catalogs.lock().await.clear();
        let channels: Vec<Arc<TvChannel>> = {
            let mut channels = self.channels.lock().await;
            channels.drain().map(|(_, channel)| channel).collect()
        };
        futures::future::join_all(channels.iter().map(|channel| channel.stop(storage_dir))).await;
    }

    pub async fn sync(&self, state: &AppState) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        if self.shut_down.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let desired = desired_channels(state);
        let permits = tv_permits(&state.app_config.config.load());
        {
            let limiter = self.limiter.lock().await;
            if limiter.permits() != permits {
                limiter.set_permits(permits);
            }
        }
        self.invalidate_catalogs().await;
        let storage_dir = state.app_config.config.load().storage_dir.clone();
        // Roots an active encoder still writes under. Publishing
        // a new root does not move a running encoder out of the
        // old one until its next item boundary, so changing the
        // root back before that boundary must not clean the root
        // the writer never left.
        let live_roots: Vec<PathBuf> = {
            let channels = self.channels.lock().await;
            let mut roots = Vec::new();
            for channel in channels.values() {
                let runtime = channel.inner.lock().await.runtime.clone();
                if let Some(runtime) = runtime {
                    let status = runtime.status().await;
                    if matches!(status.state, SupervisorRuntimeState::Running | SupervisorRuntimeState::Starting) {
                        roots.push(runtime.origin().dir().to_path_buf());
                    }
                }
            }
            roots
        };
        let target_is_live = live_roots.iter().any(|dir| origin_dir_is_under(dir, &storage_dir));
        // A changed storage root starts clean like a boot: stale
        // segment directories of an earlier run under the new root
        // would otherwise survive until the next restart. The new
        // root publishes only after this clean: placements keep
        // using the old root until then, so the clean hits no
        // active writer. A root a live writer still occupies is
        // skipped instead of deleting its segment directory.
        {
            let mut tracked = self.storage_dir.lock().await;
            if !tracked.is_empty() && *tracked != storage_dir && !target_is_live {
                if let Err(err) = clean_tv_channel_dirs(Path::new(&storage_dir)).await {
                    warn!("TV channel dir cleanup after storage_dir change failed: {err}");
                }
            }
            tracked.clone_from(&storage_dir);
        }
        let mut channels = self.channels.lock().await;
        let mut removed: Vec<Arc<TvChannel>> = Vec::new();
        channels.retain(|id, channel| {
            if desired.contains_key(id) {
                true
            } else {
                removed.push(Arc::clone(channel));
                false
            }
        });
        drop(channels);
        // Stop removed channels together: one pipeline stuck in its
        // stop must not hold the remaining stops (and a reload under
        // the save lock) behind its full timeout each.
        futures::future::join_all(removed.iter().map(|channel| channel.stop(&storage_dir))).await;
        futures::future::join_all(removed.iter().map(|channel| channel.remove_playout_file(&storage_dir))).await;
        let mut channels = self.channels.lock().await;
        for (id, (input_name, config, directories)) in desired {
            if let Some(existing) = channels.get(&id) {
                let existing = Arc::clone(existing);
                drop(channels);
                existing.apply_config(config).await;
                existing.note_directories(&directories).await;
                existing.note_storage_dir(&storage_dir).await;
                channels = self.channels.lock().await;
            } else {
                let channel = TvChannel::new(id.clone(), input_name, config, directories);
                // Without its root a playout is never marked as saved.
                channel.note_storage_dir(&storage_dir).await;
                channels.insert(id, Arc::new(channel));
            }
        }
    }

    /// Opens one viewer session on a channel: resolves the
    /// collection, joins the supervisor (lazy start), waits for
    /// the first segments, and answers the rewritten playlist.
    pub async fn watch(
        &self,
        state: &Arc<AppState>,
        channel_id: &str,
        session_token: &str,
        viewer_ttl: Duration,
        wait: Duration,
        target: &TvPlaylistTarget<'_>,
    ) -> Result<String, TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel
            .watch_on_entries(
                state,
                &TvWatchFacts {
                    entries: &entries,
                    videos,
                    config_generation,
                    directories,
                    limiter,
                    storage_dir: &storage_dir,
                    session_token,
                    viewer_ttl,
                    wait,
                },
                target,
            )
            .await
    }

    /// Opens one TS viewer on a channel: resolves the collection,
    /// joins the viewer session to the encoder, subscribes to the
    /// shared remuxer, and joins its fan-out with the TS lead.
    pub async fn watch_ts(
        &self,
        state: &Arc<AppState>,
        channel_id: &str,
        session_token: &str,
        viewer_ttl: Duration,
    ) -> Result<TvTsListener, TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel
            .watch_ts_on_entries(&TvWatchFacts {
                entries: &entries,
                videos,
                config_generation,
                directories,
                limiter,
                storage_dir: &storage_dir,
                session_token,
                viewer_ttl,
                wait: Duration::ZERO,
            })
            .await
    }

    /// Returns sorted live status snapshots of all registered channels.
    pub async fn channel_statuses(&self, state: &AppState) -> Vec<TvChannelStatusDto> {
        let channels: Vec<Arc<TvChannel>> = {
            let map = self.channels.lock().await;
            map.values().cloned().collect()
        };
        let storage_dir = self.placement_storage_dir(state).await;
        let now = now_ms();
        let mut catalogs: HashMap<String, (CatalogVideos, Arc<Vec<String>>)> = HashMap::new();
        let mut statuses = Vec::with_capacity(channels.len());
        for channel in channels {
            let input_name = channel.input_name().to_string();
            let config_generation = channel.config_generation_snapshot().await;
            let (entries, videos, directories) = if let Some(cached) = catalogs.get(&input_name) {
                (Arc::clone(&cached.0 .0), Arc::clone(&cached.0 .1), Arc::clone(&cached.1))
            } else {
                let loaded = match state.app_config.get_input_by_name(&Arc::from(input_name.as_str())) {
                    Some(input) => {
                        let loaded = self.catalog_with_videos(state, &input).await;
                        let directories = Arc::new(loaded.2.clone());
                        (loaded, directories)
                    }
                    None => (
                        (Arc::new(Vec::new()), Arc::new(HashMap::new()), Vec::new()),
                        Arc::new(channel.recorded_directories().await),
                    ),
                };
                catalogs.insert(
                    input_name,
                    ((Arc::clone(&loaded.0 .0), Arc::clone(&loaded.0 .1), loaded.0 .2.clone()), Arc::clone(&loaded.1)),
                );
                (loaded.0 .0, loaded.0 .1, loaded.1)
            };
            statuses.push(
                channel.status_snapshot(&storage_dir, &entries, &videos, now, config_generation, &directories).await,
            );
        }
        statuses.sort_by(|a, b| {
            a.number
                .unwrap_or(u32::MAX)
                .cmp(&b.number.unwrap_or(u32::MAX))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        statuses
    }

    /// Returns a paged guide timeline for one channel.
    #[allow(clippy::too_many_arguments)]
    pub async fn channel_guide(
        &self,
        state: &AppState,
        channel_id: &str,
        window_hours: u64,
        offset: usize,
        limit: usize,
        anchor_utc_ms: Option<u64>,
        since_utc_ms: Option<u64>,
    ) -> Option<TvChannelGuidePageDto> {
        let channel = self.channel(channel_id).await?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let (entries, videos, directories) = match state.app_config.get_input_by_name(&input_name) {
            Some(input) => {
                let loaded = self.catalog_with_videos(state, &input).await;
                (loaded.0, loaded.1, loaded.2)
            }
            None => (Arc::new(Vec::new()), Arc::new(HashMap::new()), channel.recorded_directories().await),
        };
        let storage_dir = self.placement_storage_dir(state).await;
        Some(
            channel
                .guide_page_anchored(
                    &storage_dir,
                    &entries,
                    &videos,
                    now_ms(),
                    window_hours,
                    offset,
                    limit,
                    anchor_utc_ms,
                    since_utc_ms,
                    config_generation,
                    &directories,
                )
                .await,
        )
    }

    /// Rebuilds playout and restarts a channel pipeline on demand.
    pub async fn restart_channel(&self, state: &AppState, channel_id: &str) -> Result<(), TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        self.invalidate_catalogs().await;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel.restart(&storage_dir, &entries, &videos, limiter, config_generation, &directories).await
    }

    /// Opens an admin preview HLS playlist for a channel without requiring a
    /// target or proxy user.
    #[allow(clippy::too_many_arguments)]
    pub async fn watch_admin_preview(
        &self,
        state: &Arc<AppState>,
        channel_id: &str,
        session_token: &str,
        viewer_ttl: Duration,
        wait: Duration,
        segment_base_url: &str,
        preview_token: &str,
    ) -> Result<String, TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel
            .wait_and_read_preview_playlist(
                &TvWatchFacts {
                    entries: &entries,
                    videos,
                    config_generation,
                    directories,
                    limiter,
                    storage_dir: &storage_dir,
                    session_token,
                    viewer_ttl,
                    wait,
                },
                segment_base_url,
                preview_token,
            )
            .await
    }
}
