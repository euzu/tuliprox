use super::{
    enumerator_for, enumerator_kind_matches, now_ms, station::StationInner, station_seed, RadioStation, RadioTrack,
};
use crate::model::RadioStation as RadioStationConfig;
use log::warn;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_channels::{channel_dir_name, CollectionResolver, Playout, PlayoutCandidate, StaticResolver, TrackInfo};

pub(super) type SharedPlayout = Arc<std::sync::Mutex<Playout>>;

/// Replacement schedule and maps built by a boundary refresh before
/// the handoff installs them. The running runtime keeps its previous
/// maps and playout object until the install swaps them under the
/// station lock.
pub(super) struct StagedPlayout {
    pub(super) candidates: Vec<PlayoutCandidate>,
    pub(super) tracks: std::collections::HashMap<String, TrackInfo>,
    #[cfg(test)]
    pub(super) tracks_test: std::collections::HashMap<String, RadioTrack>,
    pub(super) playout: SharedPlayout,
    pub(super) current: Option<(String, u64, Option<u64>)>,
    /// Snapshot to persist when (and only when) the handoff fence
    /// accepts this staged playout. Staging itself never writes
    /// the authoritative file, or a discarded refresh would change
    /// what the station plays after a restart.
    pub(super) pending_save: Option<(SharedPlayout, u64, tuliprox_channels::PlayoutData)>,
}

impl RadioStation {
    pub(super) fn playout_directory(storage_dir: &str) -> PathBuf {
        Path::new(storage_dir).join("channels").join("radio")
    }

    pub(super) fn playout_file_name(&self) -> String { format!("{}.json", channel_dir_name(&self.id)) }

    /// Persists one playout snapshot and marks it saved only when
    /// the shared playout still is that snapshot. A replacement
    /// landing during the save restarts at generation 1, so the
    /// generation alone cannot tell the snapshots apart.
    pub(super) async fn save_playout_snapshot(
        &self,
        storage_dir: &str,
        shared: &SharedPlayout,
        generation: u64,
        data: &tuliprox_channels::PlayoutData,
    ) {
        let _save_guard = self.playout_save_lock.lock().await;
        match Playout::save_data(&Self::playout_directory(storage_dir), &self.playout_file_name(), data).await {
            Ok(()) => {
                let mut playout = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if playout.mutation_generation() == generation && playout.data() == *data {
                    playout.mark_saved(generation);
                }
            }
            Err(err) => warn!("radio station {} playout save failed: {err}", self.id),
        }
    }

    /// Builds the replacement schedule and track maps without touching
    /// the live runtime's inputs. The boundary refresh stages through
    /// here so the running feeder keeps reading its own snapshot until
    /// the handoff preparation validates ownership and installs the
    /// staged maps and playout for the fresh runtime.
    pub(super) async fn stage_playout(
        &self,
        station_config: &RadioStationConfig,
        storage_dir: &str,
        filtered: &[RadioTrack],
        current_playout: Option<SharedPlayout>,
    ) -> StagedPlayout {
        let candidates: Vec<PlayoutCandidate> = filtered
            .iter()
            .map(|track| {
                let mut candidate =
                    PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                        .with_group(track.album_artist.clone());
                if let Some(number) = track.track_no {
                    candidate =
                        candidate.with_order_key(tuliprox_channels::OrderKey::track(number, track.title.clone()));
                }
                candidate
            })
            .collect();
        let resolver = StaticResolver::new(candidates.clone());
        let resolved_candidates = resolver.resolve();
        let now = now_ms();
        let directory = Self::playout_directory(storage_dir);
        let file_name = self.playout_file_name();
        let mut playout = match current_playout {
            Some(shared) => shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            None => match Playout::load_playout(&directory, &file_name, &resolved_candidates).await {
                Ok(Some(playout)) => playout,
                Ok(None) => {
                    Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now)
                }
                Err(err) => {
                    warn!("radio station {} playout load failed: {err}", self.id);
                    Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now)
                }
            },
        };
        if !enumerator_kind_matches(station_config.order, &playout.data().enumerator) {
            playout = Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now);
        }
        let known_ids: std::collections::HashSet<&str> =
            filtered.iter().map(|track| track.candidate_id.as_str()).collect();
        playout.ensure_horizon(&resolver, now);
        if let Some((item, _)) = playout.item_at(now) {
            if !known_ids.contains(item.candidate_id.as_str()) {
                playout = Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now);
                playout.ensure_horizon(&resolver, now);
            }
        }
        let current =
            playout.item_at(now).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)));
        let shared = Arc::new(std::sync::Mutex::new(playout));
        let pending_save = {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.is_dirty().then(|| (Arc::clone(&shared), guard.mutation_generation(), guard.data()))
        };
        StagedPlayout {
            pending_save,
            candidates,
            tracks: filtered
                .iter()
                .map(|track| {
                    (
                        track.candidate_id.clone(),
                        TrackInfo::new(
                            track.path.clone(),
                            tuliprox_channels::audio::pipeline::format_track_title(&track.artist, &track.title),
                            track.duration_ms,
                        ),
                    )
                })
                .collect(),
            #[cfg(test)]
            tracks_test: filtered.iter().map(|track| (track.candidate_id.clone(), track.clone())).collect(),
            playout: shared,
            current,
        }
    }

    /// Loads the persisted playout or builds one over the snapshot,
    /// extends its horizon, and persists only when created, pruned,
    /// Extends the horizon for this listen and returns the instant
    /// its current item resolves at: a paused resume keeps the
    /// segment after the paused occurrence instead of pruning at
    /// wall-clock now, and resolves there because the bounded
    /// refill may not reach the wall clock after a long pause.
    fn apply_playout_horizon(
        playout: &mut Playout,
        resolver: &StaticResolver,
        prune_before_ms: Option<u64>,
        now: u64,
    ) -> u64 {
        match prune_before_ms {
            Some(prune_before) if prune_before < now => {
                playout.ensure_horizon_pruned_before(resolver, now, prune_before);
                prune_before
            }
            _ => {
                playout.ensure_horizon(resolver, now);
                now
            }
        }
    }

    /// The playout item covering one schedule instant, as the
    /// subscribe and now-playing positions consume it.
    fn playout_current_item(playout: &Playout, at_ms: u64) -> Option<(String, u64, Option<u64>)> {
        playout.item_at(at_ms).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
    }

    /// or extended. A cached or persisted enumerator whose kind does
    /// not match the configured order rebuilds, and a playout whose
    /// current item left the snapshot rebuilds from now: horizon
    /// extension protects the current item, so it would otherwise
    /// keep playing a track the live maps no longer hold. Returns
    /// the item covering now plus whether the playout was rebuilt
    /// or freshly installed by this call. With `publish_shared`
    /// off (now-playing polls) the snapshot only drives the
    /// playout; the live track maps stay untouched.
    pub(super) async fn ensure_playout(
        &self,
        inner: &mut StationInner,
        storage_dir: &str,
        filtered: &[RadioTrack],
        publish_shared: bool,
        prune_before_ms: Option<u64>,
    ) -> (Option<(String, u64, Option<u64>)>, bool) {
        let candidates: Vec<PlayoutCandidate> = filtered
            .iter()
            .map(|track| {
                let mut candidate =
                    PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                        .with_group(track.album_artist.clone());
                if let Some(number) = track.track_no {
                    candidate =
                        candidate.with_order_key(tuliprox_channels::OrderKey::track(number, track.title.clone()));
                }
                candidate
            })
            .collect();
        let resolver = StaticResolver::new(candidates.clone());
        let resolved_candidates = resolver.resolve();
        if publish_shared {
            {
                let mut slot = inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = candidates;
            }
            {
                let mut slot = inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = filtered
                    .iter()
                    .map(|track| {
                        (
                            track.candidate_id.clone(),
                            TrackInfo::new(
                                track.path.clone(),
                                tuliprox_channels::audio::pipeline::format_track_title(&track.artist, &track.title),
                                track.duration_ms,
                            ),
                        )
                    })
                    .collect();
            }
            inner.publish_generation = inner.publish_generation.saturating_add(1);
            #[cfg(test)]
            {
                inner.tracks = filtered.iter().map(|track| (track.candidate_id.clone(), track.clone())).collect();
            }
        }
        let now = now_ms();
        let mut rebuilt = false;
        if inner.playout.is_none() {
            rebuilt = true;
            let directory = Self::playout_directory(storage_dir);
            let file_name = self.playout_file_name();
            let built = match Playout::load_playout(&directory, &file_name, &resolved_candidates).await {
                Ok(Some(playout)) => playout,
                Ok(None) => Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now),
                Err(err) => {
                    warn!("radio station {} playout load failed: {err}", self.id);
                    Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now)
                }
            };
            inner.playout = Some(Arc::new(std::sync::Mutex::new(built)));
        }
        let Some(shared_playout) = inner.playout.clone() else { return (None, rebuilt) };
        let order_mismatch = {
            let playout = shared_playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            !enumerator_kind_matches(inner.station.order, &playout.data().enumerator)
        };
        if order_mismatch {
            let built = Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now);
            inner.playout = Some(Arc::new(std::sync::Mutex::new(built)));
            rebuilt = true;
        }
        let shared_playout = inner.playout.clone().unwrap_or(shared_playout);
        let known_ids: std::collections::HashSet<&str> =
            filtered.iter().map(|track| track.candidate_id.as_str()).collect();
        let (save_info, current) = {
            let mut playout = shared_playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let current_at = Self::apply_playout_horizon(&mut playout, &resolver, prune_before_ms, now);
            let current = Self::playout_current_item(&playout, current_at);
            if let Some((candidate_id, _, _)) = current.as_ref() {
                if !known_ids.contains(candidate_id.as_str()) {
                    *playout =
                        Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now);
                    playout.ensure_horizon(&resolver, now);
                    rebuilt = true;
                }
            }
            let save_info = playout.is_dirty().then(|| (playout.mutation_generation(), playout.data()));
            let current = Self::playout_current_item(&playout, current_at);
            (save_info, current)
        };
        if let Some((gen, data)) = save_info {
            self.save_playout_snapshot(storage_dir, &shared_playout, gen, &data).await;
        }
        (current, rebuilt)
    }
}
