use crate::{
    api::model::app_state::AppState,
    library::{
        album_lookups, artist_image_lookups, candidates_from_scan_dirs, folder_clusters_from_entries,
        load_artwork as load_deezer_artwork, plain_album_lookups, resolve_metadata_storage_path,
        run_artist_image_lookups, run_lastfm_lookups, run_musicbrainz_lookups, AlbumLookups, ArtistImageClient,
        ArtistImages, DeezerClient, DeezerService, LastfmClient, MetadataStorage, MusicBrainzClient, MusicBrainzFacts,
        MusicIndex, MusicLookups, MusicOverrideStore, MusicScanDir, ResolutionPass,
    },
};
use log::{debug, error, info, warn};
use shared::model::{EventKind, EventKindMask, EventMessage, PlaylistUpdateProgressDetail, PlaylistUpdateRunId};
use std::{path::Path, sync::Arc};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

/// Directory below the metadata storage for the paged parts of the music index.
const MUSIC_INDEX_DIR: &str = "music_index";

/// Delay before a failed index rebuild retries itself. A saved
/// override stays unpublished until a rebuild adopts it, so a
/// storage failure schedules one retry instead of dropping the
/// pending publication until the next unrelated trigger.
const MUSIC_INDEX_REBUILD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// The scan directories the index is built from.
fn enabled_scan_dirs(config: &tuliprox_core::model::Config) -> Vec<MusicScanDir> {
    config.library.as_ref().filter(|library| library.enabled).map_or_else(Vec::new, |library| {
        library
            .scan_directories
            .iter()
            .filter(|dir| dir.enabled)
            .map(|dir| MusicScanDir {
                path: dir.path.clone(),
                name: dir.name.clone(),
                content_type: dir.content_type,
                recursive: dir.recursive,
                name_pattern: dir.name_pattern.clone(),
            })
            .collect()
    })
}

/// Whether a Deezer job outcome changed the published index
/// inputs. A folder decision that reached disk counts even when a
/// later artwork cache write failed, so the committed decision
/// publishes now instead of waiting for an unrelated trigger.
/// Downloads count only when the combined write persisted them:
/// an unsaved download would reload unchanged on the next job and
/// rebuild forever.
fn deezer_outcome_needs_rebuild(outcome: &crate::library::ResolutionRunOutcome) -> bool {
    outcome.folders.persisted_changed || (outcome.artwork.downloads > 0 && outcome.cache_persisted)
}

/// A missing file counts as empty, not as damaged.
async fn has_damaged_facts(dir: &Path) -> bool {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || MusicBrainzFacts::load(&dir).is_err()).await.unwrap_or(false)
}

/// The facts for one build. An unreadable file fails the build
/// while an index stands, so the job can replace it.
fn load_facts_for_build(dir: Option<&Path>, has_index: bool) -> Result<MusicBrainzFacts, std::io::Error> {
    match dir.map(MusicBrainzFacts::load) {
        Some(Err(err)) if has_index => Err(err),
        Some(Err(err)) => {
            error!("The music index is built without the MusicBrainz facts, they could not be read: {err}");
            Ok(MusicBrainzFacts::default())
        }
        Some(Ok(facts)) => Ok(facts),
        None => Ok(MusicBrainzFacts::default()),
    }
}

/// The stored artist images for one build, with the same policy
/// as the facts above.
fn load_images_for_build(dir: Option<&Path>, has_index: bool) -> Result<ArtistImages, std::io::Error> {
    match dir.map(ArtistImages::load) {
        Some(Err(err)) if has_index => Err(err),
        Some(Err(err)) => {
            error!("The music index is built without the artist images, they could not be read: {err}");
            Ok(ArtistImages::default())
        }
        Some(Ok(images)) => Ok(images),
        None => Ok(ArtistImages::default()),
    }
}

/// A missing file counts as empty, not as damaged.
async fn has_damaged_images(dir: &Path) -> bool {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || ArtistImages::load(&dir).is_err()).await.unwrap_or(false)
}

/// Whether applying the overrides can turn any entry into a
/// Deezer candidate. An override that names a known artist and
/// album makes a tagless track searchable even though its raw
/// tags yield no candidate.
fn override_candidates_exist(
    entries: &[crate::library::MetadataCacheEntry],
    scan_dirs: &[MusicScanDir],
    overrides: &std::collections::BTreeMap<String, crate::library::TrackMetadataOverride>,
) -> bool {
    if overrides.is_empty() {
        return false;
    }
    let roots: Vec<(std::path::PathBuf, bool, String)> = scan_dirs
        .iter()
        .map(|dir| (std::path::PathBuf::from(&dir.path), dir.recursive, dir.name_pattern.clone()))
        .collect();
    let effective: Vec<crate::library::MetadataCacheEntry> = entries
        .iter()
        .map(|entry| match overrides.get(&entry.file_path) {
            Some(override_entry) => {
                let derived =
                    crate::library::derive_music_names_for_path(std::path::Path::new(&entry.file_path), &roots);
                crate::library::apply_override_to_entry_with_derived(entry, Some(override_entry), Some(&derived))
                    .into_owned()
            }
            None => entry.clone(),
        })
        .collect();
    !candidates_from_scan_dirs(&effective, scan_dirs).is_empty()
}

/// Outcome of clearing live override stamps before a rebuild.
#[derive(Debug, PartialEq, Eq)]
enum StampReset {
    /// The stamps clear and the obligation clears with them.
    Cleared,
    /// The persisted owed set stays unreadable, so pruning waits.
    ClearedPruneBlocked,
    /// The clear save fails, so the obligation stays for a retry.
    Failed,
}

impl AppState {
    /// The music override store for the resolved metadata storage
    /// path, sharing this state's mutation lock.
    pub(crate) fn music_override_store(&self) -> MusicOverrideStore {
        let config = self.app_config.config.load_full();
        MusicOverrideStore::new(
            resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir),
            Arc::clone(&self.music_override_lock),
        )
    }

    /// Starts a catalog reload and index rebuild in the background.
    /// The holder coalesces overlapping triggers into one follow-up run.
    pub(crate) fn spawn_music_index_rebuild(self: &Arc<Self>) {
        let app_state = Arc::clone(self);
        tokio::spawn(async move {
            app_state.rebuild_music_index().await;
        });
    }

    /// Schedules one delayed rebuild after a failed run. The
    /// holder coalesces failures into at most one pending timer,
    /// and a successful rebuild invalidates that timer, so retry
    /// work stays bounded while storage is unavailable. The
    /// retry claims a fresh generation when it fires, and a
    /// retry that fails schedules the next one.
    fn schedule_music_index_rebuild_retry(self: &Arc<Self>) {
        let Some(retry_id) = self.music_index.claim_rebuild_retry() else {
            return;
        };
        let app_state = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(MUSIC_INDEX_REBUILD_RETRY_DELAY).await;
            if app_state.music_index.release_rebuild_retry(retry_id) {
                app_state.spawn_music_index_rebuild();
            }
        });
    }

    async fn remember_pending_stamp_resets(
        &self,
        storage_path: &std::path::Path,
        owed: std::collections::HashSet<String>,
    ) {
        if owed.is_empty() {
            return;
        }
        let mut union = owed;
        self.music_pending_stamp_resets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(storage_path.to_path_buf())
            .or_default()
            .extend(union.clone());
        // Persist beside the overrides so the obligation survives a
        // restart; the in-memory set above stays the fallback when
        // the persist itself fails.
        let store = MusicOverrideStore::new(storage_path.to_path_buf(), Arc::clone(&self.music_override_lock));
        // An unreadable persisted set is kept as it is: overwriting
        // it with this set would drop the obligations it holds. The
        // in-memory set still covers this run.
        match store.load_pending_stamp_resets().await {
            Ok(persisted) => {
                union.extend(persisted);
                if let Err(err) = store.persist_pending_stamp_resets(&union).await {
                    error!("Music override stamp reset persist failed: {err}");
                }
            }
            Err(err) => error!("Music override stamp resets unreadable, not rewritten: {err}"),
        }
    }

    /// Clears the missing stamps of every live path plus any reset
    /// still owed from an earlier failed save, scoped to the
    /// captured storage path. Returns `Failed` when the save
    /// fails: the obligation stays for the retry rebuild, whose
    /// prune must not count an absence from the old stamp.
    /// Returns `ClearedPruneBlocked` when the persisted owed set
    /// stays unreadable: the known paths clear, but the file and
    /// the in-memory obligation stay, so the caller skips pruning
    /// for this rebuild. Returns `Cleared` otherwise, with the
    /// obligation forgotten.
    async fn reset_live_override_stamps(
        &self,
        storage_path: &std::path::Path,
        live_paths: &std::collections::HashSet<String>,
    ) -> StampReset {
        let overrides_store =
            MusicOverrideStore::new(storage_path.to_path_buf(), Arc::clone(&self.music_override_lock));
        let mut clear_paths = live_paths.clone();
        let memory_owed = self
            .music_pending_stamp_resets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(storage_path)
            .cloned()
            .unwrap_or_default();
        clear_paths.extend(memory_owed);
        // An unreadable persisted set does not abort the reset:
        // the known paths still clear, the file stays for a later
        // read, and the reset reports the blocked prune.
        let persisted_unreadable = match overrides_store.load_pending_stamp_resets().await {
            Ok(persisted) => {
                clear_paths.extend(persisted);
                false
            }
            Err(err) => {
                error!("Music override stamp resets unreadable: {err}");
                true
            }
        };
        if let Err(err) = overrides_store.clear_live_stamps(&clear_paths).await {
            error!("Music override stamp reset failed: {err}");
            let owed: std::collections::HashSet<String> = match overrides_store.load().await {
                Ok(map) => clear_paths
                    .iter()
                    .filter(|path| map.get(*path).is_some_and(|entry| entry.missing_since_ms.is_some()))
                    .cloned()
                    .collect(),
                Err(_) => clear_paths,
            };
            self.remember_pending_stamp_resets(storage_path, owed).await;
            return StampReset::Failed;
        }
        if persisted_unreadable {
            return StampReset::ClearedPruneBlocked;
        }
        self.forget_pending_stamp_resets(storage_path).await;
        StampReset::Cleared
    }

    async fn forget_pending_stamp_resets(&self, storage_path: &std::path::Path) {
        self.music_pending_stamp_resets.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(storage_path);
        let store = MusicOverrideStore::new(storage_path.to_path_buf(), Arc::clone(&self.music_override_lock));
        if let Err(err) = store.forget_pending_stamp_resets().await {
            error!("Music override stamp reset forget failed: {err}");
        }
    }

    async fn rebuild_music_index(self: &Arc<Self>) {
        // Single-flight in the holder: a trigger during a running
        // rebuild marks it dirty and this loop runs one follow-up
        // rebuild after it, instead of loading the catalog in parallel.
        let Some(mut guard) = self.music_index.try_begin_rebuild() else {
            return;
        };
        loop {
            let generation = guard.generation();
            let completed = self.rebuild_music_index_once(generation).await;
            if let Some(next) = guard.finish() {
                guard = next;
            } else {
                if completed {
                    self.music_index.invalidate_rebuild_retry_for_generation(generation);
                } else {
                    self.schedule_music_index_rebuild_retry();
                }
                break;
            }
        }
    }

    /// Publishes the empty index and, when it lands, retires
    /// cover files the empty snapshot and the override map no
    /// longer reference. A superseded publish sweeps nothing:
    /// the newer snapshot owns its references.
    async fn publish_empty_and_sweep_covers(self: &Arc<Self>, generation: u64, config: &tuliprox_core::model::Config) {
        if self.music_index.publish(generation, MusicIndex::empty()) {
            let store = MusicOverrideStore::new(
                resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir),
                Arc::clone(&self.music_override_lock),
            );
            if let Err(err) = store.sweep_unreferenced_cover_files(&std::collections::HashSet::new()).await {
                error!("Music cover sweep failed: {err}");
            }
        }
    }

    /// One rebuild run. Returns false only when storage or the
    /// build task failed before a publish decision, so the caller
    /// schedules a retry; a superseded or intentionally empty
    /// publish counts as completed.
    async fn rebuild_music_index_once(self: &Arc<Self>, generation: u64) -> bool {
        let config = self.app_config.config.load_full();
        // The catalog serves the Web UI music APIs, so only a music
        // target gates it. The `subsonic.enabled` switch gates the
        // external `/rest` API alone.
        if !self.app_config.sources.load().any_target_has_music() {
            self.publish_empty_and_sweep_covers(generation, &config).await;
            return true;
        }
        let scan_dirs = enabled_scan_dirs(&config);
        if scan_dirs.is_empty() {
            self.publish_empty_and_sweep_covers(generation, &config).await;
            return true;
        }
        let ignored_articles = config.subsonic.as_ref().map_or_else(
            || tuliprox_core::model::SubsonicConfig::default().ignored_articles,
            |subsonic| subsonic.ignored_articles.clone(),
        );
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let storage = MetadataStorage::new(storage_path.clone());
        if let Err(err) = storage.initialize().await {
            error!("Music index rebuild failed to open the catalog storage: {err}");
            return false;
        }
        // Best-effort load: the index is a derived cache, so unreadable
        // entries are skipped instead of freezing the snapshot. A
        // failed listing keeps the previous index instead of
        // replacing it with an empty one.
        let (entries, catalog_complete) = match storage.load_all_best_effort_with_completeness().await {
            Ok(loaded) => loaded,
            Err(err) => {
                error!("Music index rebuild failed to list the catalog storage: {err}");
                return false;
            }
        };
        // Admin overrides apply before grouping and filtering. A
        // complete rebuild also prunes overrides of removed files
        // that stayed missing for 30 days, but only on a complete
        // catalog reading: an unreadable row is unknown state,
        // not evidence that its file was removed. Clearing the
        // stamp of every readable path runs on every rebuild, so
        // a returning track restarts its retention clock even
        // while another row stays unreadable. The store rides
        // the storage path captured above, so one rebuild never
        // mixes two storage snapshots.
        let overrides_store = MusicOverrideStore::new(storage_path.clone(), Arc::clone(&self.music_override_lock));
        let live_paths: std::collections::HashSet<String> =
            entries.iter().map(|entry| entry.file_path.clone()).collect();
        let prune_blocked = match self.reset_live_override_stamps(&storage_path, &live_paths).await {
            StampReset::Cleared => false,
            StampReset::ClearedPruneBlocked => true,
            StampReset::Failed => return false,
        };
        if catalog_complete && !prune_blocked {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX));
            if let Err(err) = overrides_store.prune_orphans(&live_paths, now_ms).await {
                error!("Music override prune failed: {err}");
            }
        } else if prune_blocked {
            debug!("Music index rebuild skips override pruning until the stamp-reset file is readable");
        } else {
            debug!("Music index rebuild skips override pruning on an unreadable catalog row");
        }
        // An unreadable override store fails the rebuild instead
        // of publishing an index without the edits: the previous
        // index stays live and the caller schedules a retry.
        let overrides = match overrides_store.load().await {
            Ok(overrides) => overrides,
            Err(err) => {
                error!("Music index rebuild failed to load the override store: {err}");
                return false;
            }
        };
        let mut deezer = load_deezer_artwork(&storage.deezer_dir()).await;
        if !config.metadata_update.as_ref().is_some_and(|update| update.deezer.enabled) {
            deezer.folders.clear();
        }
        let index_dir = storage_path.join(MUSIC_INDEX_DIR);
        let facts_dir = config
            .metadata_update
            .as_ref()
            .is_some_and(|update| update.musicbrainz.enabled)
            .then(|| storage.musicbrainz_dir());
        // Stored artist images show only while a source key is set.
        let images_dir = config
            .subsonic
            .as_ref()
            .is_some_and(|subsonic| subsonic.artist_images.has_any_key())
            .then(|| storage.artist_images_dir());
        let has_index = self.music_index.load().track_count() > 0;
        let built = tokio::task::spawn_blocking(move || -> Result<MusicIndex, std::io::Error> {
            let facts = load_facts_for_build(facts_dir.as_deref(), has_index)?;
            let images = load_images_for_build(images_dir.as_deref(), has_index)?;
            let lookups = MusicLookups { deezer: &deezer, facts: &facts, artist_images: &images };
            let mut index =
                MusicIndex::build_with_lookups(&entries, &scan_dirs, &ignored_articles, lookups, &overrides);
            index.set_partial(!catalog_complete);
            if let Err(err) = index.page_out_track_tags(&index_dir) {
                error!("Music track tags stay in memory, their file could not be written: {err}");
            }
            Ok(index)
        })
        .await;
        match built {
            Ok(Err(err)) => {
                warn!("Music index rebuild keeps the previous index, the stored lookup facts could not be read: {err}");
                // The lookup job replaces an unreadable file.
                self.spawn_deezer_artwork_job();
                false
            }
            Ok(Ok(index)) => self.publish_music_index(generation, index, &overrides_store).await,
            Err(err) => {
                error!("Music index rebuild failed: {err}");
                false
            }
        }
    }

    async fn publish_music_index(
        self: &Arc<Self>,
        generation: u64,
        index: MusicIndex,
        overrides_store: &MusicOverrideStore,
    ) -> bool {
        let count = index.track_count();
        let published_refs = index.custom_cover_files();
        if self.music_index.publish(generation, index) {
            info!("Music index rebuilt: {count} tracks");
            // Superseded cover files retire only now that
            // the new snapshot is live; a sweep failure
            // leaves them for the next rebuild.
            if let Err(err) = overrides_store.sweep_unreferenced_cover_files(&published_refs).await {
                error!("Music cover sweep failed: {err}");
            }
            self.spawn_deezer_artwork_job();
        } else {
            debug!("Music index rebuild dropped: a newer rebuild superseded it");
        }
        true
    }

    /// Starts the online music lookups in the background. One job
    /// runs at a time; overlapping triggers coalesce into one
    /// follow-up run after the active job finishes.
    pub(crate) fn spawn_deezer_artwork_job(self: &Arc<Self>) {
        // The slot lives on this holder; its guard releases the
        // slot when the job task ends or is aborted. The guard
        // stays with this supervisor while each job runs in its
        // own task, so a panicked job still finishes through the
        // guard and a dirty follow-up keeps its run.
        let Some(mut guard) = self.music_index.try_begin_deezer_job() else {
            return;
        };
        let app_state = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let job_state = Arc::clone(&app_state);
                if let Err(err) = tokio::spawn(async move {
                    // A rebuild starts the next job with the new names.
                    if !job_state.run_deezer_artwork_job().await {
                        job_state.run_lastfm_job().await;
                        job_state.run_musicbrainz_job().await;
                        job_state.run_artist_images_job().await;
                    }
                })
                .await
                {
                    if err.is_panic() {
                        error!("Music lookup job panicked: {err}");
                    }
                }
                match guard.finish() {
                    Some(next) => guard = next,
                    None => break,
                }
            }
        });
    }

    /// Resolves ambiguous single folders, then looks up artwork
    /// for albums and artists without images when Deezer is
    /// enabled, and rebuilds the music index so the new names
    /// and covers show. Disabling Deezer in the config stops
    /// the run between lookups; the run does no network work at
    /// all while disabled. Returns whether it started a rebuild.
    async fn run_deezer_artwork_job(self: &Arc<Self>) -> bool {
        let config = self.app_config.config.load_full();
        let Some(deezer_config) = config.metadata_update.as_ref().map(|update| update.deezer.clone()) else {
            return false;
        };
        if !deezer_config.enabled {
            return false;
        }
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let storage = MetadataStorage::new(storage_path.clone());
        if storage.initialize().await.is_err() {
            return false;
        }
        let (entries, catalog_complete) = match storage.load_all_best_effort_with_completeness().await {
            Ok(loaded) => loaded,
            Err(err) => {
                error!("Deezer artwork lookup cannot list the catalog storage: {err}");
                return false;
            }
        };
        // Candidates and cache keys use the override-applied
        // names, like the index build; an unreadable store stops
        // the job instead of caching covers under raw names.
        let overrides_store = MusicOverrideStore::new(storage_path, Arc::clone(&self.music_override_lock));
        let overrides = match overrides_store.load().await {
            Ok(overrides) => overrides,
            Err(err) => {
                error!("Deezer artwork lookup cannot load the override store: {err}");
                return false;
            }
        };
        let scan_dirs: Vec<MusicScanDir> =
            config.library.as_ref().filter(|library| library.enabled).map_or_else(Vec::new, |library| {
                library
                    .scan_directories
                    .iter()
                    .filter(|dir| dir.enabled)
                    .map(|dir| MusicScanDir {
                        path: dir.path.clone(),
                        name: dir.name.clone(),
                        content_type: dir.content_type,
                        recursive: dir.recursive,
                        name_pattern: dir.name_pattern.clone(),
                    })
                    .collect()
            });
        let deezer_dir = storage.deezer_dir();
        let has_deezer_dir = tokio::fs::try_exists(&deezer_dir).await.unwrap_or(false);
        if !deezer_config.similar_artists
            && !has_deezer_dir
            && folder_clusters_from_entries(&entries, &scan_dirs).is_empty()
            && candidates_from_scan_dirs(&entries, &scan_dirs).is_empty()
            && !override_candidates_exist(&entries, &scan_dirs, &overrides)
        {
            return false;
        }
        let http = self.http_clients.default.load_full().as_ref().clone();
        let image_http = self.http_clients.no_redirect.load_full().as_ref().clone();
        let service =
            DeezerService::new(DeezerClient::new(http, image_http, deezer_config.rate_limit_per_sec), deezer_dir);
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(0));
        let app_config = self.app_config.clone();
        let shutdown_token = self.cancel_tokens.load_full().subsonic.clone();
        let cancelled = move || {
            shutdown_token.is_cancelled()
                || app_config.config.load().metadata_update.as_ref().is_none_or(|update| !update.deezer.enabled)
        };
        let outcome = service
            .run_resolution_pass(ResolutionPass {
                config: &deezer_config,
                entries: &entries,
                scan_dirs: &scan_dirs,
                overrides: &overrides,
                now_secs,
                catalog_complete,
                cancelled: &cancelled,
            })
            .await;
        if deezer_outcome_needs_rebuild(&outcome) {
            // The new index starts the next job, which then knows
            // the final artist names.
            self.spawn_music_index_rebuild();
            return true;
        }
        if !deezer_config.similar_artists || outcome.artwork.stopped || outcome.artwork.skipped_running {
            return false;
        }
        // A first run over a large library takes long, so it makes
        // way for a waiting job, which continues where this stopped.
        let index = self.music_index.load();
        let artists: Vec<String> = index.artists().iter().map(|artist| artist.name.to_string()).collect();
        let drop_gone = !index.is_partial();
        drop(index);
        let music_index = Arc::clone(&self.music_index);
        let app_config = self.app_config.clone();
        let interrupted = move || {
            cancelled()
                || music_index.deezer_job_requested()
                || app_config.config.load().metadata_update.as_ref().is_none_or(|update| !update.deezer.similar_artists)
        };
        service.run_relations(&deezer_config, artists, now_secs, drop_gone, &interrupted).await;
        false
    }

    /// Looks up biographies and similar artists at Last.fm for the
    /// artists of the published index. The answers read the stored
    /// records per request, so the index is not rebuilt for this job.
    /// Without an API key the run does nothing and warns once.
    async fn run_lastfm_job(self: &Arc<Self>) {
        let config = self.app_config.config.load_full();
        let Some(settings) = config.metadata_update.as_ref().map(|update| update.lastfm.clone()) else {
            return;
        };
        if !settings.enabled {
            return;
        }
        // The key belongs to the scrobbling settings and also serves
        // this lookup while scrobbling itself is off.
        let api_key = config
            .subsonic
            .as_ref()
            .and_then(|subsonic| subsonic.scrobbling.lastfm.api_key.clone())
            .filter(|key| !key.trim().is_empty() && !key.contains("${env:"));
        let http = self.http_clients.default.load_full().as_ref().clone();
        let client = LastfmClient::new(http, api_key);
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let dir = MetadataStorage::new(storage_path).lastfm_dir();
        let index = self.music_index.load();
        let artists: Vec<String> = index.artists().iter().map(|artist| artist.name.to_string()).collect();
        let drop_gone = !index.is_partial();
        drop(index);
        let now_secs = chrono::Utc::now().timestamp();
        let music_index = Arc::clone(&self.music_index);
        let shutdown_token = self.cancel_tokens.load_full().subsonic.clone();
        let app_config = self.app_config.clone();
        let interrupted = move || {
            shutdown_token.is_cancelled()
                || music_index.deezer_job_requested()
                || app_config.config.load().metadata_update.as_ref().is_none_or(|update| !update.lastfm.enabled)
        };
        run_lastfm_lookups(&client, &dir, &settings, artists, now_secs, drop_gone, &interrupted).await;
    }

    /// The lookup candidates of the catalog without any stored facts.
    async fn plain_album_lookups(
        &self,
        config: &tuliprox_core::model::Config,
        storage_path: std::path::PathBuf,
    ) -> Option<AlbumLookups> {
        let storage = MetadataStorage::new(storage_path.clone());
        if storage.initialize().await.is_err() {
            return None;
        }
        let (entries, catalog_complete) = match storage.load_all_best_effort_with_completeness().await {
            Ok(loaded) => loaded,
            Err(err) => {
                error!("MusicBrainz lookup cannot list the catalog storage: {err}");
                return None;
            }
        };
        let overrides_store = MusicOverrideStore::new(storage_path, Arc::clone(&self.music_override_lock));
        let overrides = match overrides_store.load().await {
            Ok(overrides) => overrides,
            Err(err) => {
                error!("MusicBrainz lookup cannot load the override store: {err}");
                return None;
            }
        };
        let scan_dirs = enabled_scan_dirs(config);
        if scan_dirs.is_empty() {
            return None;
        }
        let ignored_articles = config.subsonic.as_ref().map_or_else(
            || tuliprox_core::model::SubsonicConfig::default().ignored_articles,
            |subsonic| subsonic.ignored_articles.clone(),
        );
        let mut deezer = load_deezer_artwork(&storage.deezer_dir()).await;
        if !config.metadata_update.as_ref().is_some_and(|update| update.deezer.enabled) {
            deezer.folders.clear();
        }
        let lookups = tokio::task::spawn_blocking(move || {
            plain_album_lookups(&entries, catalog_complete, &scan_dirs, &ignored_articles, &deezer, &overrides)
        });
        lookups.await.ok()
    }

    /// Looks up the albums that still miss a year, a genre or a
    /// cover after the tags and Deezer, and rebuilds the index when
    /// something was found. Like the relations it makes way for a
    /// waiting job and continues where it stopped.
    async fn run_musicbrainz_job(self: &Arc<Self>) {
        let config = self.app_config.config.load_full();
        let Some(settings) = config.metadata_update.as_ref().map(|update| update.musicbrainz.clone()) else {
            return;
        };
        if !settings.enabled {
            return;
        }
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let dir = MetadataStorage::new(storage_path.clone()).musicbrainz_dir();
        let was_damaged = has_damaged_facts(&dir).await;
        let albums = if was_damaged {
            // The kept index still shows what the lost facts filled in, so it has no candidates.
            let Some(albums) = self.plain_album_lookups(&config, storage_path).await else { return };
            albums
        } else {
            album_lookups(&self.music_index.load())
        };
        let client = MusicBrainzClient::new(
            self.http_clients.default.load_full().as_ref().clone(),
            self.http_clients.no_redirect.load_full().as_ref().clone(),
        );
        let now_secs = chrono::Utc::now().timestamp();
        let music_index = Arc::clone(&self.music_index);
        let shutdown_token = self.cancel_tokens.load_full().subsonic.clone();
        let app_config = self.app_config.clone();
        let interrupted = move || {
            shutdown_token.is_cancelled()
                || music_index.deezer_job_requested()
                || app_config.config.load().metadata_update.as_ref().is_none_or(|update| !update.musicbrainz.enabled)
        };
        let summary = run_musicbrainz_lookups(&client, &dir, &settings, albums, now_secs, &interrupted).await;
        // The kept index still shows the lost facts. A file that is still damaged could not be replaced,
        // and as each rebuild starts this job again, a rebuild for it would never end.
        if summary.found > 0 || (was_damaged && !has_damaged_facts(&dir).await) {
            self.spawn_music_index_rebuild();
        }
    }

    /// Looks up artist images at `TheAudioDB` and fanart.tv for the
    /// artists of the published index that still have none, and
    /// rebuilds the index when an image was found and stored.
    /// Like the other lookups it makes way for a waiting job and
    /// continues where it stopped. A source runs only while its
    /// key is set.
    async fn run_artist_images_job(self: &Arc<Self>) {
        let config = self.app_config.config.load_full();
        let Some(settings) = config.subsonic.as_ref().map(|subsonic| subsonic.artist_images.clone()) else {
            return;
        };
        if !settings.has_any_key() {
            return;
        }
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let dir = MetadataStorage::new(storage_path).artist_images_dir();
        let was_damaged = has_damaged_images(&dir).await;
        let client = ArtistImageClient::new(
            self.http_clients.default.load_full().as_ref().clone(),
            self.http_clients.no_redirect.load_full().as_ref().clone(),
            settings.theaudiodb_api_key.clone(),
            settings.fanart_api_key.clone(),
        );
        let now_secs = chrono::Utc::now().timestamp();
        let music_index = Arc::clone(&self.music_index);
        let shutdown_token = self.cancel_tokens.load_full().subsonic.clone();
        let app_config = self.app_config.clone();
        let interrupted = move || {
            shutdown_token.is_cancelled()
                || music_index.deezer_job_requested()
                || !app_config
                    .config
                    .load()
                    .subsonic
                    .as_ref()
                    .is_some_and(|subsonic| subsonic.artist_images.has_any_key())
        };
        let summary = run_artist_image_lookups(
            &client,
            &dir,
            &settings,
            artist_image_lookups(&self.music_index.load()),
            now_secs,
            &interrupted,
        )
        .await;
        // Only a stored image rebuilds: it removes the artist
        // from the candidates, so the follow-up job stays idle
        // instead of rebuilding on the same finds again and again.
        if summary.found > 0 || (was_damaged && !has_damaged_images(&dir).await) {
            self.spawn_music_index_rebuild();
        }
    }

    /// Follows playlist-triggered library rescans on the event bus and
    /// rebuilds the music index after a successful one. The scanning
    /// flag follows the rescan start and end details.
    pub(crate) fn spawn_music_index_rescan_listener(self: &Arc<Self>, cancel_token: &CancellationToken) {
        let mask = EventKindMask::new().with(EventKind::PlaylistUpdateProgress);
        let mut receiver = self.event_manager.subscribe_filtered(mask);
        let app_state = Arc::clone(self);
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    () = cancel_token.cancelled() => {
                        app_state.music_index.reset_listener_scans();
                        break;
                    }
                    message = receiver.recv() => message,
                };
                match message {
                    Ok(message) => match library_rescan_action(&message) {
                        LibraryRescanAction::Started(key) => {
                            app_state.music_index.listener_scan_started_key(&key);
                        }
                        LibraryRescanAction::Succeeded(key) => {
                            app_state.music_index.listener_scan_finished_key(&key);
                            app_state.spawn_music_index_rebuild();
                        }
                        LibraryRescanAction::Failed(key) => {
                            app_state.music_index.listener_scan_finished_key(&key);
                        }
                        LibraryRescanAction::Ignore => {}
                    },
                    // Missed events may hide a finished scan, so the
                    // listener share restarts from zero and a rebuild
                    // runs; the generation guard keeps the rebuild safe.
                    Err(RecvError::Lagged(_)) => {
                        app_state.music_index.reset_listener_scans();
                        app_state.spawn_music_index_rebuild();
                    }
                    Err(RecvError::Closed) => {
                        app_state.music_index.reset_listener_scans();
                        break;
                    }
                }
            }
        });
    }
}

enum LibraryRescanAction {
    Started(String),
    Succeeded(String),
    Failed(String),
    Ignore,
}

fn library_rescan_action(message: &EventMessage) -> LibraryRescanAction {
    let EventMessage::PlaylistUpdateProgress(event) = message else {
        return LibraryRescanAction::Ignore;
    };
    // The key ties terminal events to their start event, so a second
    // terminal event for one run cannot finish another run's count.
    let key = format!(
        "{}:{}",
        event.run_id.as_ref().map_or("", PlaylistUpdateRunId::as_ref),
        event.input_id.map_or_else(|| "?".to_string(), |input_id| input_id.to_string())
    );
    match event.detail {
        Some(PlaylistUpdateProgressDetail::LibraryRescanStarted) => LibraryRescanAction::Started(key),
        Some(PlaylistUpdateProgressDetail::LibraryRescanFailed) => LibraryRescanAction::Failed(key),
        // A finished scan updates the catalog even when single files failed,
        // so per-file errors never block the index rebuild.
        Some(PlaylistUpdateProgressDetail::LibraryScanResult) => LibraryRescanAction::Succeeded(key),
        _ => LibraryRescanAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        deezer_outcome_needs_rebuild, has_damaged_facts, library_rescan_action, override_candidates_exist,
        LibraryRescanAction, StampReset,
    };
    use shared::model::{
        EventMessage, LibraryScanResult, PlaylistUpdateProgressDetail, PlaylistUpdateProgressEvent,
        PlaylistUpdateRunId, PlaylistUpdateRunOrder,
    };
    use std::sync::Arc;

    fn scan_result(errors: usize) -> LibraryScanResult {
        LibraryScanResult {
            files_scanned: 1,
            groups_scanned: 1,
            files_added: 0,
            files_updated: 0,
            files_removed: 0,
            files_skipped: 0,
            errors,
        }
    }

    #[test]
    fn deezer_rebuild_follows_committed_folder_changes_past_a_failed_artwork_save() {
        let mut outcome = crate::library::ResolutionRunOutcome {
            artwork: crate::library::DeezerRunSummary { downloads: 1, ..Default::default() },
            folders: crate::library::FolderRunSummary {
                changed: true,
                cache_persisted: false,
                persisted_changed: true,
                ..Default::default()
            },
            cache_persisted: false,
        };
        assert!(
            deezer_outcome_needs_rebuild(&outcome),
            "a folder decision that reached disk rebuilds even when the later artwork save failed"
        );
        outcome.folders.persisted_changed = false;
        assert!(
            !deezer_outcome_needs_rebuild(&outcome),
            "an unsaved download alone must not rebuild: the next job would repeat it forever"
        );
        outcome.cache_persisted = true;
        assert!(deezer_outcome_needs_rebuild(&outcome), "a fully persisted download rebuilds");
        outcome.artwork.downloads = 0;
        outcome.cache_persisted = false;
        assert!(!deezer_outcome_needs_rebuild(&outcome), "no committed change needs no rebuild");
    }

    #[tokio::test]
    async fn missing_facts_are_not_damaged_facts() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!has_damaged_facts(dir.path()).await);
        std::fs::write(dir.path().join("albums.db"), b"no database".repeat(64)).expect("write");
        assert!(has_damaged_facts(dir.path()).await);
    }

    #[test]
    fn override_supplied_names_can_create_deezer_candidates() {
        let entry = crate::library::MetadataCacheEntry::new(
            "/music/Song.mp3".to_string(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        let scan_dirs = vec![crate::library::MusicScanDir {
            path: "/music".to_string(),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }];
        let entries = vec![entry];
        assert!(
            !override_candidates_exist(&entries, &scan_dirs, &std::collections::BTreeMap::new()),
            "a tagless track without an override stays unsearchable"
        );
        let overrides = std::collections::BTreeMap::from([(
            "/music/Song.mp3".to_string(),
            crate::library::TrackMetadataOverride {
                artist: Some("Known Artist".to_string()),
                album: Some("Known Album".to_string()),
                ..Default::default()
            },
        )]);
        assert!(
            override_candidates_exist(&entries, &scan_dirs, &overrides),
            "an override that names artist and album makes the track a candidate"
        );
        let title_only = std::collections::BTreeMap::from([(
            "/music/Song.mp3".to_string(),
            crate::library::TrackMetadataOverride { title: Some("Other Title".to_string()), ..Default::default() },
        )]);
        assert!(
            !override_candidates_exist(&entries, &scan_dirs, &title_only),
            "an override without a known artist leaves the track unsearchable"
        );
    }

    fn progress(detail: PlaylistUpdateProgressDetail, result: Option<LibraryScanResult>) -> EventMessage {
        let event = PlaylistUpdateProgressEvent::for_run_input(
            PlaylistUpdateRunId::from("run"),
            PlaylistUpdateRunOrder::from(1_u64),
            1,
            "Library rescan",
            "msg",
        )
        .with_detail(detail);
        let event = match result {
            Some(result) => event.with_library_scan_result(result),
            None => event,
        };
        EventMessage::PlaylistUpdateProgress(event)
    }

    #[tokio::test]
    async fn rebuild_skips_unreadable_catalog_entries() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            library: Some(tuliprox_core::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![tuliprox_core::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_root.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: tuliprox_core::model::LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: tuliprox_core::model::LibraryPlaylistConfig {
                    movie_category: std::sync::Arc::from(""),
                    series_category: std::sync::Arc::from(""),
                    music_category: std::sync::Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        tokio::fs::write(storage_path.join("library").join("broken.json"), "not json")
            .await
            .expect("broken catalog writes");

        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1, "one broken file must not freeze the index");
    }

    #[tokio::test]
    async fn rebuilt_index_serves_track_tags_from_one_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let state = crate::api::model::create_test_app_state(music_test_config(dir.path(), &music_root));
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let mut entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        let tag_files = || {
            std::fs::read_dir(storage_path.join("music_index"))
                .expect("index dir")
                .flatten()
                .filter(|file| file.path().extension().is_some_and(|extension| extension == "db"))
                .count()
        };

        for bpm in [120, 128] {
            let crate::library::MediaMetadata::Music(metadata) = &mut entry.metadata else { unreachable!() };
            metadata.bpm = Some(bpm);
            metadata.isrc = vec!["USRC1234567".to_string()];
            storage.store(&entry).await.expect("entry stores");
            state.rebuild_music_index().await;

            let index = state.music_index.load();
            let tags = index.track_tags(&index.tracks()[0]);
            assert_eq!(tags.bpm, Some(bpm));
            assert_eq!(tags.isrc.iter().map(AsRef::as_ref).collect::<Vec<&str>>(), ["USRC1234567"]);
            assert_eq!(tag_files(), 1, "the file of the previous index is gone");
        }
    }

    #[tokio::test]
    async fn rebuild_with_a_broken_catalog_row_does_not_stamp_overrides_missing() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = music_test_config(dir.path(), &music_root);
        let state = crate::api::model::create_test_app_state(config);
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let track_path = track_path.to_string_lossy().into_owned();
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.clone(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        let store = state.music_override_store();
        let patch =
            crate::library::TrackMetadataPatch { title: Some(Some("Edited Song".to_string())), ..Default::default() };
        store.apply(&track_path, &patch, 1000).await.expect("live override applies");
        store.apply("/music/Gone.mp3", &patch, 1000).await.expect("gone override applies");
        tokio::fs::write(storage_path.join("library").join("broken.json"), "not json")
            .await
            .expect("broken catalog writes");

        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1, "one broken file must not freeze the index");
        let live = store.get(&track_path).await.expect("live override loads").expect("live override kept");
        assert_eq!(live.missing_since_ms, None, "an unreadable catalog row must not stamp a live override");
        let gone = store.get("/music/Gone.mp3").await.expect("gone override loads").expect("gone override kept");
        assert_eq!(gone.missing_since_ms, None, "unknown catalog state must not start the missing timer");

        tokio::fs::remove_file(storage_path.join("library").join("broken.json")).await.expect("broken row removed");
        state.rebuild_music_index().await;
        let gone = store.get("/music/Gone.mp3").await.expect("gone override loads").expect("gone override kept");
        assert!(gone.missing_since_ms.is_some(), "a complete catalog stamps a genuinely missing override");
        let live = store.get(&track_path).await.expect("live override loads").expect("live override kept");
        assert_eq!(live.missing_since_ms, None);
    }

    #[tokio::test]
    async fn incomplete_rebuild_clears_the_missing_stamp_of_a_track_that_is_readable_again() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = music_test_config(dir.path(), &music_root);
        let state = crate::api::model::create_test_app_state(config);
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let track_path = track_path.to_string_lossy().into_owned();
        let store = state.music_override_store();
        let patch =
            crate::library::TrackMetadataPatch { title: Some(Some("Edited Song".to_string())), ..Default::default() };
        store.apply(&track_path, &patch, 1000).await.expect("live override applies");
        store.apply("/music/Gone.mp3", &patch, 1000).await.expect("gone override applies");

        // A complete rebuild over an empty catalog stamps both overrides.
        state.rebuild_music_index().await;
        let stamped = store.get(&track_path).await.expect("live override loads").expect("live override kept");
        assert!(stamped.missing_since_ms.is_some(), "a complete catalog stamps a missing override");

        // The track catalog row returns while another row is unreadable.
        // The incomplete rebuild clears the readable track stamp and
        // leaves the still-unknown path untouched.
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.clone(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        tokio::fs::write(storage_path.join("library").join("broken.json"), "not json")
            .await
            .expect("broken catalog writes");

        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);
        let live = store.get(&track_path).await.expect("live override loads").expect("live override kept");
        assert_eq!(live.missing_since_ms, None, "a readable track clears its stamp on every rebuild");
        let gone = store.get("/music/Gone.mp3").await.expect("gone override loads").expect("gone override kept");
        assert_eq!(gone.missing_since_ms, stamped.missing_since_ms, "an unknown path keeps its stamp untouched");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebuild_with_a_failed_stamp_reset_keeps_the_previous_index_for_retry() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = music_test_config(dir.path(), &music_root);
        let state = crate::api::model::create_test_app_state(config);
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let track_path = track_path.to_string_lossy().into_owned();
        let store = state.music_override_store();
        let patch =
            crate::library::TrackMetadataPatch { title: Some(Some("Edited Song".to_string())), ..Default::default() };
        store.apply(&track_path, &patch, 1000).await.expect("live override applies");

        // A complete rebuild over an empty catalog stamps the override.
        state.rebuild_music_index().await;
        let stamped = store.get(&track_path).await.expect("live override loads").expect("live override kept");
        let stamp = stamped.missing_since_ms.expect("complete rebuild stamps a missing override");
        let published_before = state.music_index.built_at_ms();
        // Age the stamp past the retention window: if a later retry
        // prunes from this old stamp instead of the reset obligation
        // the failed save left behind, the override is lost at once.
        let overrides_file = store.overrides_file();
        let mut overrides_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&overrides_file).expect("overrides file reads"))
                .expect("overrides file parses");
        overrides_json[&track_path]["missing_since_ms"] = serde_json::json!(1000);
        std::fs::write(&overrides_file, serde_json::to_string_pretty(&overrides_json).expect("overrides serialize"))
            .expect("aged stamp writes");

        // The track row returns while another row is unreadable, so
        // pruning is skipped and only the stamp reset can clear the
        // old stamp. The override directory stays readable but
        // rejects the save, so the reset fails.
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.clone(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        tokio::fs::write(storage_path.join("library").join("broken.json"), "not json")
            .await
            .expect("broken catalog writes");
        std::fs::set_permissions(&storage_path, std::fs::Permissions::from_mode(0o500))
            .expect("override directory locked");
        // A privileged test process bypasses directory mode bits:
        // probe whether writes are actually blocked and skip when
        // they are not, so the case asserts only what it can prove.
        let probe = storage_path.join(".write-probe");
        if std::fs::write(&probe, b"probe").is_ok() {
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(&storage_path, std::fs::Permissions::from_mode(0o700))
                .expect("override directory restored");
            return;
        }
        let locked_rebuild = state.rebuild_music_index_once(state.music_index.begin_rebuild()).await;
        std::fs::set_permissions(&storage_path, std::fs::Permissions::from_mode(0o700))
            .expect("override directory restored");

        assert!(!locked_rebuild, "a failed stamp reset must report the rebuild as failed for retry");
        assert_eq!(
            state.music_index.built_at_ms(),
            published_before,
            "a failed stamp reset must not publish over the previous index"
        );
        assert_eq!(state.music_index.track_count(), 0, "the previous empty index stays live");

        // The track disappears again before storage recovers. The
        // retry must still owe the reset: clearing the aged stamp
        // first makes the absence start a fresh retention period
        // instead of pruning the override from the old stamp.
        let library_dir = storage_path.join("library");
        for entry in std::fs::read_dir(&library_dir).expect("library dir lists") {
            let entry_path = entry.expect("library entry").path();
            if entry_path.extension().is_some_and(|ext| ext == "json")
                && entry_path.file_name().is_some_and(|name| name != "broken.json")
            {
                std::fs::remove_file(&entry_path).expect("catalog entry removed");
            }
        }
        tokio::fs::remove_file(storage_path.join("library").join("broken.json")).await.expect("broken row removed");
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 0);
        let kept = store.get(&track_path).await.expect("live override loads").expect("live override kept");
        assert_eq!(kept.title.as_deref(), Some("Edited Song"));
        let fresh_stamp = kept.missing_since_ms.expect("the new absence starts a fresh retention period");
        assert!(fresh_stamp > 1000, "the retry must not prune from the aged stamp, got {fresh_stamp}");
        let _ = stamp;
    }

    #[tokio::test]
    async fn unreadable_persisted_stamp_resets_clear_known_paths_and_keep_the_obligation() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        let config = music_test_config(dir.path(), &music_root);
        let state = crate::api::model::create_test_app_state(config);
        let storage_path = dir.path().join("storage");
        let store =
            crate::library::MusicOverrideStore::new(storage_path.clone(), Arc::new(tokio::sync::Mutex::new(())));
        let patch =
            crate::library::TrackMetadataPatch { title: Some(Some("Edited".to_string())), ..Default::default() };
        for path in ["/music/live.mp3", "/music/owed.mp3", "/music/other.mp3"] {
            store.apply(path, &patch, 0).await.expect("override applies");
        }
        let empty: std::collections::HashSet<String> = std::collections::HashSet::new();
        assert_eq!(store.prune_orphans(&empty, 1000).await.expect("prune stamps all"), 0);
        // A torn persisted set stands in for an unreadable file. The
        // in-memory set still holds the owed path.
        let pending_file = storage_path.join(crate::library::PENDING_STAMP_RESETS_FILE);
        tokio::fs::create_dir_all(&storage_path).await.expect("storage dir creates");
        tokio::fs::write(&pending_file, b"[\"/music/owed.mp3\"").await.expect("torn pending file writes");
        {
            let mut pending =
                state.music_pending_stamp_resets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.entry(storage_path.clone()).or_default().insert("/music/owed.mp3".to_string());
        }
        let live_paths: std::collections::HashSet<String> = ["/music/live.mp3".to_string()].into_iter().collect();

        let cleared = state.reset_live_override_stamps(&storage_path, &live_paths).await;

        assert_eq!(
            cleared,
            StampReset::ClearedPruneBlocked,
            "an unreadable persisted set clears the known paths and blocks pruning"
        );
        let live = store.get("/music/live.mp3").await.expect("live override loads").expect("live override kept");
        assert_eq!(live.missing_since_ms, None, "a live path clears its stamp");
        let owed = store.get("/music/owed.mp3").await.expect("owed override loads").expect("owed override kept");
        assert_eq!(owed.missing_since_ms, None, "an in-memory owed path clears its stamp");
        let other = store.get("/music/other.mp3").await.expect("other override loads").expect("other override kept");
        assert_eq!(other.missing_since_ms, Some(1000), "an unknown path keeps its stamp");
        assert_eq!(
            tokio::fs::read(&pending_file).await.expect("pending file stays"),
            b"[\"/music/owed.mp3\"",
            "the unreadable persisted set stays for a later read"
        );
        let pending = state.music_pending_stamp_resets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let owed_expected: std::collections::HashSet<String> = ["/music/owed.mp3".to_string()].into_iter().collect();
        assert_eq!(
            pending.get(&storage_path).cloned().unwrap_or_default(),
            owed_expected,
            "the in-memory obligation stays for the retry"
        );
    }

    #[tokio::test]
    async fn rebuild_publishes_with_an_unreadable_stamp_reset_file_and_skips_pruning() {
        let (dir, state) = state_with_one_stored_track(None).await;
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let track_path = dir.path().join("music").join("Artist").join("Album").join("01 - Song.mp3");
        let track_path = track_path.to_string_lossy().into_owned();
        let gone_path = dir.path().join("music").join("Gone.mp3");
        let gone_path = gone_path.to_string_lossy().into_owned();
        let store = state.music_override_store();
        let patch =
            crate::library::TrackMetadataPatch { title: Some(Some("Edited Song".to_string())), ..Default::default() };
        store.apply(&track_path, &patch, 1000).await.expect("live override applies");
        store.apply(&gone_path, &patch, 1000).await.expect("gone override applies");
        let empty: std::collections::HashSet<String> = std::collections::HashSet::new();
        assert_eq!(store.prune_orphans(&empty, 1000).await.expect("prune stamps all"), 0);

        // A torn stamp-reset file stands in for an unreadable one.
        // The aged gone stamp would prune if this rebuild pruned.
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        tokio::fs::create_dir_all(&storage_path).await.expect("storage dir creates");
        tokio::fs::write(storage_path.join(crate::library::PENDING_STAMP_RESETS_FILE), b"[\"/music/Gone.mp3\"")
            .await
            .expect("torn pending file writes");

        let completed = state.rebuild_music_index_once(state.music_index.begin_rebuild()).await;

        assert!(completed, "an unreadable stamp-reset file must not abort the rebuild");
        assert_eq!(state.music_index.track_count(), 1, "the rebuild publishes the stored track");
        let gone = store.get(&gone_path).await.expect("gone override loads").expect("gone override kept");
        assert_eq!(gone.missing_since_ms, Some(1000), "a blocked rebuild does not prune the aged override");
    }

    #[tokio::test]
    async fn rebuild_with_an_unreadable_override_store_keeps_the_previous_index() {
        let (dir, state) = state_with_one_stored_track(None).await;
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let track_path = dir.path().join("music").join("Artist").join("Album").join("01 - Song.mp3");
        let track_path = track_path.to_string_lossy().into_owned();
        let store = state.music_override_store();
        let patch =
            crate::library::TrackMetadataPatch { title: Some(Some("Edited Song".to_string())), ..Default::default() };
        store.apply(&track_path, &patch, 1000).await.expect("override applies");
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.load().tracks()[0].title.as_ref(), "Edited Song");
        let published_before = state.music_index.built_at_ms();

        tokio::fs::write(store.overrides_file(), "not json").await.expect("corrupt override store writes");
        state.rebuild_music_index().await;
        assert_eq!(
            state.music_index.built_at_ms(),
            published_before,
            "an unreadable override store must not publish a rebuild without overrides"
        );
        assert_eq!(state.music_index.load().tracks()[0].title.as_ref(), "Edited Song");
    }

    #[tokio::test]
    async fn rebuild_ignores_cached_folder_decisions_while_deezer_is_disabled() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("DarioMoreno").join("Ah_Canim_Sevgilim.mp3");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Ah Canim Sevgilim".to_string(),
                artist: "Unknown Artist".to_string(),
                album: "DarioMoreno".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        let deezer_dir = storage_path.join("deezer");
        tokio::fs::create_dir_all(&deezer_dir).await.expect("deezer dir creates");
        let decision = crate::library::FolderDecision {
            role: crate::library::FolderRole::Artist,
            artist: Some("Resolved Artist".to_string()),
            track_albums: std::collections::BTreeMap::new(),
            fingerprint: "fp".to_string(),
            updated_at: 1,
        };
        let cache = crate::library::DeezerCache {
            entries: std::collections::BTreeMap::new(),
            folders: std::collections::BTreeMap::from([(
                crate::library::folder_cache_key(&music_root, std::path::Path::new("DarioMoreno")),
                decision,
            )]),
        };
        cache.save(&deezer_dir).await.expect("deezer cache stores");

        let primary_artist = |state: &Arc<crate::api::model::AppState>| {
            let index = state.music_index.load();
            let track = &index.tracks()[0];
            index.artists()[track.artist_ids[0]].name.to_string()
        };

        let enabled = crate::api::model::create_test_app_state(music_test_config(dir.path(), &music_root));
        enabled.app_config.sources.store(Arc::new(music_target_sources(true)));
        enabled.rebuild_music_index().await;
        assert_eq!(primary_artist(&enabled), "Resolved Artist");

        let mut disabled_config = music_test_config(dir.path(), &music_root);
        if let Some(update) = disabled_config.metadata_update.as_mut() {
            update.deezer.enabled = false;
        }
        let disabled = crate::api::model::create_test_app_state(disabled_config);
        disabled.app_config.sources.store(Arc::new(music_target_sources(true)));
        disabled.rebuild_music_index().await;
        assert_eq!(primary_artist(&disabled), "Unknown Artist");
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn failed_rebuild_retries_after_the_storage_recovers() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, state) = state_with_one_stored_track(None).await;
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);
        let published_before = state.music_index.built_at_ms();

        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let library_dir = storage_path.join("library");
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o000)).expect("block listing");
        if std::fs::read_dir(&library_dir).is_ok() {
            std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).expect("restore listing");
            return;
        }
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.built_at_ms(), published_before, "the failed rebuild publishes nothing");
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).expect("restore listing");

        tokio::time::advance(std::time::Duration::from_secs(6)).await;
        // Paused sleeps cost no real time, so bound the wait by
        // the wall clock: the retry rebuild runs on the blocking
        // pool and needs real time to finish under parallel load.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if state.music_index.built_at_ms() > published_before {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            tokio::task::yield_now().await;
        }
        assert!(state.music_index.built_at_ms() > published_before, "the scheduled retry publishes after recovery");
        assert_eq!(state.music_index.track_count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebuild_keeps_the_previous_index_when_the_catalog_directory_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            library: Some(tuliprox_core::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![tuliprox_core::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_root.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: tuliprox_core::model::LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: tuliprox_core::model::LibraryPlaylistConfig {
                    movie_category: std::sync::Arc::from(""),
                    series_category: std::sync::Arc::from(""),
                    music_category: std::sync::Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");

        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);

        let library_dir = storage_path.join("library");
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o000)).expect("block listing");
        if std::fs::read_dir(&library_dir).is_ok() {
            // Listing still works (for example as root): nothing to prove.
            std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).expect("restore listing");
            return;
        }
        state.rebuild_music_index().await;
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).expect("restore listing");
        assert_eq!(state.music_index.track_count(), 1, "a failed listing keeps the previous index");
    }

    fn music_target_sources(with_subsonic_output: bool) -> tuliprox_core::model::SourcesConfig {
        use std::sync::Arc;
        let mut output =
            vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
        if !with_subsonic_output {
            output = vec![tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::default())];
        }
        tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(tuliprox_core::model::ConfigInput {
                name: Arc::from("musicin"),
                input_type: shared::model::InputType::MusicLibrary,
                ..tuliprox_core::model::ConfigInput::default()
            })],
            sources: vec![tuliprox_core::model::ConfigSource {
                inputs: vec![Arc::from("musicin")],
                targets: vec![Arc::new(tuliprox_core::model::ConfigTarget {
                    managed_channels: Vec::new(),
                    curation: None,
                    id: 1,
                    enabled: true,
                    name: "music".to_string(),
                    options: None,
                    sort: None,
                    filter: tuliprox_core::model::StagedFilter::default(),
                    output,
                    rename: None,
                    mapping_ids: None,
                    mapping: Arc::default(),
                    favourites: None,
                    processing_order: shared::model::ProcessingOrder::default(),
                    execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
                    watch: None,
                    use_memory_cache: false,
                })],
            }],
            ..tuliprox_core::model::SourcesConfig::default()
        }
    }

    async fn state_with_one_stored_track(
        subsonic: Option<tuliprox_core::model::SubsonicConfig>,
    ) -> (tempfile::TempDir, std::sync::Arc<crate::api::model::AppState>) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic,
            library: Some(tuliprox_core::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![tuliprox_core::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_root.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: tuliprox_core::model::LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: tuliprox_core::model::LibraryPlaylistConfig {
                    movie_category: std::sync::Arc::from(""),
                    series_category: std::sync::Arc::from(""),
                    music_category: std::sync::Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path);
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        (dir, state)
    }

    #[tokio::test]
    async fn rebuild_builds_the_index_without_a_subsonic_block_when_a_target_has_music() {
        let (_dir, state) = state_with_one_stored_track(None).await;
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);
    }

    #[tokio::test]
    async fn rebuild_stays_empty_without_a_music_target() {
        let (_dir, state) = state_with_one_stored_track(None).await;
        state.app_config.sources.store(Arc::new(music_target_sources(false)));
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 0);
    }

    #[tokio::test]
    async fn rebuild_builds_the_index_with_a_disabled_subsonic_block() {
        let (_dir, state) = state_with_one_stored_track(Some(tuliprox_core::model::SubsonicConfig::default())).await;
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);
    }

    #[tokio::test]
    async fn rebuild_follows_the_music_target_after_a_sources_change() {
        let (_dir, state) = state_with_one_stored_track(None).await;
        state.app_config.sources.store(Arc::new(music_target_sources(true)));
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);
        state.app_config.sources.store(Arc::new(music_target_sources(false)));
        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 0);
    }

    #[tokio::test]
    async fn lagged_listener_reset_drops_scanning_without_system_job() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        assert!(!state.music_index.is_scanning());
        state.music_index.listener_scan_started();
        assert!(state.music_index.is_scanning());
        state.music_index.reset_listener_scans();
        assert!(!state.music_index.is_scanning());
        state.music_index.listener_scan_started();
        state.music_index.scan_started();
        state.music_index.reset_listener_scans();
        assert!(state.music_index.is_scanning());
        state.music_index.scan_finished();
        assert!(!state.music_index.is_scanning());
    }

    #[test]
    fn library_rescan_details_map_to_actions() {
        use PlaylistUpdateProgressDetail as Detail;
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanStarted, None)),
            LibraryRescanAction::Started(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryScanResult, Some(scan_result(0)))),
            LibraryRescanAction::Succeeded(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryScanResult, Some(scan_result(2)))),
            LibraryRescanAction::Succeeded(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanFailed, None)),
            LibraryRescanAction::Failed(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanCompleted, None)),
            LibraryRescanAction::Ignore
        ));
        assert!(matches!(library_rescan_action(&EventMessage::RecordingChanged), LibraryRescanAction::Ignore));
    }

    fn music_test_config(storage_dir: &std::path::Path, music_root: &std::path::Path) -> tuliprox_core::model::Config {
        tuliprox_core::model::Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            backup_dir: Some(storage_dir.join("backup").to_string_lossy().into_owned()),
            metadata_update: Some(tuliprox_core::model::MetadataUpdateConfig {
                deezer: tuliprox_core::model::DeezerConfig { enabled: true, ..Default::default() },
                ..Default::default()
            }),
            library: Some(tuliprox_core::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![tuliprox_core::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_root.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: tuliprox_core::model::LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: tuliprox_core::model::LibraryPlaylistConfig {
                    movie_category: std::sync::Arc::from(""),
                    series_category: std::sync::Arc::from(""),
                    music_category: std::sync::Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..tuliprox_core::model::Config::default()
        }
    }

    #[tokio::test]
    async fn deezer_job_prunes_stale_state_and_orphan_images_when_no_clusters_or_candidates_exist() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        let album_dir = music_root.join("Artist").join("Album");
        tokio::fs::create_dir_all(&album_dir).await.expect("album dir creates");
        let cover_path = album_dir.join("cover.jpg");
        tokio::fs::write(&cover_path, b"cover").await.expect("cover writes");
        let track_path = album_dir.join("01 - Song.mp3");

        let state = crate::api::model::create_test_app_state(music_test_config(dir.path(), &music_root));
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path);
        storage.initialize().await.expect("storage initializes");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album_artist: Some("Artist".to_string()),
                album: "Album".to_string(),
                cover_path: Some(cover_path.to_string_lossy().into_owned()),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("entry stores");

        let deezer_dir = storage.deezer_dir();
        tokio::fs::create_dir_all(&deezer_dir).await.expect("deezer dir creates");
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(0));
        let stale_folder = format!("folder:{}", "a".repeat(16));
        let expired_miss_key = "album:gone\u{0}expired".to_string();
        let stale_hit_key = "album:deleted\u{0}album".to_string();
        let seeded = crate::library::DeezerCache {
            entries: std::collections::BTreeMap::from([
                (
                    expired_miss_key.clone(),
                    crate::library::DeezerCacheEntry { file: None, updated_at: now_secs - 31 * 86_400 },
                ),
                (
                    stale_hit_key.clone(),
                    crate::library::DeezerCacheEntry { file: Some("stale.jpg".to_string()), updated_at: now_secs },
                ),
            ]),
            folders: std::collections::BTreeMap::from([(
                stale_folder.clone(),
                crate::library::FolderDecision {
                    role: crate::library::FolderRole::Artist,
                    artist: Some("Deleted".to_string()),
                    track_albums: std::collections::BTreeMap::new(),
                    fingerprint: "fp".to_string(),
                    updated_at: now_secs,
                },
            )]),
        };
        seeded.save(&deezer_dir).await.expect("seed deezer cache");
        tokio::fs::write(deezer_dir.join("stale.jpg"), b"stale").await.expect("seed stale img");
        tokio::fs::write(deezer_dir.join("orphan.jpg"), b"orphan").await.expect("seed orphan img");

        state.run_deezer_artwork_job().await;

        let reloaded = crate::library::DeezerCache::load(&deezer_dir).await;
        assert!(!reloaded.folders.contains_key(&stale_folder), "absent folder must be pruned");
        assert!(!reloaded.entries.contains_key(&expired_miss_key), "expired miss must be pruned");
        assert!(!reloaded.entries.contains_key(&stale_hit_key), "stale hit must be pruned");
        assert!(!deezer_dir.join("stale.jpg").exists(), "stale image must be removed");
        assert!(!deezer_dir.join("orphan.jpg").exists(), "orphan image must be removed");
    }

    #[tokio::test]
    async fn override_stores_from_one_state_share_the_mutation_lock() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().join("storage").to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let first = state.music_override_store();
        let second = state.music_override_store();
        let title_patch = tuliprox_library::library::TrackMetadataPatch {
            title: Some(Some("First Title".to_string())),
            ..Default::default()
        };
        let genre_patch = tuliprox_library::library::TrackMetadataPatch {
            genres: Some(Some(vec!["Jazz".to_string()])),
            ..Default::default()
        };
        let (one, two) = tokio::join!(
            first.apply("/music/one.mp3", &title_patch, 1000),
            second.apply("/music/two.mp3", &genre_patch, 2000)
        );
        one.expect("first apply");
        two.expect("second apply");
        let loaded = first.load().await.expect("load overrides");
        assert_eq!(loaded.len(), 2, "concurrent updates from two handles lose no update");
        assert_eq!(loaded["/music/one.mp3"].title.as_deref(), Some("First Title"));
        assert_eq!(loaded["/music/two.mp3"].genres, Some(vec!["Jazz".to_string()]));
    }

    #[test]
    fn deezer_rebuild_trigger_requires_a_persisted_change() {
        use super::deezer_outcome_needs_rebuild;
        use tuliprox_library::library::{DeezerRunSummary, FolderRunSummary, ResolutionRunOutcome};

        let downloaded = ResolutionRunOutcome {
            artwork: DeezerRunSummary { downloads: 1, cache_persisted: true, ..Default::default() },
            folders: FolderRunSummary::default(),
            cache_persisted: true,
        };
        assert!(deezer_outcome_needs_rebuild(&downloaded), "a persisted download rebuilds");

        let unpersisted = ResolutionRunOutcome {
            artwork: DeezerRunSummary { downloads: 1, cache_persisted: false, ..Default::default() },
            folders: FolderRunSummary::default(),
            cache_persisted: false,
        };
        assert!(!deezer_outcome_needs_rebuild(&unpersisted), "an unsaved download must not rebuild");

        let folder_changed = ResolutionRunOutcome {
            artwork: DeezerRunSummary::default(),
            folders: FolderRunSummary {
                changed: true,
                cache_persisted: true,
                persisted_changed: true,
                ..Default::default()
            },
            cache_persisted: true,
        };
        assert!(deezer_outcome_needs_rebuild(&folder_changed), "a persisted folder change rebuilds");

        assert!(!deezer_outcome_needs_rebuild(&ResolutionRunOutcome::default()), "an unchanged outcome never rebuilds");
    }
}
