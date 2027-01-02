use super::{
    classification::{entry_under_any_root, path_reaches_any_root, RootReach},
    LibraryProcessor,
};
use crate::library::{
    metadata::{MediaMetadata, MetadataCacheEntry},
    scanner::SeriesEpisodeFile,
    MediaGroup,
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Uuids claimed, confirmed, deferred and deleted in one scan. A uuid
/// enters `claimed` when a group takes it for its row, `confirmed` once
/// the row is stored or found unchanged, `deferred` when a series merge
/// or split waits for a protected owner row, and `deleted` after a
/// reconcile delete succeeds. No two groups in one scan claim the same
/// uuid. A failed superseded delete adds its uuid to
/// `superseded_delete_failures`, which the scan drains into its error
/// count and the incomplete-root set per group. Every superseded delete
/// attempt lands in `superseded_attempted`, so the orphan cleanup does
/// not retry it in the same scan. A deferred series group that holds
/// a new or changed episode, or a stored episode the scan did not
/// discover in a consumed, unfrozen root, adds one to
/// `deferred_incomplete_groups`, which the scan drains into its error
/// count per group.
#[derive(Debug, Default)]
pub(super) struct ScanUuidClaims {
    pub(super) claimed: HashSet<String>,
    pub(super) confirmed: HashSet<String>,
    pub(super) deferred: HashSet<String>,
    pub(super) deleted: HashSet<String>,
    pub(super) superseded_attempted: HashSet<String>,
    pub(super) superseded_delete_failures: Vec<String>,
    pub(super) deferred_incomplete_groups: usize,
}

/// Derives a stable uuid from a key. Only the allocation fallback
/// uses it, when the normally derived uuid is already claimed.
pub(super) fn stable_scan_uuid(key: &str) -> String {
    let hash = blake3::hash(key.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

/// Allocates the normally derived uuid, or a distinct stable one
/// derived from `stable_key` when that uuid is already claimed.
pub(super) fn allocate_scan_uuid(claims: &mut ScanUuidClaims, stable_key: &str) -> String {
    let candidate = MetadataCacheEntry::generate_uuid();
    let uuid = if claims.claimed.contains(&candidate) {
        let mut attempt = 0_u32;
        loop {
            let derived = stable_scan_uuid(&format!("{stable_key}:{attempt}"));
            if !claims.claimed.contains(&derived) {
                break derived;
            }
            attempt = attempt.wrapping_add(1);
        }
    } else {
        candidate
    };
    claims.claimed.insert(uuid.clone());
    uuid
}

/// Claims `preferred` for this scan. Returns the uuid to write and
/// whether `preferred` itself was free to reuse.
pub(super) fn claim_scan_uuid(claims: &mut ScanUuidClaims, preferred: &str, stable_key: &str) -> (String, bool) {
    if !claims.claimed.contains(preferred) {
        claims.claimed.insert(preferred.to_string());
        return (preferred.to_string(), true);
    }
    (allocate_scan_uuid(claims, stable_key), false)
}

/// Path -> snapshot positions, built once per scan. A series row
/// registers under its own file path and every stored episode path;
/// a per-file row registers under its file path. Every owner of a
/// path stays registered, so a series group reads its owner rows
/// and per-file rows from here instead of walking the snapshot.
pub(super) struct PathOwnerIndex<'a> {
    entries: &'a [MetadataCacheEntry],
    by_path: HashMap<&'a str, Vec<usize>>,
}

impl<'a> PathOwnerIndex<'a> {
    pub(super) fn build(entries: &'a [MetadataCacheEntry]) -> Self {
        let mut by_path: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            by_path.entry(entry.file_path.as_str()).or_default().push(index);
            if let MediaMetadata::Series(series) = &entry.metadata {
                if let Some(episodes) = &series.episodes {
                    for episode in episodes {
                        by_path.entry(episode.file_path.as_str()).or_default().push(index);
                    }
                }
            }
        }
        Self { entries, by_path }
    }

    /// The entries registered under any of `keys`, each once, in
    /// snapshot order.
    pub(super) fn entries_for(&self, keys: &[&str]) -> Vec<&'a MetadataCacheEntry> {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut positions: Vec<usize> = Vec::new();
        for key in keys {
            if let Some(found) = self.by_path.get(key) {
                for position in found {
                    if seen.insert(*position) {
                        positions.push(*position);
                    }
                }
            }
        }
        positions.sort_unstable();
        positions.into_iter().map(|position| &self.entries[position]).collect()
    }
}

/// The stored row a scanned file continues when several rows share
/// its path: the row of the kind the scan builds for the path wins,
/// so a track row beside a retained series row is continued instead
/// of replaced by a fresh row on every scan. Without a row of that
/// kind, a per-file row of another kind is the candidate for
/// continuing in place (reclassification); the caller decides by
/// consumption whether it continues or a replacement row writes
/// beside it. A series row is the last resort.
fn preferred_existing(rows: &[MetadataCacheEntry], want_music: bool) -> Option<&MetadataCacheEntry> {
    let kind_matches = rows.iter().find(|entry| {
        matches!((&entry.metadata, want_music), (MediaMetadata::Music(_), true) | (MediaMetadata::Movie(_), false))
    });
    kind_matches
        .or_else(|| rows.iter().find(|entry| !matches!(entry.metadata, MediaMetadata::Series(_))))
        .or_else(|| rows.first())
}

/// The stored rows of one file path, picked for the kind the
/// current classification builds for the path.
pub(super) fn existing_for_path<'a>(
    existing_map: &'a HashMap<String, Vec<MetadataCacheEntry>>,
    path: &str,
    want_music: bool,
) -> Option<&'a MetadataCacheEntry> {
    existing_map.get(path).and_then(|rows| preferred_existing(rows, want_music))
}

/// Primary file path of a scanned series group: the first non-empty
/// episode path, or the rendered show key when none exists.
pub(super) fn primary_series_file_path(
    show_key: &super::super::scanner::SeriesKey,
    episodes: &[SeriesEpisodeFile],
) -> String {
    episodes
        .iter()
        .find_map(|episode| if episode.file.file_path.is_empty() { None } else { Some(episode.file.file_path.clone()) })
        .unwrap_or_else(|| show_key.to_string())
}

/// Stored series owner uuids that more than one scanned series group
/// touches in this scan. Reconciling any of those groups while the
/// owner is protected would either rewrite it for one group or write
/// a second series row for the other.
pub(super) fn shared_series_owner_uuids(
    media_groups: &[MediaGroup],
    path_owners: &PathOwnerIndex<'_>,
) -> HashSet<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for group in media_groups {
        for entry in series_owner_rows(group, path_owners) {
            *counts.entry(entry.uuid.as_str()).or_insert(0) += 1;
        }
    }
    counts.into_iter().filter(|&(_, count)| count > 1).map(|(uuid, _)| uuid.to_string()).collect()
}

/// The stored series owner rows one scanned series group touches:
/// the rows registered under its episode paths and its primary path.
pub(super) fn series_owner_rows<'a>(
    group: &MediaGroup,
    path_owners: &PathOwnerIndex<'a>,
) -> Vec<&'a MetadataCacheEntry> {
    let MediaGroup::Series { show_key, episodes } = group else {
        return Vec::new();
    };
    let series_file_path = primary_series_file_path(show_key, episodes);
    let mut owner_keys: Vec<&str> = episodes.iter().map(|episode| episode.file.file_path.as_str()).collect();
    owner_keys.push(series_file_path.as_str());
    path_owners
        .entries_for(&owner_keys)
        .into_iter()
        .filter(|entry| matches!(entry.metadata, MediaMetadata::Series(_)))
        .collect()
}

/// Whether a deferred series group holds an episode the stored
/// owner rows do not hold yet, or hold under a different file
/// identity (path, size and modification time). Such a group did
/// not store everything it scanned, so the scan reads incomplete.
pub(super) fn deferred_group_has_new_or_changed_episode(
    episodes: &[SeriesEpisodeFile],
    owner_rows: &[&MetadataCacheEntry],
) -> bool {
    episodes.iter().any(|episode| {
        let stored = owner_rows
            .iter()
            .filter_map(|owner| match &owner.metadata {
                MediaMetadata::Series(series) => series.episodes.as_ref(),
                MediaMetadata::Movie(_) | MediaMetadata::Music(_) => None,
            })
            .flatten()
            .find(|stored| stored.file_path == episode.file.file_path);
        match stored {
            None => true,
            Some(stored) => {
                stored.file_size != episode.file.size_bytes || stored.file_modified != episode.file.modified_timestamp
            }
        }
    })
}

impl LibraryProcessor {
    /// The owner uuids of every protected series component in this
    /// scan, computed before any series group writes. Scanned series
    /// groups and their stored owner rows form connected components
    /// (groups linked when they touch a common owner row). A
    /// component defers as a whole when any of its owners is
    /// protected: the owner lies below a frozen root, a group of the
    /// component scans an episode below a frozen root, or - when the
    /// component would write a new row over its owners (several
    /// groups, or one group with several owners) - an owner kind
    /// stays unconsumed. A single group with a single owner keeps
    /// the retained-episode reconcile, protected episodes included.
    /// Seeding these uuids into the deferred set makes the result
    /// independent of group order: no group of a protected component
    /// overwrites a shared owner before another group defers.
    pub(super) fn deferred_series_component_owners(
        &self,
        media_groups: &[MediaGroup],
        path_owners: &PathOwnerIndex<'_>,
        frozen_roots: &[RootReach],
        force_rescan: bool,
    ) -> HashSet<String> {
        let mut group_owners: Vec<Vec<String>> = Vec::new();
        let mut group_frozen: Vec<bool> = Vec::new();
        let mut owner_groups: HashMap<String, Vec<usize>> = HashMap::new();
        let mut owner_entry: HashMap<String, &MetadataCacheEntry> = HashMap::new();
        for group in media_groups {
            let MediaGroup::Series { episodes, .. } = group else { continue };
            let group_index = group_owners.len();
            let owners = series_owner_rows(group, path_owners);
            let mut uuids: Vec<String> = Vec::new();
            for owner in owners {
                if !uuids.contains(&owner.uuid) {
                    uuids.push(owner.uuid.clone());
                }
                owner_groups.entry(owner.uuid.clone()).or_default().push(group_index);
                owner_entry.entry(owner.uuid.clone()).or_insert(owner);
            }
            group_frozen
                .push(episodes.iter().any(|episode| path_reaches_any_root(&episode.file.file_path, frozen_roots)));
            group_owners.push(uuids);
        }

        let mut deferred: HashSet<String> = HashSet::new();
        let mut visited = vec![false; group_owners.len()];
        for start in 0..group_owners.len() {
            if visited[start] {
                continue;
            }
            let mut component_groups: Vec<usize> = Vec::new();
            let mut component_owners: HashSet<String> = HashSet::new();
            let mut stack = vec![start];
            visited[start] = true;
            while let Some(group_index) = stack.pop() {
                component_groups.push(group_index);
                for uuid in &group_owners[group_index] {
                    component_owners.insert(uuid.clone());
                    if let Some(others) = owner_groups.get(uuid) {
                        for other in others {
                            if !visited[*other] {
                                visited[*other] = true;
                                stack.push(*other);
                            }
                        }
                    }
                }
            }
            let merge_like = component_groups.len() > 1
                || component_groups.iter().any(|group_index| group_owners[*group_index].len() > 1);
            let component_frozen = component_groups.iter().any(|group_index| group_frozen[*group_index]);
            let protected = component_frozen
                || component_owners.iter().any(|uuid| {
                    owner_entry.get(uuid).is_some_and(|owner| {
                        entry_under_any_root(owner, frozen_roots)
                            || (merge_like && !force_rescan && !self.video_not_protected_for_entry(owner))
                    })
                });
            if protected {
                deferred.extend(component_owners);
            }
        }
        deferred
    }
}
