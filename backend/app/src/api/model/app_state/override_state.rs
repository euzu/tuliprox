//! Process-wide access to the manual override files and to the applied-revision store.
//!
//! Both have to exist exactly once per process: the repository holds the per-file locks that
//! serialize the read-modify-write cycles of concurrent saves, and the status store caches the
//! applied revisions in memory. They are created lazily by the first request that needs them, so
//! a deployment without override files pays nothing.
//!
//! The directory of the repository derives from the configuration path and the directory of the
//! status document from the storage path; both are fixed for the lifetime of the process, which
//! is what makes a single cached instance correct.

use super::{
    hidden_overlay::{HiddenOverlayCache, HiddenOverlayKey},
    AppState,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, RwLock},
};
use tuliprox_core::utils::resolve_override_dir;
use tuliprox_repository::{OverrideRepository, OverrideStatusStore};

/// The override repository and status store of this process.
#[derive(Default)]
pub struct OverrideState {
    repository: OnceLock<Arc<OverrideRepository>>,
    status: RwLock<Option<(PathBuf, Arc<OverrideStatusStore>)>>,
    hidden_cache: Mutex<HiddenOverlayCache>,
    hidden_gates: Mutex<HashMap<HiddenOverlayKey, Arc<tokio::sync::Mutex<()>>>>,
}

impl OverrideState {
    /// The cache of resolved hidden overlay rows, shared by every request.
    pub fn hidden_cache(&self) -> &Mutex<HiddenOverlayCache> { &self.hidden_cache }

    /// The shared gate of one hidden overlay key, created on first use.
    /// An entry exists only while a resolve of the key runs or waiters
    /// hold the gate; the resolver removes it before releasing the gate.
    pub fn hidden_gate(&self, key: HiddenOverlayKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.hidden_gates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(gates.entry(key).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))))
    }

    /// Removes the gate of `key` from the map when it is still the
    /// mapped gate and no other caller holds it, so later resolves of
    /// the key register a fresh one. A waiter that already fetched
    /// this gate keeps resolving on it: removing the mapping while a
    /// waiter holds or awaits the gate would let a new request create
    /// a second gate and scan the same input concurrently. The strong
    /// count is map reference plus the releasing caller's reference;
    /// any waiter adds one more.
    pub fn release_hidden_gate(&self, key: &HiddenOverlayKey, gate: &Arc<tokio::sync::Mutex<()>>) {
        let mut gates = self.hidden_gates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if gates.get(key).is_some_and(|mapped| Arc::ptr_eq(mapped, gate)) && Arc::strong_count(gate) <= 2 {
            gates.remove(key);
        }
    }

    /// The repository of `override_dir`, created on first use.
    pub fn repository(&self, override_dir: PathBuf) -> Arc<OverrideRepository> {
        Arc::clone(self.repository.get_or_init(|| Arc::new(OverrideRepository::new(override_dir))))
    }

    /// The status store of `storage_dir`, created on first use.
    /// Rebuilt when the resolved path changes.
    pub fn status(&self, storage_dir: PathBuf) -> Arc<OverrideStatusStore> {
        if let Ok(guard) = self.status.read() {
            if let Some((ref cached_dir, ref store)) = *guard {
                if *cached_dir == storage_dir {
                    return Arc::clone(store);
                }
            }
        }
        let mut guard = match self.status.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((ref cached_dir, ref store)) = *guard {
            if *cached_dir == storage_dir {
                return Arc::clone(store);
            }
        }
        let store = Arc::new(OverrideStatusStore::new(storage_dir.clone()));
        *guard = Some((storage_dir, Arc::clone(&store)));
        store
    }
}

impl AppState {
    /// The override file repository every request shares, so its per-file locks hold.
    pub fn override_repository(&self) -> Arc<OverrideRepository> {
        let paths = self.app_config.paths.load();
        self.overrides.repository(resolve_override_dir(&paths.config_path))
    }

    /// The store recording which override revisions the last successful runs applied.
    pub fn override_status_store(&self) -> Arc<OverrideStatusStore> {
        self.overrides.status(self.app_config.resolve_storage_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_override_status_rebuilds_on_path_change() {
        let state = OverrideState::default();
        let dir1 = PathBuf::from("/tmp/storage1");
        let dir2 = PathBuf::from("/tmp/storage2");

        let store1 = state.status(dir1.clone());
        let store1_cached = state.status(dir1);
        assert!(Arc::ptr_eq(&store1, &store1_cached));

        let store2 = state.status(dir2);
        assert!(!Arc::ptr_eq(&store1, &store2));
    }
}
