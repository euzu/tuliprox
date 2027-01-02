use super::{
    classification::{reaches_any_root_for_kind, RootReach},
    ownership::{allocate_scan_uuid, claim_scan_uuid, existing_for_path, ScanUuidClaims},
    LibraryProcessError, LibraryProcessor, ProcessAction,
};
use crate::library::{
    metadata::{MediaMetadata, MetadataCacheEntry, MetadataSource, MusicMetadata},
    music::{
        album_directory, find_cover_image_name, find_lyrics_file_name, parse_music_probe, DerivedMusicNames, MusicTags,
        ParsedMusicProbe,
    },
    scanner::ScannedMediaFile,
    thumbnail, MediaGroup,
};
use log::{error, warn};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};
use tuliprox_core::{
    model::{LibraryScanDirectory, MetadataUpdateConfig},
    utils::{ffmpeg::FfmpegExecutor, network::request::content_type_from_ext},
};

/// Folder cover cache, keyed by directory and the deciding root's
/// symlink rule: `Some(Some(path))` found, `Some(None)` no cover in
/// a readable folder, `None` the listing failed this scan.
pub(super) type FolderCoverCache = HashMap<(PathBuf, bool), Option<Option<PathBuf>>>;

/// Largest accepted extracted cover. Larger output counts as a
/// failed extraction attempt for the folder.
pub(super) const MAX_EXTRACTED_COVER_BYTES: usize = 10 * 1024 * 1024;

/// Per-scan music state. Embedded covers extract once per album folder.
/// Folder cover lookups read each directory once per scan.
pub(super) struct MusicScanState {
    pub(super) can_probe: bool,
    pub(super) cover_hashes: HashMap<PathBuf, Option<String>>,
    pub(super) cover_attempts: HashMap<PathBuf, u32>,
    pub(super) folder_covers: FolderCoverCache,
    pub(super) folder_listings: HashMap<(PathBuf, bool), Option<DirListing>>,
    pub(super) ffmpeg_available: Option<bool>,
    pub(super) cover_extracted: bool,
}

pub(super) fn cover_output_acceptable(len: usize) -> bool { len <= MAX_EXTRACTED_COVER_BYTES }

/// The orphan thumbnail sweep runs for thumbnail scans and for scans
/// that extracted a music cover, even with thumbnails off.
pub(super) fn orphan_thumbnail_sweep_needed(ffmpeg_available: bool, cover_extracted: bool) -> bool {
    ffmpeg_available || cover_extracted
}

impl LibraryProcessor {
    /// Processes one music track: embedded tags win over folder and file
    /// name derivation. No network service takes part.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn process_track(
        &self,
        group: &MediaGroup,
        existing_map: &HashMap<String, Vec<MetadataCacheEntry>>,
        force_rescan: bool,
        music_state: &mut MusicScanState,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        reclassify_roots: &[RootReach],
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Track { file, .. } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected track to resolve but got {group}")));
        };

        let (entry, status) = if let Some(existing_entry) = existing_for_path(existing_map, &file.file_path, true) {
            // A uuid another group already claimed in this scan (for
            // example a series row that reused it) is not reused: the
            // track writes under a fresh uuid instead. A series row is
            // never reused for a single track either; it stays stored
            // until its own group rewrites it or the orphan cleanup
            // drops it after every replacement row stands written.
            let (uuid, reused) = if matches!(existing_entry.metadata, MediaMetadata::Series(_)) {
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else if matches!(existing_entry.metadata, MediaMetadata::Movie(_))
                && !self.kind_change_reuses_uuid(Path::new(&file.file_path), false, force_rescan, frozen_roots)
            {
                // The movie row stays untouched in this scan (frozen
                // root or unconsumed video kind) beside the track row.
                (allocate_scan_uuid(claims, &file.file_path), false)
            } else {
                claim_scan_uuid(claims, &existing_entry.uuid, &file.file_path)
            };
            // The sidecar shortcut only serves music entries whose probe completed.
            // A reclassify root for music skips it: the file goes
            // through normal processing and its row is re-derived.
            let derivation_current = matches!(&existing_entry.metadata, MediaMetadata::Music(music) if music.derivation_root == self.derivation_context(&file.file_path));
            let sidecar_shortcut = reused
                && derivation_current
                && matches!(&existing_entry.metadata, MediaMetadata::Music(music) if !music.probe_incomplete || !music_state.can_probe);
            let reclassify = reaches_any_root_for_kind(Path::new(&file.file_path), reclassify_roots, true);
            if !force_rescan && !reclassify && sidecar_shortcut && !existing_entry.is_file_modified(file, 0, 0) {
                let action = self.refresh_track_sidecars(file, existing_entry, music_state).await?;
                claims.confirmed.insert(uuid);
                return Ok(action);
            }
            let existing_created = match &existing_entry.metadata {
                MediaMetadata::Music(music) => Some(music.created),
                _ => None,
            };
            let stored_sidecars = match &existing_entry.metadata {
                MediaMetadata::Music(music) => {
                    Some((music.cover_path.clone(), existing_entry.thumbnail_hash.clone(), music.lyrics_path.clone()))
                }
                _ => None,
            };
            let (metadata, thumbnail_hash) =
                self.build_music_metadata(group, music_state, existing_created, stored_sidecars).await;
            let entry = MetadataCacheEntry {
                uuid,
                file_path: file.file_path.clone(),
                file_size: file.size_bytes,
                file_modified: file.modified_timestamp,
                metadata,
                thumbnail_hash,
                thumbnail_mtime: None,
            };
            (entry, ProcessAction::Updated)
        } else {
            let (metadata, thumbnail_hash) = self.build_music_metadata(group, music_state, None, None).await;
            let mut entry =
                MetadataCacheEntry::new(file.file_path.clone(), file.size_bytes, file.modified_timestamp, metadata);
            entry.uuid = allocate_scan_uuid(claims, &file.file_path);
            entry.thumbnail_hash = thumbnail_hash;
            (entry, ProcessAction::Added)
        };

        self.storage.store(&entry).await?;
        claims.confirmed.insert(entry.uuid.clone());
        self.write_metadata_files(&entry).await?;
        Ok(status)
    }

    /// Re-resolves folder cover and lyrics sidecar for an unchanged
    /// track from the per-scan cached listings. No probe runs here.
    /// A changed sidecar stores the updated entry.
    pub(super) async fn refresh_track_sidecars(
        &self,
        file: &ScannedMediaFile,
        existing_entry: &MetadataCacheEntry,
        music_state: &mut MusicScanState,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaMetadata::Music(stored) = &existing_entry.metadata else {
            return Ok(ProcessAction::Unchanged);
        };
        // A failed listing reads as unknown, not as empty: stored
        // covers stay until a completed lookup replaces them. With
        // no cover stored, embedded art still gets its attempt. The
        // cover and lyrics lookups fail independently: each one
        // keeps its stored value on error and never blocks the
        // other one's successful result.
        let mut cover_lookup_failed = false;
        let folder_cover =
            match find_folder_cover(file, &self.config.scan_directories, &mut music_state.folder_covers).await {
                Ok(found) => found,
                Err(err) => {
                    error!("Failed to read folder cover for {}: {err}", file.file_path);
                    cover_lookup_failed = true;
                    None
                }
            };
        let lyrics_path = match find_track_lyrics_path(file, &self.config.scan_directories, music_state).await {
            Ok(path) => path,
            Err(err) => {
                error!("Failed to read lyrics sidecars for {}: {err}", file.file_path);
                stored.lyrics_path.clone()
            }
        };
        let cover_keeps_stored =
            cover_lookup_failed && (stored.cover_path.is_some() || existing_entry.thumbnail_hash.is_some());
        let (cover_path, thumbnail_hash) = if cover_keeps_stored {
            (stored.cover_path.clone(), existing_entry.thumbnail_hash.clone())
        } else if let Some(found) = &folder_cover {
            (Some(found.to_string_lossy().into_owned()), None)
        } else {
            // Stored folder covers carry no thumbnail hash; embedded
            // covers pair their stored path with the hash of the
            // extracted thumbnail. A clean lookup that finds no
            // folder cover retires a stored folder cover wherever it
            // pointed, and the embedded art gets its attempt instead.
            let folder_stored = stored.cover_path.is_some() && existing_entry.thumbnail_hash.is_none();
            let nothing_stored = stored.cover_path.is_none() && existing_entry.thumbnail_hash.is_none();
            if folder_stored || nothing_stored {
                self.embedded_cover_fallback(file, music_state).await
            } else {
                (stored.cover_path.clone(), existing_entry.thumbnail_hash.clone())
            }
        };
        if cover_path == stored.cover_path && lyrics_path == stored.lyrics_path {
            return Ok(ProcessAction::Unchanged);
        }
        let mut updated = stored.clone();
        updated.cover_path = cover_path;
        updated.lyrics_path = lyrics_path;
        updated.last_updated = chrono::Utc::now().timestamp();
        let entry = MetadataCacheEntry {
            uuid: existing_entry.uuid.clone(),
            file_path: existing_entry.file_path.clone(),
            file_size: existing_entry.file_size,
            file_modified: existing_entry.file_modified,
            metadata: MediaMetadata::Music(updated),
            thumbnail_hash,
            thumbnail_mtime: existing_entry.thumbnail_mtime,
        };
        self.storage.store(&entry).await?;
        self.write_metadata_files(&entry).await?;
        Ok(ProcessAction::Updated)
    }

    /// Embedded art fallback for a track whose folder cover went away.
    /// A cached album hash needs no probe; otherwise the file is
    /// probed and extracted like a fresh build. No art means no cover.
    pub(super) async fn embedded_cover_fallback(
        &self,
        file: &ScannedMediaFile,
        music_state: &mut MusicScanState,
    ) -> (Option<String>, Option<String>) {
        let album_dir = album_directory(&file.path, &file.relative_folders);
        if let Some(cached) = music_state.cover_hashes.get(&album_dir).cloned() {
            return match cached {
                Some(hash) => {
                    let cover_path = self.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
                    (Some(cover_path), Some(hash))
                }
                None => (None, None),
            };
        }
        // The attempt cap decides before this track pays for a probe
        // whose result no extraction attempt may use.
        if music_state.cover_attempts.get(&album_dir).copied().unwrap_or(0) >= 3 {
            music_state.cover_hashes.insert(album_dir, None);
            return (None, None);
        }
        let probe = if music_state.can_probe { self.probe_music_file(&file.file_path).await } else { None };
        self.resolve_music_cover(file, probe.as_ref(), music_state, None).await
    }

    pub(super) async fn build_music_metadata(
        &self,
        group: &MediaGroup,
        music_state: &mut MusicScanState,
        created: Option<i64>,
        stored_sidecars: Option<(Option<String>, Option<String>, Option<String>)>,
    ) -> (MediaMetadata, Option<String>) {
        let MediaGroup::Track { file, .. } = group else {
            return (MediaMetadata::Music(MusicMetadata::default()), None);
        };
        let probe = if music_state.can_probe { self.probe_music_file(&file.file_path).await } else { None };
        self.build_music_metadata_with_probe(group, music_state, created, stored_sidecars, probe.as_ref()).await
    }

    /// Identity of the scan root that wins discovery for one track
    /// file: deepest enabled music-consuming root covering the path,
    /// lowest index on ties, with its naming-relevant settings.
    pub(super) fn derivation_context(&self, file_path: &str) -> String {
        let path = Path::new(file_path);
        let mut best: Option<usize> = None;
        for (index, directory) in self.config.scan_directories.iter().enumerate() {
            if !directory.enabled || !self.scanner.consumption_for(index).allows(true) {
                continue;
            }
            if !super::super::scanner::root_covers_path(Path::new(&directory.path), directory.recursive, path) {
                continue;
            }
            let deeper = best.is_none_or(|current| {
                Path::new(&directory.path).components().count()
                    > Path::new(&self.config.scan_directories[current].path).components().count()
            });
            if deeper {
                best = Some(index);
            }
        }
        best.map_or_else(String::new, |index| {
            let directory = &self.config.scan_directories[index];
            format!(
                "{}|{:?}|{}|{}",
                directory.path, directory.content_type, directory.recursive, directory.name_pattern
            )
        })
    }

    pub(super) async fn build_music_metadata_with_probe(
        &self,
        group: &MediaGroup,
        music_state: &mut MusicScanState,
        created: Option<i64>,
        stored_sidecars: Option<(Option<String>, Option<String>, Option<String>)>,
        probe: Option<&ParsedMusicProbe>,
    ) -> (MediaMetadata, Option<String>) {
        let MediaGroup::Track { file, artist, album_artist, album, title, track, disc, year } = group else {
            return (MediaMetadata::Music(MusicMetadata::default()), None);
        };

        let tags = probe.map(|parsed| &parsed.tags);
        let tag_title = tags.and_then(|tags| tags.title.clone());
        let tag_album = tags.and_then(|tags| tags.album.clone());
        let has_tags = tags.is_some_and(MusicTags::has_any_tag);

        let derived = DerivedMusicNames {
            artist: artist.clone(),
            album_artist: album_artist.clone(),
            album: album.clone(),
            title: title.clone(),
            track: *track,
            disc: *disc,
            year: *year,
        };
        let (
            display_artist,
            album_artist,
            artists,
            album_artists,
            used_derived_album_artist,
            artist_tagged,
            album_artist_tagged,
        ) = Self::resolve_music_artists(tags, &derived);

        let stored_cover = stored_sidecars.as_ref().map(|stored| (stored.0.clone(), stored.1.clone()));
        let cover = self.resolve_music_cover(file, probe, music_state, stored_cover).await;
        let lyrics_path = match find_track_lyrics_path(file, &self.config.scan_directories, music_state).await {
            Ok(path) => path,
            Err(err) => {
                warn!("Failed to read lyrics sidecars for {}: {err}", file.file_path);
                stored_sidecars.as_ref().and_then(|stored| stored.2.clone())
            }
        };
        let now = chrono::Utc::now().timestamp();

        let title_tagged = tag_title.is_some();
        let album_tagged = tag_album.is_some();
        let metadata = MusicMetadata {
            title: tag_title.unwrap_or(derived.title),
            artist: display_artist,
            album_artist: Some(album_artist),
            album: tag_album.unwrap_or(derived.album),
            track: tags.and_then(|tags| tags.track).or(derived.track),
            disc: tags.and_then(|tags| tags.disc).or(derived.disc),
            year: tags.and_then(|tags| tags.year).or(derived.year),
            genre: tags.and_then(|tags| tags.genre.clone()),
            duration_secs: probe.and_then(|parsed| parsed.duration_secs),
            bit_rate_kbps: probe.and_then(|parsed| parsed.bit_rate_kbps),
            sample_rate: probe.and_then(|parsed| parsed.sample_rate),
            bit_depth: probe.and_then(|parsed| parsed.bit_depth),
            channels: probe.and_then(|parsed| parsed.channels),
            size_bytes: file.size_bytes,
            suffix: file.extension.clone(),
            content_type: content_type_from_ext(&file.extension).to_string(),
            cover_path: cover.0,
            source: if has_tags { MetadataSource::EmbeddedTags } else { MetadataSource::FilenameParsed },
            last_updated: now,
            artists,
            album_artists,
            genres: tags.map_or_else(Vec::new, |tags| tags.genres.clone()),
            compilation: tags.is_some_and(|tags| tags.compilation),
            title_sort: tags.and_then(|tags| tags.title_sort.clone()),
            artist_sort: tags.and_then(|tags| tags.artist_sort.clone()),
            album_sort: tags.and_then(|tags| tags.album_sort.clone()),
            album_artist_sort: if used_derived_album_artist {
                None
            } else {
                tags.and_then(|tags| tags.album_artist_sort.clone())
            },
            mb_track_id: tags.and_then(|tags| tags.mb_track_id.clone()),
            mb_recording_id: tags.and_then(|tags| tags.mb_recording_id.clone()),
            mb_album_id: tags.and_then(|tags| tags.mb_album_id.clone()),
            mb_artist_id: tags.and_then(|tags| tags.mb_artist_id.clone()),
            mb_album_artist_id: tags.and_then(|tags| tags.mb_album_artist_id.clone()),
            mb_release_group_id: tags.and_then(|tags| tags.mb_release_group_id.clone()),
            replay_gain: tags.and_then(|tags| tags.replay_gain.clone()),
            disc_subtitle: tags.and_then(|tags| tags.disc_subtitle.clone()),
            bpm: tags.and_then(|tags| tags.bpm),
            isrc: tags.map_or_else(Vec::new, |tags| tags.isrc.clone()),
            comment: tags.and_then(|tags| tags.comment.clone()),
            lyrics: tags.and_then(|tags| tags.lyrics.clone()),
            lyrics_path,
            created: created.filter(|value| *value > 0).unwrap_or(now),
            probe_incomplete: probe.is_none(),
            title_tagged,
            artist_tagged,
            album_artist_tagged,
            album_tagged,
            year_tagged: tags.is_some_and(|tags| tags.year.is_some()),
            track_tagged: tags.is_some_and(|tags| tags.track.is_some()),
            disc_tagged: tags.is_some_and(|tags| tags.disc.is_some()),
            derivation_root: self.derivation_context(&file.file_path),
        };
        (MediaMetadata::Music(metadata), cover.1)
    }

    pub(super) fn resolve_music_artists(
        tags: Option<&MusicTags>,
        derived: &DerivedMusicNames,
    ) -> (String, String, Vec<String>, Vec<String>, bool, bool, bool) {
        let tag_artist = tags.and_then(|tags| tags.artist.clone());
        let tag_album_artist = tags.and_then(|tags| tags.album_artist.clone());
        let tag_artists = tags.map_or_else(Vec::new, |tags| tags.artists.clone());
        let tag_album_artists = tags.map_or_else(Vec::new, |tags| tags.album_artists.clone());

        // When no album-artist tag exists (or no mb_album_artist_id
        // distinguishes an album-artist tag matching the track artist),
        // a pattern {albumartist} overrides the parser's artist fallback
        // for both scalar and list fields.
        let has_mb_album_artist =
            tags.and_then(|tags| tags.mb_album_artist_id.as_deref()).is_some_and(|id| !id.trim().is_empty());
        let album_scalar_explicit = tags.is_some_and(|tags| tags.album_artist_explicit);
        let album_list_explicit = tags.is_some_and(|tags| tags.album_artists_explicit);
        let album_credit_explicit = album_scalar_explicit || album_list_explicit;
        let tag_album_artist_inferred = !has_mb_album_artist
            && !album_credit_explicit
            && match (tag_artist.as_deref().map(str::trim), tag_album_artist.as_deref().map(str::trim)) {
                (Some(artist), album_artist) if !artist.is_empty() => {
                    album_artist
                        .filter(|value| !value.is_empty())
                        .is_none_or(|value| value.eq_ignore_ascii_case(artist))
                        && tag_album_artists
                            .iter()
                            .map(|value| value.trim())
                            .filter(|value| !value.is_empty())
                            .all(|value| value.eq_ignore_ascii_case(artist))
                }
                _ => false,
            };
        let derived_album_artist = derived.album_artist.clone().filter(|value| !value.trim().is_empty());
        let album_artists_missing =
            tag_album_artists.iter().all(|value| value.trim().is_empty()) && !has_mb_album_artist;
        let use_derived_album_artist = derived_album_artist.as_ref().filter(|_| {
            tag_album_artist_inferred || (!album_scalar_explicit && tag_album_artist.is_none() && album_artists_missing)
        });

        let display_artist = tag_artist
            .clone()
            .or_else(|| tag_artists.first().cloned())
            .or_else(|| tag_album_artist.clone())
            .unwrap_or_else(|| derived.artist.clone());
        let album_artist = use_derived_album_artist
            .cloned()
            .or_else(|| album_list_explicit.then(|| tag_album_artists.first().cloned()).flatten())
            .or_else(|| album_scalar_explicit.then(|| tag_album_artist.clone()).flatten())
            .or_else(|| tag_artist.clone())
            .unwrap_or_else(|| display_artist.clone());
        let artist_tagged = tag_artist.is_some()
            || tags.is_some_and(|tags| tags.artists_explicit && !tag_artists.is_empty())
            || (tag_artist.is_none() && tag_artists.is_empty() && album_scalar_explicit);
        let artists = if tag_artists.is_empty() { vec![display_artist.clone()] } else { tag_artists };
        let album_artists = if use_derived_album_artist.is_some() || tag_album_artists.is_empty() {
            vec![album_artist.clone()]
        } else {
            tag_album_artists
        };
        let album_artist_tagged = use_derived_album_artist.is_none()
            && (album_credit_explicit || tag_artist.is_some() || tags.is_some_and(|tags| tags.artists_explicit));
        (
            display_artist,
            album_artist,
            artists,
            album_artists,
            use_derived_album_artist.is_some(),
            artist_tagged,
            album_artist_tagged,
        )
    }

    async fn probe_music_file(&self, file_path: &str) -> Option<ParsedMusicProbe> {
        let ffprobe = self
            .metadata_update_config
            .as_ref()
            .map_or_else(|| MetadataUpdateConfig::default().ffprobe, |config| config.ffprobe.clone());
        let json = FfmpegExecutor::new()
            .probe_format(
                &tuliprox_core::utils::ffmpeg::ProbeParams {
                    url: file_path,
                    user_agent: None,
                    analyze_duration: ffprobe.analyze_duration_micros,
                    probe_size: ffprobe.probe_size_bytes.get(),
                    timeout_secs: ffprobe.timeout.unwrap_or(60),
                },
                tuliprox_core::model::ResolvedProxy::Default,
            )
            .await?;
        Some(parse_music_probe(&json))
    }

    pub(super) async fn resolve_music_cover(
        &self,
        file: &ScannedMediaFile,
        probe: Option<&ParsedMusicProbe>,
        music_state: &mut MusicScanState,
        stored_cover: Option<(Option<String>, Option<String>)>,
    ) -> (Option<String>, Option<String>) {
        match find_folder_cover(file, &self.config.scan_directories, &mut music_state.folder_covers).await {
            Ok(Some(folder_cover)) => return (Some(folder_cover.to_string_lossy().into_owned()), None),
            Ok(None) => {}
            Err(err) => {
                warn!("Failed to read folder cover for {}: {err}", file.file_path);
                // A stored cover survives the failed lookup. With none
                // stored, embedded art still gets its attempt below.
                if let Some(stored) = stored_cover {
                    if stored.0.is_some() || stored.1.is_some() {
                        return stored;
                    }
                }
            }
        }
        let album_dir = album_directory(&file.path, &file.relative_folders);
        if !probe.is_some_and(|parsed| parsed.has_cover_art) {
            // No embedded art on this track is a per-track result.
            // Only exhausted extraction attempts cache a negative
            // album result, so a later track still gets extracted.
            return (None, None);
        }

        if let Some(cached) = music_state.cover_hashes.get(&album_dir).cloned() {
            return match cached {
                Some(hash) => {
                    let cover_path = self.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
                    (Some(cover_path), Some(hash))
                }
                None => (None, None),
            };
        }
        if music_state.cover_attempts.get(&album_dir).copied().unwrap_or(0) >= 3 {
            music_state.cover_hashes.insert(album_dir, None);
            return (None, None);
        }
        // A failure leaves the next track of this folder free to
        // retry, capped at three attempts. Exhausted attempts cache
        // negatively so later tracks skip probing and extraction.
        if let Some(hash) = self.extract_album_cover(&file.file_path, &album_dir, music_state).await {
            let cover_path = self.storage.get_thumbnail_path(&hash).to_string_lossy().into_owned();
            music_state.cover_extracted = true;
            music_state.cover_hashes.insert(album_dir, Some(hash.clone()));
            (Some(cover_path), Some(hash))
        } else {
            let attempts = {
                let entry = music_state.cover_attempts.entry(album_dir.clone()).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            if attempts >= 3 {
                music_state.cover_hashes.insert(album_dir, None);
            }
            (None, None)
        }
    }

    async fn extract_album_cover(
        &self,
        file_path: &str,
        album_dir: &Path,
        music_state: &mut MusicScanState,
    ) -> Option<String> {
        if music_state.ffmpeg_available.is_none() {
            music_state.ffmpeg_available = Some(FfmpegExecutor::new().check_ffmpeg_availability().await);
        }
        if music_state.ffmpeg_available != Some(true) {
            return None;
        }
        let data = FfmpegExecutor::new().extract_cover_art(file_path).await.ok()?;
        if !cover_output_acceptable(data.len()) {
            warn!("Extracted cover for {file_path} exceeds the size limit; treating it as a failed attempt");
            return None;
        }
        let hash = thumbnail::file_hash(&album_dir.to_string_lossy());
        self.storage.store_thumbnail(&hash, &data).await.ok()?;
        Some(hash)
    }

    // TODO: Implement enrich_metadata_with_ffprobe to add technical info (resolution, codecs) from local files
}

/// Whether a directory entry counts as a regular file for sidecar
/// lookups: symlinks only when the deciding root follows them and
/// the target is a file. Directories and other kinds never count.
/// A missing symlink target is a plain non-match; any other error
/// propagates, so the caller can tell an unreadable candidate from
/// an absent one instead of dropping stored sidecar metadata.
async fn entry_is_regular_file(entry: &tokio::fs::DirEntry, follow_symlinks: bool) -> Result<bool, io::Error> {
    let file_type = entry.file_type().await?;
    if file_type.is_symlink() {
        if !follow_symlinks {
            return Ok(false);
        }
        return match tokio::fs::metadata(entry.path()).await {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        };
    }
    Ok(file_type.is_file())
}

/// The symlink rule of the enabled scan directory that decides for
/// `dir`: the deepest directory whose path prefixes `dir`. Equal
/// depths keep the last directory, matching the serving path check,
/// so discovery and serving read one root alike. No deciding
/// directory reads as no follow, so sidecar lookups fail closed.
pub(super) fn follow_symlinks_for_directory(directories: &[LibraryScanDirectory], dir: &Path) -> bool {
    let mut best: Option<(usize, usize, bool)> = None;
    for (index, directory) in directories.iter().enumerate() {
        if !directory.enabled {
            continue;
        }
        let root = Path::new(&directory.path);
        if !dir.starts_with(root) {
            continue;
        }
        let depth = root.components().count();
        let better = best.is_none_or(|(known_depth, known_index, _)| {
            depth > known_depth || (depth == known_depth && index > known_index)
        });
        if better {
            best = Some((depth, index, directory.follow_symlinks));
        }
    }
    best.is_some_and(|(_, _, follow)| follow)
}

/// One cached folder listing for sidecar lookups: the readable
/// regular file names, plus the names whose entry could not be
/// classified. An unreadable name stays usable as "unknown" for
/// the tracks it could belong to instead of silently counting as
/// absent.
#[derive(Debug, Clone, Default)]
pub(super) struct DirListing {
    pub(super) names: Vec<String>,
    pub(super) unreadable: Vec<String>,
}

/// Finds the sidecar `.lrc` lyrics file for a track, by matching the
/// file stem in the track folder. Folder listings cache per directory,
/// so each directory reads once per scan. Unreadable names classify
/// against each track here, not against the track that read the
/// folder first.
pub(super) async fn find_track_lyrics_path(
    file: &ScannedMediaFile,
    directories: &[LibraryScanDirectory],
    music_state: &mut MusicScanState,
) -> Result<Option<String>, io::Error> {
    let Some(dir) = file.path.parent() else {
        return Ok(None);
    };
    let Some(file_name) = file.path.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let key = (dir.to_path_buf(), follow_symlinks_for_directory(directories, dir));
    if !music_state.folder_listings.contains_key(&key) {
        match read_dir_listing(dir, key.1).await {
            Ok(listing) => {
                music_state.folder_listings.insert(key.clone(), Some(listing));
            }
            Err(err) => {
                // A failed listing reads as unknown for the rest of
                // the scan, so later tracks skip the retry.
                music_state.folder_listings.insert(key.clone(), None);
                return Err(err);
            }
        }
    }
    let Some(Some(listing)) = music_state.folder_listings.get(&key) else {
        return Err(io::Error::other("cached folder listing failure"));
    };
    if listing.unreadable.iter().any(|name| find_lyrics_file_name(std::slice::from_ref(name), file_name).is_some()) {
        return Err(io::Error::other("unreadable lyrics candidate in folder listing"));
    }
    let Some(found) = find_lyrics_file_name(&listing.names, file_name) else {
        return Ok(None);
    };
    Ok(Some(dir.join(found).to_string_lossy().into_owned()))
}

/// Reads one folder listing for sidecar lookups. An entry whose
/// kind cannot be decided lands in `unreadable` with a warning;
/// the caller decides per lookup whether that unknown matters.
async fn read_dir_listing(dir: &Path, follow_symlinks: bool) -> Result<DirListing, io::Error> {
    let mut read_dir = tokio::fs::read_dir(dir).await?;
    let mut listing = DirListing::default();
    while let Some(entry) = read_dir.next_entry().await? {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        match entry_is_regular_file(&entry, follow_symlinks).await {
            Ok(true) => listing.names.push(name),
            Ok(false) => {}
            Err(err) => {
                warn!("Skipping unreadable entry {} during sidecar lookup: {err}", entry.path().display());
                listing.unreadable.push(name);
            }
        }
    }
    Ok(listing)
}

/// Reads the regular file names of one directory. An unreadable
/// candidate entry fails the listing, so stored sidecar metadata
/// survives the scan; an unreadable other entry is skipped with a
/// warning instead of failing the whole lookup.
async fn read_dir_names(
    dir: &Path,
    follow_symlinks: bool,
    is_candidate: &(dyn Fn(&str) -> bool + Send + Sync),
) -> Result<Vec<String>, io::Error> {
    let listing = read_dir_listing(dir, follow_symlinks).await?;
    if listing.unreadable.iter().any(|name| is_candidate(name)) {
        return Err(io::Error::other("unreadable sidecar candidate in folder listing"));
    }
    Ok(listing.names)
}

/// Finds a folder cover image for a track: the track folder first, then
/// the album folder above a disc folder. Lookup results cache per
/// directory, so each directory reads once per scan.
pub(super) async fn find_folder_cover(
    file: &ScannedMediaFile,
    directories: &[LibraryScanDirectory],
    cache: &mut FolderCoverCache,
) -> Result<Option<PathBuf>, io::Error> {
    let Some(track_dir) = file.path.parent() else {
        return Ok(None);
    };
    let track_follow = follow_symlinks_for_directory(directories, track_dir);
    if let Some(found) = find_cover_in_dir_cached(track_dir, track_follow, cache).await? {
        return Ok(Some(found));
    }
    let album_dir = album_directory(&file.path, &file.relative_folders);
    if album_dir == track_dir {
        return Ok(None);
    }
    let album_follow = follow_symlinks_for_directory(directories, &album_dir);
    find_cover_in_dir_cached(&album_dir, album_follow, cache).await
}

async fn find_cover_in_dir_cached(
    dir: &Path,
    follow_symlinks: bool,
    cache: &mut FolderCoverCache,
) -> Result<Option<PathBuf>, io::Error> {
    let key = (dir.to_path_buf(), follow_symlinks);
    if let Some(cached) = cache.get(&key) {
        return match cached {
            Some(found) => Ok(found.clone()),
            None => Err(io::Error::other("cached folder listing failure")),
        };
    }
    match find_cover_in_dir(dir, follow_symlinks).await {
        Ok(found) => {
            cache.insert(key, Some(found.clone()));
            Ok(found)
        }
        Err(err) => {
            // A failed listing reads as unknown for the rest of the
            // scan, so later tracks skip the retry.
            cache.insert(key, None);
            Err(err)
        }
    }
}

pub(super) async fn find_cover_in_dir(dir: &Path, follow_symlinks: bool) -> Result<Option<PathBuf>, io::Error> {
    let is_candidate = |name: &str| find_cover_image_name(&[name.to_string()]).is_some();
    let names = read_dir_names(dir, follow_symlinks, &is_candidate).await?;
    Ok(find_cover_image_name(&names).map(|name| dir.join(name)))
}
