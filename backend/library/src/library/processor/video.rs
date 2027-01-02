use super::{
    classification::{reaches_any_root_for_kind, RootReach},
    ownership::{allocate_scan_uuid, claim_scan_uuid, existing_for_path, ScanUuidClaims},
    LibraryProcessError, LibraryProcessor, ProcessAction,
};
use crate::library::{
    metadata::{EpisodeMetadata, MediaMetadata, MetadataCacheEntry, SeriesMetadata, TechnicalMetadata},
    thumbnail, MediaGroup,
};
use log::{debug, error, warn};
use std::{collections::HashMap, path::Path};
use tuliprox_core::utils::ffmpeg::{FfmpegExecutor, ProbeUrlOutcome};

impl LibraryProcessor {
    //fn enrich_metadata_with_ffprobe(&self, _metadata: &mut MediaMetadata, _file_path: &str, _can_probe: bool) {
    //if !can_probe { return; }

    // let _url = format!("file://{file_path}"); // Simple file URL for ffmpeg
    //
    // // TODO: Logic for series episodes iteration
    //  match metadata {
    //      MediaMetadata::Movie(_movie) => {
    //          // Currently we don't have fields in MovieMetadata to store tech info
    //          // But we could add them. For now, let's just log.
    //          // In the future this should update the metadata struct.
    //          debug!("Probe logic for local movie {} not yet fully integrated into Metadata struct", file_path);
    //      }
    //      MediaMetadata::Series(_) => {
    //          // Series handle episodes separately
    //      }
    //  }
    //}

    // Processes a single video file
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn process_movie(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        reclassify_roots: &[RootReach],
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Movie { file, .. } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected movie to resolve but got {group}")));
        };
        // Check if file already exists in cache
        let (mut cache_entry, status) = if let Some(existing_entry) =
            existing_for_path(existing_map, &file.file_path, false)
        {
            // The unchanged shortcut only serves the kind this path
            // builds: an entry cached under another kind must rebuild
            // even when unchanged, and a reclassify root skips the
            // shortcut for every file below it. This check still
            // covers a catalog that predates stored fingerprints. A
            // series row is never reused for a single movie.
            let kind_matches = matches!(existing_entry.metadata, MediaMetadata::Movie(_));
            let (uuid, reused) = if matches!(existing_entry.metadata, MediaMetadata::Series(_)) && !kind_matches {
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else if matches!(existing_entry.metadata, MediaMetadata::Music(_))
                && !self.kind_change_reuses_uuid(Path::new(&file.file_path), true, force_rescan, frozen_roots)
            {
                // The music row stays untouched in this scan (frozen
                // root or unconsumed music kind) beside the movie row.
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else {
                claim_scan_uuid(claims, &existing_entry.uuid, &file.file_path)
            };
            let reclassify = reaches_any_root_for_kind(Path::new(&file.file_path), reclassify_roots, false);
            if !force_rescan && !reclassify && kind_matches && reused && !existing_entry.is_file_modified(file, 0, 0) {
                debug!("File unchanged, skipping: {}", file.file_path);
                claims.confirmed.insert(uuid);
                return Ok(ProcessAction::Unchanged);
            }

            debug!("File modified, updating metadata: {}", file.file_path);
            let mut metadata = self.resolve_metadata(group).await?;
            self.enrich_movie_metadata_with_ffprobe(&mut metadata, &file.file_path, can_probe).await;

            // A row of another kind (music cover, series poster)
            // never carries its thumbnail into the movie row.
            let (thumbnail_hash, thumbnail_mtime) = if kind_matches {
                (existing_entry.thumbnail_hash.clone(), existing_entry.thumbnail_mtime)
            } else {
                (None, None)
            };
            let entry = MetadataCacheEntry {
                uuid,
                file_path: file.file_path.clone(),
                file_size: file.size_bytes,
                file_modified: file.modified_timestamp,
                metadata,
                thumbnail_hash,
                thumbnail_mtime,
            };

            (entry, ProcessAction::Updated)
        } else {
            debug!("New file, resolving metadata: {}", file.file_path);
            let mut metadata = self.resolve_metadata(group).await?;
            self.enrich_movie_metadata_with_ffprobe(&mut metadata, &file.file_path, can_probe).await;

            let mut entry =
                MetadataCacheEntry::new(file.file_path.clone(), file.size_bytes, file.modified_timestamp, metadata);
            entry.uuid = allocate_scan_uuid(claims, &file.file_path);

            (entry, ProcessAction::Added)
        };

        self.extract_thumbnail_if_needed(
            &mut cache_entry,
            &file.file_path,
            file.modified_timestamp,
            can_extract_thumbnails,
        )
        .await;
        self.storage.store(&cache_entry).await?;
        claims.confirmed.insert(cache_entry.uuid.clone());
        self.write_metadata_files(&cache_entry).await?;
        Ok(status)
    }

    // Resolves metadata for a video file
    pub(super) async fn resolve_metadata(&self, file: &MediaGroup) -> Result<MediaMetadata, LibraryProcessError> {
        self.resolver
            .resolve(file)
            .await
            .ok_or_else(|| LibraryProcessError::Resolve(format!("Could not resolve metadata for {file}")))
    }

    /// Extracts and caches a thumbnail if no TMDB poster is available.
    /// Uses mtime-based cache invalidation: re-extracts if source file
    /// has been modified since last extraction.
    pub(super) async fn extract_thumbnail_if_needed(
        &self,
        cache_entry: &mut MetadataCacheEntry,
        file_path: &str,
        file_mtime: i64,
        can_extract_thumbnails: bool,
    ) {
        if !can_extract_thumbnails {
            return;
        }

        // Skip if already has a poster from TMDB/NFO
        if cache_entry.metadata.poster().is_some() {
            // Clear stale generated-thumbnail references so they can be reclaimed
            cache_entry.thumbnail_hash = None;
            cache_entry.thumbnail_mtime = None;
            return;
        }

        let Some(ref extractor) = self.thumbnail_extractor else { return };

        let hash = thumbnail::file_hash(file_path);

        // Check if we already have a valid cached thumbnail
        if self.storage.has_thumbnail(&hash).await {
            // Re-extract if source file was modified since last extraction
            if cache_entry.thumbnail_mtime == Some(file_mtime) {
                cache_entry.thumbnail_hash = Some(hash);
                return;
            }
            debug!("Source file modified, re-extracting thumbnail: {file_path}");
        }

        match extractor.extract_from_file(file_path).await {
            Ok(data) => {
                if let Err(err) = self.storage.store_thumbnail(&hash, &data).await {
                    error!("Failed to store thumbnail for {file_path}: {err}");
                    return;
                }
                debug!("Extracted thumbnail for: {file_path}");
                cache_entry.thumbnail_hash = Some(hash);
                cache_entry.thumbnail_mtime = Some(file_mtime);
            }
            Err(err) => {
                warn!("Thumbnail extraction failed for {file_path}: {err}");
            }
        }
    }

    pub(super) async fn update_episode_thumbnail(
        &self,
        episode: &mut EpisodeMetadata,
        file_path: &str,
        file_mtime: i64,
        previous_file_mtime: Option<i64>,
        can_extract_thumbnails: bool,
    ) {
        if !episode.thumb.as_deref().unwrap_or_default().is_empty()
            && episode.thumbnail_id.as_deref().unwrap_or_default().is_empty()
        {
            return;
        }

        if let Some(thumbnail_id) =
            self.extract_thumbnail_id_for_file(file_path, file_mtime, previous_file_mtime, can_extract_thumbnails).await
        {
            episode.thumbnail_id = Some(thumbnail_id);
        }
    }

    async fn extract_thumbnail_id_for_file(
        &self,
        file_path: &str,
        file_mtime: i64,
        previous_file_mtime: Option<i64>,
        can_extract_thumbnails: bool,
    ) -> Option<String> {
        if !can_extract_thumbnails {
            return None;
        }

        let extractor = self.thumbnail_extractor.as_ref()?;
        let hash = thumbnail::file_hash(file_path);

        if self.storage.has_thumbnail(&hash).await && previous_file_mtime == Some(file_mtime) {
            return Some(hash);
        }

        match extractor.extract_from_file(file_path).await {
            Ok(data) => {
                if let Err(err) = self.storage.store_thumbnail(&hash, &data).await {
                    error!("Failed to store episode thumbnail for {file_path}: {err}");
                    return None;
                }
                Some(hash)
            }
            Err(err) => {
                warn!("Episode thumbnail extraction failed for {file_path}: {err}");
                None
            }
        }
    }

    // Writes metadata files (JSON, NFO) based on configuration

    pub(super) async fn is_local_ffprobe_enabled(&self) -> bool {
        if let Some(probes) = &self.tool_probes {
            return (probes.ffprobe_enabled)().await;
        }

        let ffprobe_enabled_in_config =
            self.metadata_update_config.as_ref().is_some_and(|config| config.ffprobe.enabled);
        if !ffprobe_enabled_in_config {
            return false;
        }

        (self.ffprobe_availability_checker)().await
    }

    async fn enrich_movie_metadata_with_ffprobe(&self, metadata: &mut MediaMetadata, file_path: &str, can_probe: bool) {
        if !can_probe {
            return;
        }

        let MediaMetadata::Movie(movie) = metadata else {
            return;
        };
        movie.technical = self.probe_local_file(file_path).await;
    }

    pub(super) async fn enrich_series_episode_metadata_with_ffprobe(
        &self,
        series: &mut SeriesMetadata,
        existing_technical: &HashMap<String, (i64, Option<TechnicalMetadata>)>,
        can_probe: bool,
    ) {
        let Some(episodes) = series.episodes.as_mut() else {
            return;
        };

        for episode in episodes {
            if episode.file_path.is_empty() {
                continue;
            }

            if let Some((previous_mtime, previous_technical)) = existing_technical.get(&episode.file_path) {
                if *previous_mtime == episode.file_modified {
                    episode.technical.clone_from(previous_technical);
                    continue;
                }
            }

            if can_probe {
                episode.technical = self.probe_local_file(&episode.file_path).await;
            }
        }
    }

    async fn probe_local_file(&self, file_path: &str) -> Option<TechnicalMetadata> {
        let ffprobe = self.metadata_update_config.as_ref().map(|config| &config.ffprobe)?;
        if !ffprobe.enabled {
            return None;
        }

        match FfmpegExecutor::new()
            .probe_url(
                &tuliprox_core::utils::ffmpeg::ProbeParams {
                    url: file_path,
                    user_agent: None,
                    analyze_duration: ffprobe.analyze_duration_micros,
                    probe_size: ffprobe.probe_size_bytes.get(),
                    timeout_secs: ffprobe.timeout.unwrap_or(60),
                },
                // Local file probing does not traverse the network, so no proxy config is applied.
                tuliprox_core::model::ResolvedProxy::Default,
            )
            .await
        {
            ProbeUrlOutcome::Success(_quality, raw_video, raw_audio, stats) => Some(TechnicalMetadata {
                video: raw_video.map(|value| value.to_string()),
                audio: raw_audio.map(|value| value.to_string()),
                duration_secs: stats.duration_secs,
                bitrate: stats.bitrate,
            }),
            ProbeUrlOutcome::Failed(_) => None,
        }
    }
}
