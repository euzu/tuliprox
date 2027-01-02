use super::{
    classification::{entry_under_any_root, reaches_any_root_for_kind, RootReach},
    ownership::{
        allocate_scan_uuid, claim_scan_uuid, deferred_group_has_new_or_changed_episode, primary_series_file_path,
        PathOwnerIndex, ScanUuidClaims,
    },
    LibraryProcessError, LibraryProcessor, ProcessAction,
};
use crate::library::{
    metadata::{EpisodeMetadata, MediaMetadata, MetadataCacheEntry, TechnicalMetadata},
    scanner::SeriesEpisodeFile,
    MediaGroup,
};
use log::{debug, error};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

impl LibraryProcessor {
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    pub(super) async fn process_series_group(
        &self,
        group: &MediaGroup,
        path_owners: &PathOwnerIndex<'_>,
        shared_series_owners: &HashSet<String>,
        force_rescan: bool,
        can_probe: bool,
        can_extract_thumbnails: bool,
        frozen_roots: &[RootReach],
        claims: &mut ScanUuidClaims,
        reclassify_roots: &[RootReach],
        series_discovery_paths: &HashSet<String>,
    ) -> Result<ProcessAction, LibraryProcessError> {
        let MediaGroup::Series { show_key, episodes } = group else {
            return Err(LibraryProcessError::Resolve(format!("Expected series to resolve but got {group}")));
        };
        let series_file_path = primary_series_file_path(show_key, episodes);

        // One reconcile step per scanned series group. Owners are
        // the stored series rows whose episode paths intersect the
        // scanned paths (the row keyed by the first scanned path
        // included), plus per-file rows for the scanned paths. The
        // per-scan owner index registers every owner per path, so a
        // series row and a per-file row that share the first episode
        // path both come back from one lookup.
        let scanned_paths: HashSet<&str> = episodes.iter().map(|episode| episode.file.file_path.as_str()).collect();
        let scanned_keys: Vec<&str> = scanned_paths.iter().copied().collect();
        let mut owner_keys = scanned_keys.clone();
        owner_keys.push(series_file_path.as_str());
        let mut owner_rows: Vec<&MetadataCacheEntry> = path_owners
            .entries_for(&owner_keys)
            .into_iter()
            .filter(|entry| matches!(entry.metadata, MediaMetadata::Series(_)))
            .collect();
        owner_rows.sort_by(|left, right| left.uuid.cmp(&right.uuid));
        let per_file_rows: Vec<&MetadataCacheEntry> = path_owners
            .entries_for(&scanned_keys)
            .into_iter()
            .filter(|entry| !matches!(entry.metadata, MediaMetadata::Series(_)))
            .collect();

        // An owner row with episodes below a frozen root, or an owner
        // row already kept by a deferred merge in this scan (the
        // component pre-pass seeds the deferred set before any
        // write), stays as stored. A merge (or split across several
        // scanned groups) that touches any protected owner row also
        // defers: writing a
        // new series row while keeping the protected owner would leave
        // two series rows for the same consumed episode. The next scan
        // that consumes all involved kinds merges them and retires
        // obsolete rows after the replacement commits.
        let frozen_or_deferred = owner_rows
            .iter()
            .any(|owner| entry_under_any_root(owner, frozen_roots) || claims.deferred.contains(&owner.uuid));
        let writes_new_row_over_owners = owner_rows.len() > 1
            || owner_rows
                .iter()
                .any(|owner| claims.claimed.contains(&owner.uuid) || shared_series_owners.contains(&owner.uuid));
        let protected_merge = writes_new_row_over_owners
            && !force_rescan
            && owner_rows.iter().any(|owner| !self.video_not_protected_for_entry(owner));
        if frozen_or_deferred || protected_merge {
            for owner in &owner_rows {
                claims.deferred.insert(owner.uuid.clone());
            }
            if deferred_group_has_new_or_changed_episode(episodes, &owner_rows)
                || self.deferred_group_has_missing_episode(
                    &owner_rows,
                    series_discovery_paths,
                    frozen_roots,
                    force_rescan,
                )
            {
                claims.deferred_incomplete_groups += 1;
            }
            return Ok(ProcessAction::Unchanged);
        }

        // Stored episodes the scan did not see stay only in a
        // directory no input consumes this scan. A successful listing
        // that shows them absent drops them. Episodes below a frozen
        // root never reach this rebuild: the checks above keep the
        // stored row untouched instead.
        let mut retained_episodes: Vec<EpisodeMetadata> = Vec::new();
        for owner in &owner_rows {
            if let MediaMetadata::Series(series) = &owner.metadata {
                if let Some(stored_episodes) = &series.episodes {
                    for stored in stored_episodes {
                        if !stored.file_path.is_empty()
                            && !scanned_paths.contains(stored.file_path.as_str())
                            && !retained_episodes.iter().any(|retained| retained.file_path == stored.file_path)
                            && !force_rescan
                            && self.path_unconsumed(Path::new(&stored.file_path), false)
                        {
                            retained_episodes.push(stored.clone());
                        }
                    }
                }
            }
        }
        let retained_paths: HashSet<String> =
            retained_episodes.iter().map(|episode| episode.file_path.clone()).collect();

        // The canonical uuid is the single owner's uuid when no
        // other group claimed it in this scan; otherwise a fresh one
        // is allocated. Claiming happens before any write, so no two
        // groups write one uuid.
        let (canonical_uuid, canonical_row): (String, Option<&MetadataCacheEntry>) = if owner_rows.len() == 1 {
            let owner = owner_rows[0];
            let (uuid, reused) = claim_scan_uuid(claims, &owner.uuid, &series_file_path);
            (uuid, reused.then_some(owner))
        } else {
            (allocate_scan_uuid(claims, &series_file_path), None)
        };

        // Per-episode thumbnail and technical state carries forward
        // from every owner row when the series metadata rebuilds.
        let mut existing_ep_thumbs: HashMap<(u32, u32), (Option<String>, i64)> = HashMap::new();
        let mut existing_ep_technical: HashMap<String, (i64, Option<TechnicalMetadata>)> = HashMap::new();
        for owner in &owner_rows {
            if let MediaMetadata::Series(existing_series) = &owner.metadata {
                if let Some(stored_episodes) = &existing_series.episodes {
                    for ep in stored_episodes {
                        existing_ep_thumbs.insert((ep.season, ep.episode), (ep.thumbnail_id.clone(), ep.file_modified));
                        if !ep.file_path.is_empty() {
                            existing_ep_technical
                                .insert(ep.file_path.clone(), (ep.file_modified, ep.technical.clone()));
                        }
                    }
                }
            }
        }

        // The unchanged shortcut needs the canonical row to already
        // hold exactly the scanned episodes plus the retained ones
        // (paths and file identities), and no other owner row. A
        // protected per-file row of an unconsumed kind stays beside
        // the series and does not block the shortcut. A reclassify
        // root below any scanned episode skips it, so the series
        // re-derives under the current classification; the stored
        // rows stay until the rewritten series row stands.
        let reclassify = episodes
            .iter()
            .any(|episode| reaches_any_root_for_kind(Path::new(&episode.file.file_path), reclassify_roots, false));
        if !force_rescan && !reclassify {
            if let Some(canonical) = canonical_row {
                if owner_rows.len() == 1
                    && per_file_rows.iter().all(|row| !self.row_kind_consumed(row, force_rescan))
                    && series_row_matches_scan(canonical, episodes, &retained_episodes)
                {
                    debug!("File unchanged, skipping: {show_key}");
                    claims.confirmed.insert(canonical_uuid);
                    return Ok(ProcessAction::Unchanged);
                }
            }
        }

        let status = if canonical_row.is_some()
            || !owner_rows.is_empty()
            || per_file_rows.iter().any(|row| self.row_kind_consumed(row, force_rescan))
        {
            debug!("File modified, updating metadata: {show_key}");
            ProcessAction::Updated
        } else {
            debug!("New series, resolving metadata: {show_key}");
            ProcessAction::Added
        };
        let metadata = self.resolve_metadata(group).await?;
        let thumbnail_source = canonical_row.or_else(|| owner_rows.first().copied());
        let mut chache_entry = MetadataCacheEntry {
            uuid: canonical_uuid.clone(),
            file_path: series_file_path.clone(),
            file_size: 0,
            file_modified: 0,
            metadata,
            thumbnail_hash: thumbnail_source.and_then(|entry| entry.thumbnail_hash.clone()),
            thumbnail_mtime: thumbnail_source.and_then(|entry| entry.thumbnail_mtime),
        };

        if let (MediaMetadata::Series(ref mut series_metadata), MediaGroup::Series { episodes, .. }) =
            (&mut chache_entry.metadata, group)
        {
            {
                let series_episodes = series_metadata.episodes.get_or_insert_with(|| {
                    // No episode list from TMDB/NFO — synthesize stubs from scanned files
                    // so that file paths, sizes and timestamps get populated below.
                    episodes
                        .iter()
                        .map(|ep| EpisodeMetadata {
                            title: ep.metadata.title.clone(),
                            season: ep.season,
                            episode: ep.episode,
                            file_path: String::new(),
                            file_size: 0,
                            file_modified: 0,
                            ..EpisodeMetadata::default()
                        })
                        .collect()
                });

                // maybe we have the same episode as 2 different files
                let mut double_episodes = vec![];
                for episode in episodes {
                    let mut matched_existing_episode = false;
                    for series_episode in &mut *series_episodes {
                        if episode.episode == series_episode.episode && episode.season == series_episode.season {
                            matched_existing_episode = true;
                            let previous_file_modified = series_episode.file_modified;
                            if series_episode.file_path.is_empty() {
                                // Carry forward existing thumbnail state so we don't
                                // re-extract thumbnails that are already cached.
                                let prev_mtime = if let Some((ref existing_thumb_id, existing_mtime)) =
                                    existing_ep_thumbs.get(&(episode.season, episode.episode))
                                {
                                    series_episode.thumbnail_id.clone_from(existing_thumb_id);
                                    Some(*existing_mtime)
                                } else {
                                    None
                                };
                                series_episode.file_path.clone_from(&episode.file.file_path);
                                series_episode.file_modified = episode.file.modified_timestamp;
                                series_episode.file_size = episode.file.size_bytes;
                                self.update_episode_thumbnail(
                                    series_episode,
                                    &episode.file.file_path,
                                    episode.file.modified_timestamp,
                                    prev_mtime,
                                    can_extract_thumbnails,
                                )
                                .await;
                            } else {
                                let mut new_episode = series_episode.clone();
                                new_episode.file_path.clone_from(&episode.file.file_path);
                                new_episode.file_modified = episode.file.modified_timestamp;
                                new_episode.file_size = episode.file.size_bytes;
                                self.update_episode_thumbnail(
                                    &mut new_episode,
                                    &episode.file.file_path,
                                    episode.file.modified_timestamp,
                                    Some(previous_file_modified),
                                    can_extract_thumbnails,
                                )
                                .await;
                                double_episodes.push(new_episode);
                            }
                        }
                    }

                    if !matched_existing_episode {
                        let (thumbnail_id, previous_file_modified) = existing_ep_thumbs
                            .get(&(episode.season, episode.episode))
                            .map_or((None, None), |(existing_thumb_id, existing_mtime)| {
                                (existing_thumb_id.clone(), Some(*existing_mtime))
                            });
                        let mut new_episode = EpisodeMetadata {
                            title: episode.metadata.title.clone(),
                            season: episode.season,
                            episode: episode.episode,
                            file_path: episode.file.file_path.clone(),
                            file_modified: episode.file.modified_timestamp,
                            file_size: episode.file.size_bytes,
                            thumbnail_id,
                            ..EpisodeMetadata::default()
                        };
                        self.update_episode_thumbnail(
                            &mut new_episode,
                            &episode.file.file_path,
                            episode.file.modified_timestamp,
                            previous_file_modified,
                            can_extract_thumbnails,
                        )
                        .await;
                        double_episodes.push(new_episode);
                    }
                }
                if !double_episodes.is_empty() {
                    series_episodes.append(&mut double_episodes);
                    series_episodes.sort_by_key(|episode| (episode.season, episode.episode));
                }
                if !retained_episodes.is_empty() {
                    for retained in retained_episodes {
                        if !series_episodes.iter().any(|episode| episode.file_path == retained.file_path) {
                            series_episodes.push(retained);
                        }
                    }
                    series_episodes.sort_by_key(|episode| (episode.season, episode.episode));
                }
                // File-backed episodes the scan did not see and no
                // unconsumed directory retains are absent: drop them.
                // Fileless resolver episodes stay.
                series_episodes.retain(|episode| {
                    episode.file_path.is_empty()
                        || scanned_paths.contains(episode.file_path.as_str())
                        || retained_paths.contains(&episode.file_path)
                });
            }
            self.enrich_series_episode_metadata_with_ffprobe(series_metadata, &existing_ep_technical, can_probe).await;
            let episode_count = series_metadata.episodes.as_ref().map_or(0, Vec::len);
            series_metadata.number_of_episodes = u32::try_from(episode_count).unwrap_or(0);
            if series_metadata.number_of_seasons == 0 {
                let season_count =
                    series_metadata.episodes.as_ref().map_or(0, |series_episodes| unique_season_count(series_episodes));
                series_metadata.number_of_seasons = season_count;
            }
        }

        if let MediaGroup::Series { episodes, .. } = group {
            if let Some(first_ep) = episodes.first() {
                self.extract_thumbnail_if_needed(
                    &mut chache_entry,
                    &first_ep.file.file_path,
                    first_ep.file.modified_timestamp,
                    can_extract_thumbnails,
                )
                .await;
            }
        }

        self.storage.store(&chache_entry).await?;
        self.write_metadata_files(&chache_entry).await?;

        // The written row carries every episode, retained ones
        // included. Only now delete the other owner rows and the
        // per-file rows for the scanned paths, so a failed write
        // deletes nothing and no row goes while its retained
        // episodes are unaccounted for. A row another group already
        // confirmed in this scan stays, as does a row whose kind
        // this scan does not consume: it keeps its stored state
        // beside the series until a scan consumes its kind. A
        // failed delete leaves the row in place and counts as a
        // scan error, so the scan does not look complete; the next
        // scan sees the same owners (the unchanged shortcut needs
        // no deletable other owner) and retries.
        let mut superseded: Vec<String> = owner_rows
            .iter()
            .filter(|owner| {
                owner.uuid != canonical_uuid
                    && !claims.confirmed.contains(&owner.uuid)
                    && (force_rescan || self.video_not_protected_for_entry(owner))
            })
            .map(|owner| owner.uuid.clone())
            .collect();
        superseded.extend(
            per_file_rows
                .iter()
                .filter(|row| {
                    row.uuid != canonical_uuid
                        && !claims.confirmed.contains(&row.uuid)
                        && self.row_kind_consumed(row, force_rescan)
                })
                .map(|row| row.uuid.clone()),
        );
        superseded.sort();
        superseded.dedup();
        claims.confirmed.insert(canonical_uuid);
        for uuid in superseded {
            claims.superseded_attempted.insert(uuid.clone());
            match self.storage.delete_by_uuid(&uuid).await {
                Ok(()) => {
                    claims.deleted.insert(uuid);
                }
                Err(err) => {
                    error!("Failed to delete superseded catalog entry {uuid}: {err}");
                    claims.superseded_delete_failures.push(uuid);
                }
            }
        }
        Ok(status)
    }
}

/// Whether a stored series row already holds exactly the scanned
/// episodes plus the retained ones, by path and file identity
/// (size and modified time). Fileless stored episodes do not count.
fn series_row_matches_scan(
    stored: &MetadataCacheEntry,
    episodes: &[SeriesEpisodeFile],
    retained: &[EpisodeMetadata],
) -> bool {
    let MediaMetadata::Series(series) = &stored.metadata else {
        return false;
    };
    let Some(stored_episodes) = series.episodes.as_ref() else {
        return false;
    };
    let mut stored_ids: Vec<(&str, u64, i64)> = stored_episodes
        .iter()
        .filter(|episode| !episode.file_path.is_empty())
        .map(|episode| (episode.file_path.as_str(), episode.file_size, episode.file_modified))
        .collect();
    let mut target_ids: Vec<(&str, u64, i64)> = episodes
        .iter()
        .map(|episode| (episode.file.file_path.as_str(), episode.file.size_bytes, episode.file.modified_timestamp))
        .chain(retained.iter().map(|episode| (episode.file_path.as_str(), episode.file_size, episode.file_modified)))
        .collect();
    stored_ids.sort_unstable();
    target_ids.sort_unstable();
    stored_ids == target_ids
}

pub(super) fn unique_season_count(episodes: &[EpisodeMetadata]) -> u32 {
    let mut seasons: Vec<u32> = episodes.iter().map(|episode| episode.season).collect();
    seasons.sort_unstable();
    seasons.dedup();
    u32::try_from(seasons.len()).unwrap_or(0)
}
