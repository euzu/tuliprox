use super::{
    classification::{
        classification_fingerprint, combined_fingerprint, entry_under_any_root, fingerprint_key, fingerprint_video_key,
        group_file_paths, group_kind, mark_entry_roots_incomplete, mark_failed_group_roots,
        ordinary_directories_by_path, path_reaches_any_root, video_classification_fingerprint, MediaKind, RootReach,
    },
    music::{orphan_thumbnail_sweep_needed, MusicScanState},
    ownership::{shared_series_owner_uuids, PathOwnerIndex, ScanUuidClaims},
    LibraryProcessError, LibraryProcessor, ProcessAction,
};
use crate::library::{
    metadata::{EpisodeMetadata, MediaMetadata, MetadataCacheEntry},
    scanner::ScannedMediaFile,
    MediaGroup, MediaGrouper,
};
use log::{debug, error, info, warn};
use shared::model::{LibraryContentType, LibraryScanResult};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};
use tuliprox_core::utils::ffmpeg::FfmpegExecutor;

fn group_scanned_files(scanned_files: Vec<ScannedMediaFile>, series_reverse_order: Option<bool>) -> Vec<MediaGroup> {
    let mut media_groups = MediaGrouper::group(scanned_files);
    if let Some(reverse) = series_reverse_order {
        media_groups.sort_by(|left, right| match (left, right) {
            (MediaGroup::Series { show_key: a, .. }, MediaGroup::Series { show_key: b, .. }) => {
                let ord = a.to_string().cmp(&b.to_string());
                if reverse {
                    ord.reverse()
                } else {
                    ord
                }
            }
            _ => std::cmp::Ordering::Equal,
        });
    }
    media_groups
}

struct ScanFingerprintPlan {
    fingerprint_groups: Vec<(String, Vec<usize>)>,
    current_by_index: Vec<String>,
    current_video_by_index: Vec<String>,
    applied_by_index: Vec<Option<String>>,
    applied_video_by_index: Vec<Option<String>>,
    reclassify_paths: Vec<RootReach>,
}

struct OrphanPruneContext<'a> {
    force_rescan: bool,
    frozen_roots: &'a [RootReach],
    uuid_claims: &'a ScanUuidClaims,
    processed_paths: &'a HashSet<String>,
    scanned_paths: &'a HashSet<&'a str>,
}

impl LibraryProcessor {
    pub async fn scan(&self, force_rescan: bool) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(force_rescan, super::super::scanner::ScanCompleteness::BestEffort, None).await
    }

    /// Uses the same scanner and writer, but refuses incomplete discovery before a target rebuild.
    pub async fn scan_for_target_rebuild(&self) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(false, super::super::scanner::ScanCompleteness::Complete, None).await
    }

    #[cfg(test)]
    pub(super) async fn scan_with_series_order(
        &self,
        reverse_series: bool,
    ) -> Result<LibraryScanResult, std::io::Error> {
        self.scan_with_completeness(false, super::super::scanner::ScanCompleteness::BestEffort, Some(reverse_series))
            .await
    }

    async fn scan_with_completeness(
        &self,
        force_rescan: bool,
        completeness: super::super::scanner::ScanCompleteness,
        series_reverse_order: Option<bool>,
    ) -> Result<LibraryScanResult, std::io::Error> {
        info!("Starting Library scan (force_rescan: {force_rescan})");

        // Initialize storage
        self.storage.initialize().await?;

        // Load existing metadata cache
        let existing_entries = match completeness {
            super::super::scanner::ScanCompleteness::Complete => self.storage.load_all_complete().await?,
            super::super::scanner::ScanCompleteness::BestEffort => self.storage.load_all().await?,
        };
        let stored_fingerprints = self.storage.load_scan_fingerprints().await;

        // Scan for media files
        let outcome = self.scanner.scan_all_with_completeness(completeness).await?;
        let scanned_files_count = outcome.files.len();
        info!("Scanned {scanned_files_count} media files");
        let media_groups = group_scanned_files(outcome.files, series_reverse_order);
        info!("Scanned {} file groups", media_groups.len());

        let mut result = LibraryScanResult {
            files_scanned: scanned_files_count,
            groups_scanned: media_groups.len(),
            files_added: 0,
            files_updated: 0,
            files_removed: 0,
            errors: 0,
            files_skipped: outcome.files_skipped,
        };

        let (failed_root_indexes, frozen_roots) = self.collect_frozen_roots(&outcome.failed_paths);
        result.errors += failed_root_indexes.len();

        let fingerprint_plan = self.build_scan_fingerprint_plan(&stored_fingerprints, &failed_root_indexes);
        let mut incomplete_roots: HashSet<usize> = HashSet::new();
        let mut existing_map: HashMap<String, Vec<MetadataCacheEntry>> = HashMap::new();
        for entry in &existing_entries {
            existing_map.entry(entry.file_path.clone()).or_default().push(entry.clone());
        }
        let path_owners = PathOwnerIndex::build(&existing_entries);

        let (ffprobe_enabled, ffmpeg_available, mut music_state) = self.prepare_media_tool_state(&media_groups).await;

        // The series component pre-pass runs before any series
        // write, so a protected component defers in every group
        // order instead of depending on which group writes first.
        let mut uuid_claims = ScanUuidClaims {
            deferred: self.deferred_series_component_owners(&media_groups, &path_owners, &frozen_roots, force_rescan),
            ..Default::default()
        };
        let mut processed_paths: HashSet<String> = HashSet::new();
        self.process_scanned_groups(
            &media_groups,
            &existing_entries,
            &existing_map,
            force_rescan,
            ffprobe_enabled,
            ffmpeg_available,
            &mut music_state,
            &frozen_roots,
            &mut uuid_claims,
            &path_owners,
            &fingerprint_plan.reclassify_paths,
            &mut processed_paths,
            &mut incomplete_roots,
            &mut result,
        )
        .await;

        self.prune_orphaned_entries(
            &media_groups,
            &existing_entries,
            force_rescan,
            &frozen_roots,
            &uuid_claims,
            &processed_paths,
            &mut incomplete_roots,
            &mut result,
        )
        .await;

        if orphan_thumbnail_sweep_needed(ffmpeg_available, music_state.cover_extracted) {
            self.storage.cleanup_orphaned_thumbnails().await;
        }

        self.persist_scan_fingerprints(
            &fingerprint_plan,
            &stored_fingerprints,
            &existing_entries,
            &incomplete_roots,
            &failed_root_indexes,
            &mut result,
        )
        .await;

        info!("Library scan completed: {result:?}");
        Ok(result)
    }

    fn collect_frozen_roots(&self, failed_paths: &[(usize, std::path::PathBuf)]) -> (HashSet<usize>, Vec<RootReach>) {
        // A root with any failed listing below it is frozen for this
        // scan: no removals, merges, rekeys or series rewrites below
        // it. The failure counts as a scan error and is logged once
        // per failed path below. Only a failure of an ordinary root
        // freezes ordinary rows: a failed Recording root reports an
        // error but leaves an ordinary root on a shared path unfrozen.
        let failed_root_indexes: HashSet<usize> = failed_paths.iter().map(|(index, _)| *index).collect();
        let frozen_roots: Vec<RootReach> = self
            .config
            .scan_directories
            .iter()
            .enumerate()
            .filter(|(index, directory)| {
                directory.content_type != LibraryContentType::Recording && failed_root_indexes.contains(index)
            })
            .map(|(_, directory)| RootReach::from_directory(directory))
            .collect();
        let mut seen_failed: HashSet<&Path> = HashSet::new();
        for (_, failed) in failed_paths {
            if seen_failed.insert(failed.as_path()) {
                warn!("Library discovery failed for {}; catalog entries below it are kept", failed.display());
            }
        }
        (failed_root_indexes, frozen_roots)
    }

    fn build_scan_fingerprint_plan(
        &self,
        stored_fingerprints: &HashMap<String, String>,
        failed_root_indexes: &HashSet<usize>,
    ) -> ScanFingerprintPlan {
        // Classification fingerprints track completion per named
        // directory. A changed fingerprint marks that directory for
        // reclassification in this scan: files it reaches for its
        // media kinds skip the unchanged shortcut and go through
        // normal classification and processing, so their rows are
        // re-derived under the current lists. No row drops up front.
        // A stale row of the old kind leaves through the reconcile
        // step or the orphan cleanup, only after its replacement row
        // was written; a row whose re-derivation fails stays. A
        // directory with a failed listing is not reclassified in
        // this scan and keeps its applied fingerprint, so the
        // reclassification happens on the next clean scan. A disabled
        // directory reclassifies nothing and keeps its pending
        // fingerprint, so re-enabling it still runs the work while
        // its enabled siblings stay incremental. A directory without
        // a stored fingerprint (first scan of an existing catalog)
        // only stores it, without a reclassification. Recording
        // roots stay out: they feed the DVR projection, not the
        // ordinary catalog, so their consumption never completes or
        // blocks an ordinary root that shares their path.
        let fingerprint_groups = ordinary_directories_by_path(&self.config);
        let directories = &self.config.scan_directories;
        let current_by_index: Vec<String> =
            directories.iter().map(|directory| classification_fingerprint(&self.config, directory)).collect();
        let current_video_by_index: Vec<String> =
            directories.iter().map(|directory| video_classification_fingerprint(&self.config, directory)).collect();
        // Applied fingerprint per directory index. A path that held
        // one directory stores its fingerprint under the path key; a
        // shared path stores one key per directory name. A legacy
        // combined value that still matches the current directories
        // decomposes into their current fingerprints; any other
        // legacy value stays as a pending marker that no current
        // fingerprint equals.
        let mut applied_by_index: Vec<Option<String>> = vec![None; directories.len()];
        for (path, indexes) in &fingerprint_groups {
            let legacy = stored_fingerprints.get(path);
            let combined_current = combined_fingerprint(
                &indexes.iter().map(|index| current_by_index[*index].clone()).collect::<Vec<String>>(),
            );
            for index in indexes {
                let directory = &directories[*index];
                let per_directory = stored_fingerprints.get(&fingerprint_key(path, &directory.name)).cloned();
                applied_by_index[*index] = match (per_directory, legacy) {
                    (Some(applied), _) => Some(applied),
                    (None, Some(stored)) if *stored == combined_current => Some(current_by_index[*index].clone()),
                    (None, Some(stored)) => Some(stored.clone()),
                    (None, None) => None,
                };
            }
        }
        // Only kinds this scan actually consumes below a directory
        // reclassify through it: a pending sibling that no enabled
        // input selects keeps its fingerprint for a later scan, but
        // must not send the completed sibling's files through
        // metadata resolution again on every scan.
        // Applied video fingerprints live under their own keys. A
        // directory without one (first scan after they were introduced)
        // stores it without a video reclassification.
        let mut applied_video_by_index: Vec<Option<String>> = vec![None; directories.len()];
        for (path, indexes) in &fingerprint_groups {
            for index in indexes {
                let directory = &directories[*index];
                applied_video_by_index[*index] =
                    stored_fingerprints.get(&fingerprint_video_key(path, &directory.name)).cloned();
            }
        }
        let reclassify_paths: Vec<RootReach> = directories
            .iter()
            .enumerate()
            .filter(|(index, directory)| {
                directory.enabled
                    && !failed_root_indexes.contains(index)
                    && (applied_by_index[*index].as_ref().is_some_and(|applied| applied != &current_by_index[*index])
                        || applied_video_by_index[*index]
                            .as_ref()
                            .is_some_and(|applied| applied != &current_video_by_index[*index]))
            })
            .filter_map(|(index, directory)| {
                let base = RootReach::from_directory(directory);
                let consumption = self.scanner.consumption_for(index);
                let music_changed =
                    applied_by_index[index].as_ref().is_some_and(|applied| applied != &current_by_index[index]);
                let video_changed = match &applied_video_by_index[index] {
                    Some(applied) => applied != &current_video_by_index[index],
                    None => music_changed,
                };
                let reach = RootReach {
                    path: base.path,
                    recursive: base.recursive,
                    video: base.video && consumption.video && video_changed,
                    music: base.music && consumption.music && music_changed,
                };
                (reach.video || reach.music).then_some(reach)
            })
            .collect();
        for root in &reclassify_paths {
            info!("Classification changed below {}; reclassifying its entries in this scan", root.path.display());
        }
        ScanFingerprintPlan {
            fingerprint_groups,
            current_by_index,
            current_video_by_index,
            applied_by_index,
            applied_video_by_index,
            reclassify_paths,
        }
    }

    async fn prepare_media_tool_state(&self, media_groups: &[MediaGroup]) -> (bool, bool, MusicScanState) {
        // Check global ffprobe config
        let ffprobe_enabled = self.is_local_ffprobe_enabled().await;

        let ffmpeg_available = self.thumbnail_extractor.is_some()
            && if let Some(probes) = &self.tool_probes {
                (probes.ffmpeg_available)().await
            } else {
                FfmpegExecutor::new().check_ffmpeg_availability().await
            };

        if self.thumbnail_extractor.is_some() && !ffmpeg_available {
            warn!("Thumbnail extraction disabled because ffmpeg is unavailable");
        }

        // Music tags come from ffprobe even when the metadata-update
        // probe gate is off, as long as the binary is present. The
        // availability check runs once and only for scans with tracks.
        let has_tracks = media_groups.iter().any(|group| matches!(group, MediaGroup::Track { .. }));
        let music_can_probe =
            ffprobe_enabled || (has_tracks && FfmpegExecutor::new().check_ffprobe_availability().await);
        let music_state = MusicScanState {
            can_probe: music_can_probe,
            cover_hashes: HashMap::new(),
            cover_attempts: HashMap::new(),
            folder_covers: HashMap::new(),
            folder_listings: HashMap::new(),
            ffmpeg_available: None,
            cover_extracted: false,
        };
        (ffprobe_enabled, ffmpeg_available, music_state)
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_scanned_groups(
        &self,
        media_groups: &[MediaGroup],
        existing_entries: &[MetadataCacheEntry],
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        ffprobe_enabled: bool,
        ffmpeg_available: bool,
        music_state: &mut MusicScanState,
        frozen_roots: &[RootReach],
        uuid_claims: &mut ScanUuidClaims,
        path_owners: &PathOwnerIndex<'_>,
        reclassify_paths: &[RootReach],
        processed_paths: &mut HashSet<String>,
        incomplete_roots: &mut HashSet<usize>,
        result: &mut LibraryScanResult,
    ) {
        // Process each scanned file. A group that writes or confirms
        // its row marks its file paths as processed: the orphan
        // cleanup may then drop a stale series row whose episodes
        // all became tracks. A group that fails, or that returns
        // unchanged without confirming any row (a series below a
        // frozen root), leaves its roots incomplete, so they keep
        // their stored fingerprint for the next scan.
        let shared_series_owners = shared_series_owner_uuids(media_groups, path_owners);
        // Series discoveries only: an episode now discovered as a
        // track or movie is absent from every series group, so a
        // deferred row that keeps it reads incomplete. Episodes of
        // every series group belong to the set, so an episode that
        // only moved to another series group stays exempt.
        let series_discovery_paths: HashSet<String> = media_groups
            .iter()
            .filter(|group| matches!(group, MediaGroup::Series { .. }))
            .flat_map(|group| group_file_paths(group))
            .map(std::borrow::ToOwned::to_owned)
            .collect();
        for group in media_groups {
            let paths = group_file_paths(group);
            let confirmed_before = uuid_claims.confirmed.len();
            match self
                .process_group(
                    group,
                    existing_map,
                    force_rescan,
                    ffprobe_enabled,
                    ffmpeg_available,
                    music_state,
                    frozen_roots,
                    uuid_claims,
                    path_owners,
                    &shared_series_owners,
                    reclassify_paths,
                    &series_discovery_paths,
                )
                .await
            {
                Ok(action) => {
                    match action {
                        ProcessAction::Added => result.files_added += 1,
                        ProcessAction::Updated => result.files_updated += 1,
                        ProcessAction::Unchanged => {}
                    }
                    if action != ProcessAction::Unchanged || uuid_claims.confirmed.len() > confirmed_before {
                        processed_paths.extend(paths.iter().map(|path| (*path).to_string()));
                    } else {
                        mark_failed_group_roots(
                            incomplete_roots,
                            &self.config.scan_directories,
                            &paths,
                            group_kind(group),
                            path_owners,
                        );
                    }
                }
                Err(e) => {
                    error!("Error processing {group}: {e}");
                    result.errors += 1;
                    mark_failed_group_roots(
                        incomplete_roots,
                        &self.config.scan_directories,
                        &paths,
                        group_kind(group),
                        path_owners,
                    );
                }
            }
            for failed_uuid in uuid_claims.superseded_delete_failures.drain(..) {
                result.errors += 1;
                if let Some(entry) = existing_entries.iter().find(|entry| entry.uuid == failed_uuid) {
                    // The old row stays unresolved; the replacement
                    // row itself was already written or confirmed.
                    let music = group_kind(group) == MediaKind::Music;
                    mark_entry_roots_incomplete(incomplete_roots, &self.config.scan_directories, entry, Some(music));
                }
            }
            result.errors += std::mem::take(&mut uuid_claims.deferred_incomplete_groups);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn prune_orphaned_entries(
        &self,
        media_groups: &[MediaGroup],
        existing_entries: &[MetadataCacheEntry],
        force_rescan: bool,
        frozen_roots: &[RootReach],
        uuid_claims: &ScanUuidClaims,
        processed_paths: &HashSet<String>,
        incomplete_roots: &mut HashSet<usize>,
        result: &mut LibraryScanResult,
    ) {
        // Cleanup orphaned entries (files that no longer exist).
        // Entries of frozen roots stay as stored; the next clean scan
        // applies their removals. Files a successful listing shows
        // as absent still prune.
        let scanned_paths: HashSet<_> = media_groups
            .iter()
            .flat_map(|group| match group {
                MediaGroup::Movie { file, .. } | MediaGroup::Track { file, .. } => vec![file.file_path.as_str()],
                MediaGroup::Series { episodes, .. } => episodes.iter().map(|ep| ep.file.file_path.as_str()).collect(),
            })
            .collect();
        let ctx = OrphanPruneContext {
            force_rescan,
            frozen_roots,
            uuid_claims,
            processed_paths,
            scanned_paths: &scanned_paths,
        };

        for entry in existing_entries {
            if self.should_prune_orphaned_entry(entry, &ctx) {
                debug!("Removing orphaned entry for: {}", entry.file_path);
                if let Err(e) = self.storage.delete_by_uuid(&entry.uuid).await {
                    error!("Failed to delete orphaned entry: {e}");
                    // The failed row itself waits at its paths.
                    mark_entry_roots_incomplete(incomplete_roots, &self.config.scan_directories, entry, None);
                    // Counted in every mode: the standalone scan
                    // task runs best-effort and must see the failure.
                    result.errors += 1;
                } else {
                    result.files_removed += 1;
                }
            }
        }
    }

    fn should_prune_orphaned_entry(&self, entry: &MetadataCacheEntry, ctx: &OrphanPruneContext<'_>) -> bool {
        // Rows written or confirmed unchanged in this scan stay,
        // as do rows a deferred series merge kept, rows a reconcile
        // already deleted, and every row of a frozen root.
        if ctx.uuid_claims.confirmed.contains(&entry.uuid)
            || ctx.uuid_claims.deferred.contains(&entry.uuid)
            || ctx.uuid_claims.deleted.contains(&entry.uuid)
        {
            return false;
        }
        if entry_under_any_root(entry, ctx.frozen_roots) {
            return false;
        }
        // A series row whose file-backed episodes all ran through
        // processing into other rows in this scan (as tracks or
        // movies), or are absent from discovery because the file
        // left the disk, is superseded: every replacement row
        // stands written or confirmed, so the stale series row
        // leaves now. A row the reconcile step already tried to
        // delete in this scan keeps its failure for the next scan
        // instead of a second attempt here. An episode that was
        // discovered but failed processing is neither processed
        // nor absent, so its series row stays.
        let series_replaced = match &entry.metadata {
            MediaMetadata::Series(series) => {
                !ctx.uuid_claims.superseded_attempted.contains(&entry.uuid)
                    && series.episodes.as_ref().is_some_and(|episodes| {
                        let backed: Vec<&str> = episodes
                            .iter()
                            .map(|episode| episode.file_path.as_str())
                            .filter(|path| !path.is_empty())
                            .collect();
                        !backed.is_empty()
                            && backed
                                .iter()
                                .all(|path| ctx.processed_paths.contains(*path) || !ctx.scanned_paths.contains(*path))
                    })
            }
            MediaMetadata::Movie(_) | MediaMetadata::Music(_) => false,
        };
        // A series row prunes only when every file-backed episode
        // is confirmed absent by a successful listing.
        let series_absent = match &entry.metadata {
            MediaMetadata::Series(series) => {
                let episodes: Vec<&EpisodeMetadata> = series
                    .episodes
                    .as_ref()
                    .map(|episodes| episodes.iter().filter(|episode| !episode.file_path.is_empty()).collect())
                    .unwrap_or_default();
                if episodes.is_empty() {
                    None
                } else {
                    Some(episodes.iter().all(|episode| {
                        !ctx.scanned_paths.contains(episode.file_path.as_str())
                            && (ctx.force_rescan || !self.path_unconsumed(Path::new(&episode.file_path), false))
                    }))
                }
            }
            MediaMetadata::Movie(_) | MediaMetadata::Music(_) => None,
        };
        // A replaced series row leaves only when video is
        // consumed for its paths in this scan, or excluded by
        // their directory `content_type` (or on a force
        // rescan): while video stays allowed but unconsumed,
        // the row keeps its stored state like every other
        // unconsumed row.
        let series_replaced_prune = series_replaced && (ctx.force_rescan || self.video_not_protected_for_entry(entry));
        // A per-file row whose path this scan processed into a
        // row of the other kind leaves once the old kind is
        // consumed again; while it stays unconsumed the row
        // keeps its stored state beside its replacement.
        let per_file_replaced = matches!(entry.metadata, MediaMetadata::Movie(_) | MediaMetadata::Music(_))
            && !ctx.uuid_claims.superseded_attempted.contains(&entry.uuid)
            && ctx.processed_paths.contains(entry.file_path.as_str())
            && (ctx.force_rescan
                || !self
                    .path_unconsumed(Path::new(&entry.file_path), matches!(entry.metadata, MediaMetadata::Music(_))));
        series_replaced_prune
            || per_file_replaced
            || (series_absent.unwrap_or_else(|| !ctx.scanned_paths.contains(entry.file_path.as_str()))
                && !self.keep_unscanned_entry(entry, ctx.force_rescan))
    }

    async fn persist_scan_fingerprints(
        &self,
        plan: &ScanFingerprintPlan,
        stored_fingerprints: &HashMap<String, String>,
        existing_entries: &[MetadataCacheEntry],
        incomplete_roots: &HashSet<usize>,
        failed_root_indexes: &HashSet<usize>,
        result: &mut LibraryScanResult,
    ) {
        // Persist the fingerprints of this scan, per named
        // directory. A directory advances to its current fingerprint
        // only when this scan covered it completely: every media
        // kind its rows and content type involve was consumed, its
        // listing did not fail, and no processing or storage error
        // touched its path. Every other directory keeps its applied
        // fingerprint (or none), so the next scan retries its
        // reclassification while completed siblings stay applied.
        // The path key keeps the combined fingerprint of the applied
        // values, ready once every directory on the path has one.
        // Paths no longer configured drop out of the map. Recording
        // roots store no fingerprint: only ordinary roots count
        // here, as in row retention.
        if !self.config.enabled {
            return;
        }
        let mut fingerprints_to_store: HashMap<String, String> = HashMap::new();
        for (path, indexes) in &plan.fingerprint_groups {
            let shared_path = indexes.len() > 1;
            let mut applied_fingerprints: Vec<String> = Vec::with_capacity(indexes.len());
            let mut all_applied = true;
            for index in indexes {
                let directory = &self.config.scan_directories[*index];
                let listing_complete = !incomplete_roots.contains(index) && !failed_root_indexes.contains(index);
                let (video_kind_complete, music_kind_complete, video_involved) =
                    self.fingerprint_root_kinds_complete(*index, existing_entries);
                let complete = listing_complete && video_kind_complete && music_kind_complete;
                let applied = if complete {
                    Some(plan.current_by_index[*index].clone())
                } else {
                    plan.applied_by_index[*index].clone()
                };
                // The video fingerprint advances on video-side
                // completion alone: a directory no music input
                // consumes must not hold it back on every scan.
                // A directory whose type never involves video
                // keeps its stored value untouched.
                let applied_video = if listing_complete && video_kind_complete && video_involved {
                    Some(plan.current_video_by_index[*index].clone())
                } else {
                    plan.applied_video_by_index[*index].clone()
                };
                if let Some(applied_video) = applied_video {
                    fingerprints_to_store.insert(fingerprint_video_key(path, &directory.name), applied_video);
                }
                match applied {
                    Some(applied) => {
                        if shared_path {
                            fingerprints_to_store.insert(fingerprint_key(path, &directory.name), applied.clone());
                        }
                        applied_fingerprints.push(applied);
                    }
                    None => all_applied = false,
                }
            }
            if all_applied {
                fingerprints_to_store.insert(path.clone(), combined_fingerprint(&applied_fingerprints));
            }
        }
        if fingerprints_to_store != *stored_fingerprints {
            if let Err(err) = self.storage.store_scan_fingerprints(&fingerprints_to_store).await {
                error!("Failed to store scan fingerprints: {err}");
                result.errors += 1;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_group(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        music_state: &mut MusicScanState,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        path_owners: &PathOwnerIndex<'_>,
        shared_series_owners: &HashSet<String>,
        reclassify_roots: &[RootReach],
        series_discovery_paths: &HashSet<String>,
    ) -> Result<ProcessAction, LibraryProcessError> {
        match group {
            MediaGroup::Movie { .. } => {
                self.process_movie(
                    group,
                    existing_map,
                    force_rescan,
                    can_probe,
                    can_extract_thumbnails,
                    frozen_roots,
                    claims,
                    reclassify_roots,
                )
                .await
            }
            MediaGroup::Series { episodes, .. } => {
                // A series below a frozen root stays as stored: no
                // rebuild, merge or rekey in this scan. Single movie
                // and track files below the root still add or update.
                if episodes.iter().any(|episode| path_reaches_any_root(&episode.file.file_path, frozen_roots)) {
                    return Ok(ProcessAction::Unchanged);
                }
                self.process_series_group(
                    group,
                    path_owners,
                    shared_series_owners,
                    force_rescan,
                    can_probe,
                    can_extract_thumbnails,
                    frozen_roots,
                    claims,
                    reclassify_roots,
                    series_discovery_paths,
                )
                .await
            }
            MediaGroup::Track { .. } => {
                self.process_track(
                    group,
                    existing_map,
                    force_rescan,
                    music_state,
                    frozen_roots,
                    claims,
                    reclassify_roots,
                )
                .await
            }
        }
    }
}
