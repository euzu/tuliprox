use super::{
    db::{load_playlist_full, load_playlist_headers},
    lock, state_stem,
    store::UserEntry,
    DiskUserListing, PlaylistData, PlaylistHeaderInfo, SubsonicUserState, UserStateError, DISK_LISTING_TTL,
};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::SystemTime,
};

/// One parsed disk listing kept for reuse inside its TTL.
pub(super) type DiskListingCache = Mutex<Option<(tokio::time::Instant, Arc<Vec<DiskUserListing>>)>>;

/// One injected disk listing in tests.
#[cfg(test)]
pub(super) type TestDiskListing = Mutex<Option<Vec<DiskUserListing>>>;

/// Most user files the disk listing cache holds. One entry per
/// file in least-recently-used order; the 257th file drops the
/// oldest, so listing memory stays bounded by file count.
pub const MAX_DISK_LISTING_FILES: usize = 256;

pub(super) struct CachedDiskSnapshot {
    pub(super) modified: SystemTime,
    pub(super) len: u64,
    pub(super) headers: Arc<Vec<PlaylistHeaderInfo>>,
}

/// The header cache of the disk listing: one entry per user file,
/// oldest first. A hit moves its file to the back; an insert past
/// the bound drops the front.
#[derive(Default)]
pub(super) struct DiskHeaderCache {
    pub(super) by_path: HashMap<PathBuf, CachedDiskSnapshot>,
    order: VecDeque<PathBuf>,
    /// Bumped by every remove, eviction and shrink, so a scan
    /// that read its files before one of those never inserts
    /// the stale headers it captured.
    generation: u64,
}

impl DiskHeaderCache {
    pub(super) fn get(&mut self, path: &Path, modified: SystemTime, len: u64) -> Option<Arc<Vec<PlaylistHeaderInfo>>> {
        let cached = self.by_path.get(path)?;
        if cached.modified != modified || cached.len != len {
            return None;
        }
        let headers = Arc::clone(&cached.headers);
        if let Some(position) = self.order.iter().position(|seen| seen == path) {
            if let Some(seen) = self.order.remove(position) {
                self.order.push_back(seen);
            }
        }
        Some(headers)
    }

    pub(super) fn generation(&self) -> u64 { self.generation }

    /// Inserts one snapshot only while the cache generation still
    /// equals the one captured before the scan read its files.
    /// A flush, unload or eviction since the capture bumped the
    /// generation, and the captured headers stay out.
    pub(super) fn insert_fenced(&mut self, generation: u64, path: PathBuf, snapshot: CachedDiskSnapshot) -> bool {
        if self.generation != generation {
            return false;
        }
        if self.by_path.insert(path.clone(), snapshot).is_none() {
            self.order.push_back(path);
        } else if let Some(position) = self.order.iter().position(|seen| *seen == path) {
            let path = self.order.remove(position).unwrap_or(path);
            self.order.push_back(path);
        }
        while self.by_path.len() > MAX_DISK_LISTING_FILES {
            let Some(oldest) = self.order.pop_front() else { break };
            self.by_path.remove(&oldest);
            self.generation = self.generation.wrapping_add(1);
        }
        true
    }

    pub(super) fn remove(&mut self, path: &Path) {
        self.by_path.remove(path);
        self.order.retain(|seen| seen != path);
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn retain_seen(&mut self, seen: &std::collections::HashSet<PathBuf>) {
        let before = self.by_path.len();
        self.by_path.retain(|path, _| seen.contains(path));
        self.order.retain(|path| seen.contains(path));
        if self.by_path.len() != before {
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

/// One unloaded state database found by a disk listing pass,
/// before its cached parse is checked.
pub(super) struct DiskCandidate {
    path: PathBuf,
    username: String,
    pub(super) modified: SystemTime,
    pub(super) len: u64,
}

impl SubsonicUserState {
    /// Clears the cached disk listing and fences every scan that
    /// started before the clear. The generation bump and the clear
    /// share the cache lock with the store of a finished scan, so a
    /// stale scan never lands in the cache.
    pub(super) fn invalidate_disk_listing(&self) {
        Self::clear_disk_listing(&self.disk_listing_cache, &self.disk_listing_generation);
    }

    /// Clears one cached disk listing and fences every scan that
    /// started before the clear. The debounced flush runs without
    /// the store, so it shares this helper over the cloned cache
    /// handles.
    pub(super) fn clear_disk_listing(cache: &DiskListingCache, generation: &AtomicU64) {
        let mut cached = lock(cache);
        *cached = None;
        generation.fetch_add(1, Ordering::SeqCst);
    }

    /// How many user state files this store read from disk.
    pub fn disk_read_count(&self) -> u64 { self.disk_reads.load(Ordering::SeqCst) }

    /// The playlist headers found on disk, by the current username
    /// of the configured account behind each file key. Accounts
    /// that never touched this process still show up here, so
    /// public playlists survive a restart. Files whose key belongs
    /// to no configured account (or to a blocked colliding key)
    /// stay out, and while the account list has not loaded nothing
    /// shows up at all. Users already loaded in memory skip the
    /// disk pass, and other files reuse their cached headers while
    /// mtime and length stay unchanged. No entry record is read:
    /// a caller that needs one playlist's entries reads them from
    /// that user's file on demand.
    pub async fn disk_snapshots(&self) -> Vec<DiskUserListing> {
        // Captured before the scan reads any file: a flush,
        // unload or eviction after this point fences the inserts
        // of the headers this scan captured.
        let cache_generation = lock(&self.disk_cache).generation();
        let usernames_by_stem: HashMap<String, String> = {
            let accounts = lock(&self.accounts);
            if !accounts.loaded {
                return Vec::new();
            }
            accounts
                .by_key
                .iter()
                .filter(|(key, _)| !accounts.blocked.contains_key(*key))
                .map(|(key, username)| (state_stem(key), username.clone()))
                .collect()
        };
        let loaded_paths: std::collections::HashSet<PathBuf> = {
            let users = lock(&self.users);
            users
                .iter()
                .filter(|(_, entry)| entry.loaded.load(Ordering::SeqCst))
                .map(|(key, _)| self.user_path(key))
                .collect()
        };
        let dir = self.storage_dir.join("subsonic").join("users");
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else { return Vec::new() };
        // One candidate per unloaded database file on disk. The
        // directory pass itself stays async; only the database
        // reads below block, and they share one blocking task.
        let mut candidates: Vec<DiskCandidate> = Vec::new();
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    log::warn!("could not list user state dir {}: {err}", dir.display());
                    break;
                }
            };
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "db") || loaded_paths.contains(&path) {
                continue;
            }
            let Some(stem) = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()) else { continue };
            let Some(username) = usernames_by_stem.get(&stem) else { continue };
            let Ok(metadata) = entry.metadata().await else { continue };
            candidates.push(DiskCandidate {
                path,
                username: username.clone(),
                modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                len: metadata.len(),
            });
        }
        let mut result = Vec::new();
        let mut seen_paths = std::collections::HashSet::new();
        let mut to_load: Vec<DiskCandidate> = Vec::new();
        for candidate in candidates {
            let cached_hit = lock(&self.disk_cache).get(&candidate.path, candidate.modified, candidate.len);
            if let Some(headers) = cached_hit {
                seen_paths.insert(candidate.path.clone());
                result.push(DiskUserListing { username: candidate.username, playlists: (*headers).clone() });
                continue;
            }
            to_load.push(candidate);
        }
        self.load_disk_candidates(&dir, to_load, &mut result, &mut seen_paths, cache_generation).await;
        lock(&self.disk_cache).retain_seen(&seen_paths);
        result.sort_by(|a, b| a.username.cmp(&b.username));
        result
    }

    /// Reads the playlist headers of the candidate databases that
    /// missed the listing cache and folds them into the result and
    /// the cache. Opening each database, replaying its log and
    /// reading its header records blocks on disk, so the whole
    /// pass runs as one task on the blocking pool, not per file.
    async fn load_disk_candidates(
        &self,
        dir: &Path,
        to_load: Vec<DiskCandidate>,
        result: &mut Vec<DiskUserListing>,
        seen_paths: &mut std::collections::HashSet<PathBuf>,
        cache_generation: u64,
    ) {
        if to_load.is_empty() {
            return;
        }
        self.disk_reads.fetch_add(u64::try_from(to_load.len()).unwrap_or(u64::MAX), Ordering::SeqCst);
        let paths: Vec<PathBuf> = to_load.iter().map(|candidate| candidate.path.clone()).collect();
        let loaded = tokio::task::spawn_blocking(move || {
            paths.iter().map(|path| (path.clone(), load_playlist_headers(path))).collect::<Vec<_>>()
        })
        .await;
        match loaded {
            Ok(results) if results.len() == to_load.len() => {
                for (candidate, (_, read)) in to_load.into_iter().zip(results) {
                    match read {
                        Ok(Some(headers)) => {
                            seen_paths.insert(candidate.path.clone());
                            let infos: Vec<PlaylistHeaderInfo> =
                                headers.iter().map(PlaylistHeaderInfo::from_header).collect();
                            lock(&self.disk_cache).insert_fenced(
                                cache_generation,
                                candidate.path.clone(),
                                CachedDiskSnapshot {
                                    modified: candidate.modified,
                                    len: candidate.len,
                                    headers: Arc::new(infos.clone()),
                                },
                            );
                            result.push(DiskUserListing { username: candidate.username, playlists: infos });
                        }
                        Ok(None) => {}
                        Err(err) => {
                            log::warn!(
                                "Subsonic user state {} is unreadable: {err}. Skipping.",
                                candidate.path.display()
                            );
                        }
                    }
                }
            }
            Ok(_) => log::warn!("Subsonic user state listing in {} returned no reads. Skipping.", dir.display()),
            Err(err) => log::warn!("Subsonic user state listing in {} failed: {err}. Skipping.", dir.display()),
        }
    }

    /// The disk listing, reused while it is younger than the listing
    /// TTL. A lookup for an unknown playlist id must not rescan the
    /// state directory on every request. An accounts sync during a
    /// scan fences the scan result: it neither lands in the cache nor
    /// goes back to this caller; the call scans again.
    pub async fn disk_snapshots_cached(&self) -> Vec<DiskUserListing> {
        self.disk_listing_shared().await.as_ref().clone()
    }

    /// The cached disk listing as a shared handle, so a caller can
    /// project headers out of it without cloning every listing.
    async fn disk_listing_shared(&self) -> Arc<Vec<DiskUserListing>> {
        loop {
            #[cfg(test)]
            if let Some(listing) = lock(&self.test_disk_listing).clone() {
                return Arc::new(listing);
            }
            {
                let cache = lock(&self.disk_listing_cache);
                if let Some((cached_at, listing)) = cache.as_ref() {
                    if cached_at.elapsed() < DISK_LISTING_TTL {
                        return Arc::clone(listing);
                    }
                }
            }
            let generation = self.disk_listing_generation.load(Ordering::SeqCst);
            let listing = Arc::new(self.disk_snapshots().await);
            // The generation check and the store share the cache
            // lock with the clear in `invalidate_disk_listing`, so
            // a scan from before an accounts sync can never slip
            // its stale listing into the cache.
            let mut cache = lock(&self.disk_listing_cache);
            if self.disk_listing_generation.load(Ordering::SeqCst) == generation {
                *cache = Some((tokio::time::Instant::now(), Arc::clone(&listing)));
                return listing;
            }
        }
    }

    /// One playlist of the disk listing by id, with its entries
    /// range-read from the owner's file. The listing decides which
    /// owner holds the id; only that playlist's entry records are
    /// read.
    pub async fn disk_playlist(&self, playlist_id: &str) -> Option<(String, PlaylistData)> {
        let listing = self.disk_listing_shared().await;
        let owner = listing
            .iter()
            .find(|listing| listing.playlists.iter().any(|header| header.id == playlist_id))
            .map(|listing| listing.username.clone())?;
        let key = self.key_for_username(&owner)?;
        // A loaded owner serves its in-memory state only: its
        // disk copy can lag the latest commit. The check repeats
        // after the read, so an owner that loaded meanwhile
        // never serves the copy read here.
        if self.is_loaded(&key) {
            return None;
        }
        let path = self.user_path(&key);
        let playlist_id = playlist_id.to_string();
        let loaded = tokio::task::spawn_blocking(move || load_playlist_full(&path, &playlist_id)).await;
        match loaded {
            Ok(Ok(Some(playlist))) if !self.is_loaded(&key) => Some((owner, playlist)),
            Ok(Ok(Some(_) | None)) => None,
            Ok(Err(err)) => {
                log::warn!("Subsonic user state playlist read failed: {err}. Skipping.");
                None
            }
            Err(err) => {
                log::warn!("Subsonic user state playlist read failed: {err}. Skipping.");
                None
            }
        }
    }

    /// One public playlist of another owner. The disk read declines
    /// when the owner loads meanwhile; the loaded state answers then.
    pub async fn public_playlist_of(&self, owner: &str, playlist_id: &str) -> Option<PlaylistData> {
        if let Some((found_owner, playlist)) = self.disk_playlist(playlist_id).await {
            return (found_owner == owner && playlist.public).then_some(playlist);
        }
        let key = self.key_for_username(owner)?;
        if !self.is_loaded(&key) {
            return None;
        }
        self.playlist_by_id(&key, playlist_id).await.ok().flatten().filter(|playlist| playlist.public)
    }

    /// The one playlist of one key with the given id, cloned under
    /// its lock. `None` when the key holds no such playlist.
    pub async fn playlist_by_id(&self, key: &str, playlist_id: &str) -> Result<Option<PlaylistData>, UserStateError> {
        self.read(key, |data| data.playlists.iter().find(|playlist| playlist.id == playlist_id).cloned()).await
    }

    /// Test helper: installs a listing that every cached read
    /// returns until the test ends, so a handler reads a snapshot
    /// taken before an owner loaded. The listing never expires on
    /// the TTL clock, so no rescan can mask the use-time filter.
    #[cfg(test)]
    pub(crate) fn inject_disk_listing_for_test(&self, listing: Vec<DiskUserListing>) {
        *lock(&self.test_disk_listing) = Some(listing);
    }

    /// The owner and playlist of one id, searched in the loaded
    /// states only. Only the matching playlist is cloned.
    pub fn find_playlist_owner(&self, playlist_id: &str) -> Option<(String, PlaylistData)> {
        let entries: Vec<(String, Arc<UserEntry>)> = {
            let users = lock(&self.users);
            users.iter().map(|(key, entry)| (key.clone(), Arc::clone(entry))).collect()
        };
        for (key, entry) in entries {
            if !entry.loaded.load(Ordering::SeqCst) || entry.retired.load(Ordering::SeqCst) {
                continue;
            }
            let Some(username) = self.username_for_key(&key) else { continue };
            let data = lock(&entry.data);
            if let Some(playlist) = data.playlists.iter().find(|playlist| playlist.id == playlist_id) {
                return Some((username, playlist.clone()));
            }
        }
        None
    }
}
