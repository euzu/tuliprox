use super::{
    channel::{TvChannel, TvInner},
    now_ms,
};
use crate::model::TvChannel as TvChannelConfig;
use log::warn;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_channels::{
    tv_playout_dir, tv_playout_file_name, TvCandidate, TvPlayout, TvPlayoutData, TvPlayoutItemPlan, TvPlayoutSource,
    TvScheduleSpec, TvVideoInfo, TvVideoSource, DEFAULT_HORIZON_MS, HORIZON_REBUILD_THRESHOLD_MS,
};
use tuliprox_processing::processor::library::{
    enumerator_state_matches, tv_restore_enumerators, tv_schedule_specs, tv_time_zone, TvCatalogEntry, TvFilterCache,
};

/// Builds the next playout from the previous one's data. Without
/// a forced rebuild, a previous playout that still covers `now`
/// resumes as-is (extended when its horizon runs short) instead of
/// rebuilding past its items from end-of-horizon enumerator states.
/// Resume also requires the saved fingerprint to match the current
/// specs, collections, filler and time zone, and every saved
/// enumerator state to belong to its block order; an edited
/// schedule or catalog rebuilds instead of keeping stale items.
pub(super) fn build_playout(
    channel: &TvChannelConfig,
    facts: &TvScheduleFacts,
    previous: Option<&TvPlayoutData>,
    now: u64,
    force: bool,
    channel_id: &str,
) -> TvPlayout {
    let orders: Vec<shared::model::TvOrder> = channel.schedule.iter().map(|item| item.order).collect();
    let resumed = if force {
        None
    } else {
        let current_fingerprint = tuliprox_channels::tv_playout_fingerprint(
            &facts.specs,
            &facts.collections,
            &facts.filler_collection,
            facts.tz,
        );
        previous.and_then(|data| {
            let fingerprint_matches = !data.fingerprint.is_empty() && data.fingerprint == current_fingerprint;
            let orders_match = data.enumerator_states.len() == orders.len()
                && data
                    .enumerator_states
                    .iter()
                    .zip(&orders)
                    .all(|(state, order)| enumerator_state_matches(state, *order));
            let playout = TvPlayout::from_data(data.clone());
            (fingerprint_matches && orders_match && playout.item_at(now).is_some()).then_some(playout)
        })
    };
    if let Some(mut resumed) = resumed {
        resumed.extend_to(
            &facts.specs,
            &facts.collections,
            &facts.filler_collection,
            facts.tz,
            now,
            now,
            DEFAULT_HORIZON_MS,
            HORIZON_REBUILD_THRESHOLD_MS,
        );
        return resumed;
    }
    let (mut enumerators, mut filler_enumerator) =
        tv_restore_enumerators(previous, &orders, &facts.collections, &facts.filler_collection, channel_id);
    TvPlayout::rebuild_keep_current(
        previous,
        &facts.specs,
        &facts.collections,
        &facts.filler_collection,
        &mut enumerators,
        &mut filler_enumerator,
        facts.tz,
        now,
        DEFAULT_HORIZON_MS,
    )
}

/// Applies a pending schedule edit at an item boundary: rebuilds
/// the playout around the item on air from the live schedule
/// facts and clears the pending flag.
pub(super) fn apply_pending_playout_edit(inner: &mut TvInner, channel_id: &str) {
    if let Some(shared) = &inner.playout {
        let facts = inner.shared_schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        // The shared facts describe the channel as of the last
        // catalog-aware build. Rebuilding from facts of an older
        // channel config would play the old schedule and clear the
        // pending edit, so leave it pending for the next build
        // that carries fresh facts.
        let expected_filters: Vec<Option<String>> =
            inner.channel.schedule.iter().map(|item| item.filter.clone()).collect();
        let expected_filler = inner.channel.filler.as_ref().and_then(|filler| filler.filter.clone());
        let facts_current = facts.specs == tv_schedule_specs(&inner.channel)
            && facts.filters == expected_filters
            && facts.filler_present == inner.channel.filler.is_some()
            && facts.filler_filter == expected_filler
            && facts.collections.len() == inner.channel.schedule.len()
            && facts.tz == tv_time_zone(&inner.channel);
        if !facts_current {
            return;
        }
        if !facts.specs.is_empty() {
            let previous = { shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).data().clone() };
            let orders: Vec<shared::model::TvOrder> = inner.channel.schedule.iter().map(|item| item.order).collect();
            let (mut enumerators, mut filler_enumerator) = tv_restore_enumerators(
                Some(&previous),
                &orders,
                &facts.collections,
                &facts.filler_collection,
                channel_id,
            );
            let built = TvPlayout::rebuild_keep_current(
                Some(&previous),
                &facts.specs,
                &facts.collections,
                &facts.filler_collection,
                &mut enumerators,
                &mut filler_enumerator,
                facts.tz,
                now_ms(),
                DEFAULT_HORIZON_MS,
            );
            *shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = built;
        }
    }
    inner.pending_playout = false;
}

/// The item on air in an installed playout, if it covers now.
pub(super) fn playout_position(playout: Option<&SharedTvPlayout>) -> Option<(String, u64, Option<u64>)> {
    let guard = playout?.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.item_at(now_ms()).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
}

/// Extends the horizon when it runs short and returns the dirty
/// playout snapshot to persist, if any.
pub(super) fn playout_save_info(inner: &TvInner) -> Option<(SharedTvPlayout, String, u64, TvPlayoutData)> {
    let shared = inner.playout.as_ref()?;
    let now = now_ms();
    let needs_extend = {
        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.needs_extension(now, HORIZON_REBUILD_THRESHOLD_MS)
    };
    if needs_extend {
        let facts = inner.shared_schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if !facts.specs.is_empty() {
            let mut guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.extend_to(
                &facts.specs,
                &facts.collections,
                &facts.filler_collection,
                facts.tz,
                now,
                now,
                DEFAULT_HORIZON_MS,
                HORIZON_REBUILD_THRESHOLD_MS,
            );
        }
    }
    let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_dirty() && !inner.storage_dir.is_empty() {
        Some((Arc::clone(shared), inner.storage_dir.clone(), guard.mutation_generation(), guard.data().clone()))
    } else {
        None
    }
}

pub(super) type SharedTvPlayout = Arc<std::sync::Mutex<TvPlayout>>;

pub(super) struct LiveTvVideoSource {
    pub(super) videos: Arc<std::sync::RwLock<Arc<HashMap<String, TvVideoInfo>>>>,
}

impl TvVideoSource for LiveTvVideoSource {
    fn video(&self, candidate_id: &str) -> Option<TvVideoInfo> {
        let guard = self.videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(candidate_id).cloned()
    }
}

/// The resolved collections of one channel schedule. Collections
/// are shared: identical filter texts (across blocks and the filler)
/// reference one materialized collection, so cloning the facts only
/// bumps reference counts instead of copying candidate strings.
#[derive(Clone, Default)]
pub(super) struct TvScheduleFacts {
    pub(super) specs: Vec<TvScheduleSpec>,
    pub(super) collections: Vec<Arc<[Arc<TvCandidate>]>>,
    pub(super) filler_collection: Arc<[Arc<TvCandidate>]>,
    /// Schedule item filters the collections were resolved with,
    /// one per schedule item.
    pub(super) filters: Vec<Option<String>>,
    /// Whether a filler was configured, and its filter if any.
    pub(super) filler_present: bool,
    pub(super) filler_filter: Option<String>,
    pub(super) tz: chrono_tz::Tz,
}

pub(super) struct LiveTvPlayoutSource {
    pub(super) playout: SharedTvPlayout,
    pub(super) schedule: Arc<std::sync::RwLock<TvScheduleFacts>>,
}

impl TvPlayoutSource for LiveTvPlayoutSource {
    fn initial_item(
        &self,
        start_id: &str,
        start_offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Option<TvPlayoutItemPlan> {
        let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.initial_item(start_id, start_offset_ms, start_utc_ms)
    }

    fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
        let needs_extend = {
            let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.needs_extension(cursor_ms, HORIZON_REBUILD_THRESHOLD_MS)
                || guard.horizon_end_ms().is_none_or(|end| end <= cursor_ms)
        };
        if needs_extend {
            let facts = self.schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            if !facts.specs.is_empty() {
                let prune_before = cursor_ms.min(now_ms());
                let mut guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.extend_to(
                    &facts.specs,
                    &facts.collections,
                    &facts.filler_collection,
                    facts.tz,
                    prune_before,
                    cursor_ms,
                    DEFAULT_HORIZON_MS,
                    HORIZON_REBUILD_THRESHOLD_MS,
                );
            }
        }
        let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.item_after(cursor_ms)
    }
}

impl TvChannel {
    pub(super) fn playout_directory(storage_dir: &str) -> PathBuf { tv_playout_dir(Path::new(storage_dir)) }

    pub(super) fn playout_file_name(&self) -> String { tv_playout_file_name(&self.id) }

    /// Loads the persisted playout or rebuilds it over the current
    /// collections, keeping the item on air. Rebuilds run when no
    /// playout covers now, when the horizon runs short, or when a
    /// config change is pending; the snapshot replaces the stored
    /// video facts so playback follows the current catalog.
    pub(super) fn resolve_schedule_facts(
        &self,
        channel: &TvChannelConfig,
        entries: &[TvCatalogEntry],
    ) -> TvScheduleFacts {
        let mut filter_cache = TvFilterCache::new();
        let mut collections: Vec<Arc<[Arc<TvCandidate>]>> = Vec::with_capacity(channel.schedule.len());
        for item in &channel.schedule {
            match filter_cache.collection_with_compiled(entries, item.filter.as_deref(), item.t_filter.as_ref()) {
                Ok(collection) => collections.push(collection),
                Err(err) => {
                    warn!("tv channel {} filter does not parse: {err}", self.id);
                    collections.push(Arc::from(Vec::new()));
                }
            }
        }
        let filler_collection = match channel.filler.as_ref() {
            None => Arc::from(Vec::new()),
            Some(filler) => {
                match filter_cache.collection_with_compiled(entries, filler.filter.as_deref(), filler.t_filter.as_ref())
                {
                    Ok(collection) => collection,
                    Err(err) => {
                        warn!("tv channel {} filler filter does not parse: {err}", self.id);
                        Arc::from(Vec::new())
                    }
                }
            }
        };
        TvScheduleFacts {
            specs: tv_schedule_specs(channel),
            collections,
            filler_collection,
            filters: channel.schedule.iter().map(|item| item.filter.clone()).collect(),
            filler_present: channel.filler.is_some(),
            filler_filter: channel.filler.as_ref().and_then(|filler| filler.filter.clone()),
            tz: tv_time_zone(channel),
        }
    }

    /// Ensures the playout covers now and returns the item on air
    /// with its offset. Disk load and save run outside the inner
    /// lock; only short snapshots and the install take it. A loaded
    /// playout that still covers now resumes as-is (extended when
    /// its horizon runs short) instead of rebuilding past its items.
    pub(super) async fn ensure_playout(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        force: bool,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> Option<(String, u64, Option<u64>)> {
        let (channel, shared_schedule, previous, generation) = {
            let mut inner = self.inner.lock().await;
            inner.last_used = tokio::time::Instant::now();
            if inner.stopped {
                return None;
            }
            // A restart or config change since the catalog fetch
            // fenced this snapshot out: it must not overwrite the
            // shared videos, publish facts, or consume a pending
            // edit. Serve the position of the installed playout.
            if inner.config_generation != expected_generation || inner.directories != expected_directories {
                return playout_position(inner.playout.as_ref());
            }
            {
                let mut slot = inner.shared_videos.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = Arc::clone(videos);
            }
            let now = now_ms();
            let needs_build = force
                || inner.pending_playout
                || inner.playout.is_none()
                || inner.playout.as_ref().is_some_and(|playout| {
                    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.item_at(now).is_none() || guard.needs_extension(now, HORIZON_REBUILD_THRESHOLD_MS)
                });
            if !needs_build {
                let shared = inner.playout.as_ref()?;
                let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (item, offset) = guard.item_at(now)?;
                return Some((item.candidate_id.clone(), offset, Some(item.start_utc_ms)));
            }
            let previous = inner
                .playout
                .as_ref()
                .map(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).data().clone());
            (inner.channel.clone(), Arc::clone(&inner.shared_schedule), previous, expected_generation)
        };

        #[cfg(test)]
        {
            let gate = self.inner.lock().await.playout_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }
        let facts = self.resolve_schedule_facts(&channel, entries);
        {
            // Publish the facts under the inner lock with the
            // generation check, so a build that snapshotted an
            // older config never overwrites the facts a newer
            // build installed.
            let inner = self.inner.lock().await;
            if inner.stopped || inner.config_generation != generation || inner.directories != expected_directories {
                return playout_position(inner.playout.as_ref());
            }
            let mut slot = shared_schedule.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = facts.clone();
        }
        let directory = Self::playout_directory(storage_dir);
        let file_name = self.playout_file_name();
        let previous = match previous {
            Some(data) => Some(data),
            None if storage_dir.is_empty() => None,
            None => match TvPlayout::load(&directory, &file_name).await {
                Ok(previous) => previous,
                Err(err) => {
                    warn!("tv channel {} playout load failed: {err}", self.id);
                    None
                }
            },
        };
        let built = build_playout(&channel, &facts, previous.as_ref(), now_ms(), force, &self.id);
        let shared = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return None;
            }
            if inner.config_generation != generation || inner.directories != expected_directories {
                return playout_position(inner.playout.as_ref());
            }
            inner.pending_playout = false;
            if let Some(existing) = &inner.playout {
                *existing.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = built;
                Arc::clone(existing)
            } else {
                let shared = Arc::new(std::sync::Mutex::new(built));
                inner.playout = Some(Arc::clone(&shared));
                shared
            }
        };
        if !storage_dir.is_empty() {
            let (gen, data) = {
                let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (guard.mutation_generation(), guard.data().clone())
            };
            self.save_playout_file(&directory, &file_name, &shared, gen, &data).await;
        }
        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (item, offset) = guard.item_at(now_ms())?;
        Some((item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
    }

    /// Persists one playout snapshot under the file gate and marks
    /// it saved. A stopped channel writes nothing, so a save in
    /// flight at removal cannot recreate the deleted file. Returns
    /// whether the snapshot was saved.
    pub(super) async fn save_playout_file(
        &self,
        directory: &Path,
        file_name: &str,
        shared: &SharedTvPlayout,
        generation: u64,
        data: &TvPlayoutData,
    ) -> bool {
        let _gate = self.playout_file_gate.lock().await;
        if self.inner.lock().await.stopped {
            return false;
        }
        // Reject a snapshot a newer save already superseded: writing
        // it would put the older data back on disk after the newer
        // one landed. Generation alone cannot tell snapshots apart
        // (a replacement restarts at generation 1), so compare data.
        {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.mutation_generation() != generation || guard.data() != data {
                return false;
            }
        }
        match TvPlayout::save_data(directory, file_name, data).await {
            Ok(()) => {
                // Mark saved only when the shared playout still is
                // the snapshot just written and this directory is
                // still the channel root: a root change landing
                // during the save dirties the snapshot for the new
                // root, and marking it clean here would lose the
                // checkpoint transfer. A replacement landing
                // during the save restarts at generation 1, so the
                // generation alone cannot tell the snapshots apart;
                // the data can. Marking the replacement clean would
                // lose its dirty state with the old snapshot on disk.
                let current_root = self.inner.lock().await.storage_dir.clone();
                let mut guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.mutation_generation() == generation
                    && guard.data() == data
                    && Self::playout_directory(&current_root) == directory
                {
                    guard.mark_saved(generation);
                }
                true
            }
            Err(err) => {
                warn!("tv channel {} playout save failed: {err}", self.id);
                false
            }
        }
    }

    /// Re-resolves the shared schedule facts from the live catalog
    /// so a boundary rebuild sees the current channel config, not
    /// the facts of the config it replaces. A config change landing
    /// during the catalog load leaves the facts untouched.
    pub(super) async fn refresh_schedule_facts(&self) {
        let Some(state) = self.app_state() else {
            return;
        };
        let (channel, generation) = {
            let inner = self.inner.lock().await;
            if inner.stopped {
                return;
            }
            (inner.channel.clone(), inner.config_generation)
        };
        let Some(input) = state.app_config.get_input_by_name(&self.input_name) else {
            return;
        };
        // The fence compares the recorded selection against the
        // selection the catalog was loaded under, never against a
        // snapshot from before the load.
        let (entries, videos, directories) = state.tv.catalog_with_videos(&state, &input).await;
        let facts = self.resolve_schedule_facts(&channel, &entries);
        let inner = self.inner.lock().await;
        if inner.stopped || inner.config_generation != generation || inner.directories != directories {
            return;
        }
        {
            let mut slot = inner.shared_videos.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Arc::clone(&videos);
        }
        let mut slot = inner.shared_schedule.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = facts;
    }

    /// Deletes the persisted playout file of a removed channel, in
    /// the current storage directory and in the one the channel
    /// last ran under, so a re-created channel starts fresh.
    pub(super) async fn remove_playout_file(&self, storage_dir: &str) {
        let mut dirs: Vec<String> = Vec::new();
        if !storage_dir.is_empty() {
            dirs.push(storage_dir.to_string());
        }
        {
            let inner = self.inner.lock().await;
            if !inner.storage_dir.is_empty() && !dirs.iter().any(|dir| dir == &inner.storage_dir) {
                dirs.push(inner.storage_dir.clone());
            }
        }
        let _gate = self.playout_file_gate.lock().await;
        for dir in dirs {
            let path = Self::playout_directory(&dir).join(self.playout_file_name());
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => warn!("tv channel {} playout removal failed {}: {err}", self.id, path.display()),
            }
        }
    }
}
