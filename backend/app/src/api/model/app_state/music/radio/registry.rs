use super::{catalog::load_music_catalog, RadioListenError, RadioListener, RadioStation, RadioTrack, CATALOG_TTL};
use crate::{
    api::model::app_state::AppState,
    model::{AppConfig, Config, RadioStation as RadioStationConfig},
};
use shared::model::{MusicRadioNowPlayingDto, RadioFormat};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Mutex;
use tuliprox_channels::{CodecKind, TranscodeLimiter};

/// The stations of the loaded sources, keyed by stable station id.
pub(super) fn desired_stations(state: &AppState) -> HashMap<String, (Arc<str>, RadioStationConfig)> {
    let sources = state.app_config.sources.load();
    let mut desired = HashMap::new();
    for input in &sources.inputs {
        if !input.input_type.is_music_radio() || !input.enabled {
            continue;
        }
        if let Some(radio) = input.radio.as_ref() {
            for station in &radio.stations {
                let id = shared::model::radio_station_id(&input.name, &station.name);
                desired.insert(id, (Arc::clone(&input.name), station.clone()));
            }
        }
    }
    desired
}

fn radio_permits(config: &Config) -> usize {
    usize::from(config.library.as_ref().map_or(4, |library| library.max_radio_transcodes))
}

/// The cached catalog snapshot cell, shared with the TTL expiry
/// timer armed at store time.
type CatalogSnapshotCell = Arc<Mutex<Option<(tokio::time::Instant, Arc<Vec<RadioTrack>>)>>>;

/// Shared radio state of the server: the station registry, the
/// global transcode limiter, and a short-lived catalog snapshot.
pub struct RadioRegistry {
    pub(super) stations: Mutex<HashMap<String, Arc<RadioStation>>>,
    pub(super) limiter: Mutex<TranscodeLimiter>,
    pub(super) catalog: CatalogSnapshotCell,
    pub(super) catalog_generation: Arc<Mutex<u64>>,
    pub(super) catalog_load: Arc<Mutex<()>>,
    pub(super) sync_lock: Mutex<()>,
    pub(super) stopped: std::sync::atomic::AtomicBool,
}

impl RadioRegistry {
    pub fn new(permits: usize) -> Self {
        Self {
            stations: Mutex::new(HashMap::new()),
            limiter: Mutex::new(TranscodeLimiter::new(permits)),
            catalog: Arc::new(Mutex::new(None)),
            catalog_generation: Arc::new(Mutex::new(0)),
            catalog_load: Arc::new(Mutex::new(())),
            sync_lock: Mutex::new(()),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn from_config(config: &Config) -> Self { Self::new(radio_permits(config)) }

    pub(super) async fn limiter(&self) -> TranscodeLimiter { self.limiter.lock().await.clone() }

    /// The whole scanned music catalog, refreshed outside its TTL.
    /// A disabled or unreadable library reads as an empty catalog.
    /// A scan that started before an invalidation never overwrites
    /// the fresher state; it rescans instead.
    pub async fn catalog(&self, app_config: &AppConfig) -> Arc<Vec<RadioTrack>> {
        loop {
            {
                let cached = self.catalog.lock().await;
                if let Some((at, tracks)) = cached.as_ref() {
                    if at.elapsed() < CATALOG_TTL {
                        return Arc::clone(tracks);
                    }
                }
            }
            // Shutdown is terminal for catalog loads: a scan that
            // loses its store fence to shutdown must not retry
            // with the shutdown generation and repopulate the
            // cache shutdown just cleared.
            if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                return Arc::new(Vec::new());
            }
            // Single-flight per scan: the load gate serializes misses
            // so concurrent callers share one library scan instead of
            // materializing one catalog each. Waiters recheck the
            // cache under the gate and take the winner's snapshot.
            let _load_guard = self.catalog_load.lock().await;
            {
                let mut cached = self.catalog.lock().await;
                if let Some((at, tracks)) = cached.as_ref() {
                    if at.elapsed() < CATALOG_TTL {
                        return Arc::clone(tracks);
                    }
                }
                *cached = None;
            }
            let generation = *self.catalog_generation.lock().await;
            // Reload the config on every attempt: a retry after an
            // invalidation must not rescan with the config snapshot
            // the caller took before the reload landed.
            let config = app_config.config.load();
            let tracks = Arc::new(load_music_catalog(&config).await);
            if self.store_catalog_if_current(generation, Arc::clone(&tracks)).await {
                return tracks;
            }
        }
    }

    /// Drops the cached catalog snapshot so the next listen re-reads
    /// the scanned library. In-flight scans started earlier lose
    /// their store fence and rescan.
    pub async fn invalidate_catalog(&self) {
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        *self.catalog.lock().await = None;
    }

    /// Releases the cached catalog snapshot once its TTL passed,
    /// so an idle server does not hold the whole catalog between
    /// listens. Returns whether a snapshot was released.
    pub async fn expire_catalog_if_stale(&self) -> bool {
        let mut cached = self.catalog.lock().await;
        let expired = cached.as_ref().is_some_and(|(at, _)| at.elapsed() >= CATALOG_TTL);
        if expired {
            *cached = None;
        }
        expired
    }

    pub(super) async fn store_catalog_if_current(&self, generation: u64, tracks: Arc<Vec<RadioTrack>>) -> bool {
        let current = self.catalog_generation.lock().await;
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) || *current != generation {
            return false;
        }
        let stored_at = tokio::time::Instant::now();
        *self.catalog.lock().await = Some((stored_at, tracks));
        drop(current);
        // Arm the TTL expiry at store time: an idle server must not
        // hold the whole catalog between listens, and no later call
        // is guaranteed to run the expiry check. The timer expires
        // only the snapshot it was armed for, fenced on the scan
        // generation, so a fresher snapshot keeps its own timer.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let catalog = Arc::clone(&self.catalog);
            let catalog_generation = Arc::clone(&self.catalog_generation);
            handle.spawn(async move {
                tokio::time::sleep_until(stored_at + CATALOG_TTL).await;
                if *catalog_generation.lock().await != generation {
                    return;
                }
                let mut cached = catalog.lock().await;
                if cached.as_ref().is_some_and(|(at, _)| *at == stored_at) {
                    *cached = None;
                }
            });
        }
        true
    }

    pub async fn station(&self, station_id: &str) -> Option<Arc<RadioStation>> {
        self.stations.lock().await.get(station_id).cloned()
    }

    pub async fn station_count(&self) -> usize { self.stations.lock().await.len() }

    /// Codec and station name for `HEAD` responses, without starting any pipeline.
    /// The codec is the one `GET` would join: a running runtime
    /// keeps serving until the boundary handoff installs the
    /// configured format, and a handoff in flight serves its fresh
    /// runtime next. An idle or missing runtime would be built
    /// from the configured format at the next listen.
    pub async fn station_head_info(&self, station_id: &str) -> Option<(CodecKind, String)> {
        let station = self.station(station_id).await?;
        let inner = station.inner.lock().await;
        let configured = match inner.station.format {
            RadioFormat::Mp3 => CodecKind::Mp3,
            RadioFormat::Aac => CodecKind::Aac,
        };
        let handoff_busy = *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let codec = if handoff_busy {
            inner.handoff_runtime.as_ref().map_or(configured, |runtime| runtime.codec())
        } else {
            match inner.runtime.as_ref() {
                Some(runtime)
                    if !inner.pending_rebuild || runtime.is_running().await || runtime.is_starting().await =>
                {
                    runtime.codec()
                }
                _ => configured,
            }
        };
        Some((codec, inner.station.name.to_string()))
    }

    /// Stops every registered station so encoders reap and connected
    /// listener bodies finish before server connections drain.
    /// Serialized with `sync`: a sync that started earlier finishes
    /// first, then the drain removes whatever it registered.
    pub async fn shutdown(&self) {
        let _sync_guard = self.sync_lock.lock().await;
        self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        *self.catalog.lock().await = None;
        let stations: Vec<Arc<RadioStation>> = {
            let mut stations = self.stations.lock().await;
            stations.drain().map(|(_, station)| station).collect()
        };
        futures::future::join_all(stations.into_iter().map(|station| async move { station.stop().await })).await;
    }

    /// Applies the loaded sources: removed stations stop and lose
    /// their playout file, changed stations keep their pipeline and
    /// restart at the next item boundary, new stations register
    /// without starting anything. Serialized with `shutdown` and
    /// other syncs so a late sync cannot resurrect stopped stations.
    pub async fn sync(&self, state: &AppState) {
        let _sync_guard = self.sync_lock.lock().await;
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let desired = desired_stations(state);
        let permits = radio_permits(&state.app_config.config.load());
        {
            let limiter = self.limiter.lock().await;
            if limiter.permits() != permits {
                limiter.set_permits(permits);
            }
        }
        self.invalidate_catalog().await;
        let storage_dir = state.app_config.config.load().storage_dir.clone();
        let mut stations = self.stations.lock().await;
        let mut removed: Vec<Arc<RadioStation>> = Vec::new();
        stations.retain(|id, station| {
            if desired.contains_key(id) {
                true
            } else {
                removed.push(Arc::clone(station));
                false
            }
        });
        drop(stations);
        // Stop removed stations together: one encoder stuck in its
        // stop must not hold the remaining stops (and a reload under
        // the save lock) behind its full timeout each.
        futures::future::join_all(removed.iter().map(|station| station.stop())).await;
        futures::future::join_all(removed.iter().map(|station| async {
            let playout_path = RadioStation::playout_directory(&storage_dir).join(station.playout_file_name());
            let _ = tokio::fs::remove_file(playout_path).await;
        }))
        .await;
        let mut stations = self.stations.lock().await;
        for (id, (_input_name, config)) in desired {
            match stations.get(&id) {
                Some(existing) => {
                    let existing = Arc::clone(existing);
                    drop(stations);
                    existing.apply_config(config).await;
                    stations = self.stations.lock().await;
                }
                None => {
                    stations.insert(id.clone(), Arc::new(RadioStation::new(id, config)));
                }
            }
        }
    }

    /// Points every station at the live app state so boundary
    /// rebuilds can re-resolve tracks after a filter change.
    /// Owners holding the `Arc<AppState>` call this after `sync`.
    pub async fn bind_app_state(&self, state: &Arc<AppState>) {
        let stations: Vec<Arc<RadioStation>> = self.stations.lock().await.values().cloned().collect();
        for station in stations {
            station.set_app_state(Arc::downgrade(state));
        }
    }

    /// Opens one listener on a station: resolves the collection,
    /// subscribes to the supervisor (lazy start), and joins the
    /// fan-out at the live edge.
    pub async fn listen(&self, state: &AppState, station_id: &str) -> Result<RadioListener, RadioListenError> {
        let station = self.station(station_id).await.ok_or(RadioListenError::UnknownStation)?;
        station.listen(self, state).await
    }

    /// The track the station plays now, without starting its pipeline.
    pub async fn now_playing(&self, state: &AppState, station_id: &str) -> Option<MusicRadioNowPlayingDto> {
        let station = self.station(station_id).await?;
        station.now_playing(self, state).await
    }
}
