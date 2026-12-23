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
use tuliprox_repository::{ChannelOrderRepository, OverrideRepository, OverrideStatusStore};

/// The override repository and status store of this process.
#[derive(Default)]
pub struct OverrideState {
    repository: OnceLock<Arc<OverrideRepository>>,
    channel_order_repository: OnceLock<Arc<ChannelOrderRepository>>,
    status: RwLock<Option<(PathBuf, Arc<OverrideStatusStore>)>>,
    hidden_cache: Mutex<HiddenOverlayCache>,
    hidden_gates: Arc<Mutex<HashMap<HiddenOverlayKey, HiddenGateEntry>>>,
}

struct HiddenGateEntry {
    gate: Arc<tokio::sync::Mutex<()>>,
    registrations: usize,
}

/// One caller's hold on a hidden-overlay gate. While any
/// registration of a key lives, the map keeps the key on that gate,
/// so a waiter can never be split onto a second gate. Dropping the
/// last registration removes the entry, including when the owning
/// request was canceled before it could release explicitly.
pub struct HiddenGateRegistration {
    gates: Arc<Mutex<HashMap<HiddenOverlayKey, HiddenGateEntry>>>,
    key: HiddenOverlayKey,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl HiddenGateRegistration {
    pub fn gate(&self) -> &Arc<tokio::sync::Mutex<()>> { &self.gate }
}

impl Drop for HiddenGateRegistration {
    fn drop(&mut self) {
        let mut gates = self.gates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = gates.get_mut(&self.key) {
            if Arc::ptr_eq(&entry.gate, &self.gate) {
                entry.registrations = entry.registrations.saturating_sub(1);
                if entry.registrations == 0 {
                    gates.remove(&self.key);
                }
            }
        }
    }
}

impl OverrideState {
    /// The cache of resolved hidden overlay rows, shared by every request.
    pub fn hidden_cache(&self) -> &Mutex<HiddenOverlayCache> { &self.hidden_cache }

    /// Registers the caller on the shared gate of one hidden
    /// overlay key, creating the gate on first use. The returned
    /// registration keeps the key mapped to this gate until its
    /// last holder drops, so waiters stay on the same gate and a
    /// canceled request leaves no stale entry behind.
    pub fn hidden_gate(&self, key: HiddenOverlayKey) -> HiddenGateRegistration {
        let mut gates = self.hidden_gates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = gates
            .entry(key.clone())
            .or_insert_with(|| HiddenGateEntry { gate: Arc::new(tokio::sync::Mutex::new(())), registrations: 0 });
        entry.registrations += 1;
        HiddenGateRegistration { gates: Arc::clone(&self.hidden_gates), key, gate: Arc::clone(&entry.gate) }
    }

    /// The repository of `override_dir`, created on first use.
    pub fn repository(&self, override_dir: PathBuf) -> Arc<OverrideRepository> {
        Arc::clone(self.repository.get_or_init(|| Arc::new(OverrideRepository::new(override_dir))))
    }

    /// The channel order repository of `override_dir`, created on first use.
    pub fn channel_order_repository(&self, override_dir: PathBuf) -> Arc<ChannelOrderRepository> {
        Arc::clone(self.channel_order_repository.get_or_init(|| Arc::new(ChannelOrderRepository::new(override_dir))))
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

    /// The channel order repository every request shares, so its per-file locks hold.
    pub fn channel_order_repository(&self) -> Arc<ChannelOrderRepository> {
        let paths = self.app_config.paths.load();
        self.overrides.channel_order_repository(resolve_override_dir(&paths.config_path))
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

    #[test]
    fn gate_entry_survives_until_last_registration_drops() {
        use shared::model::XtreamCluster;

        let state = OverrideState::default();
        let key = HiddenOverlayKey { target: "target".to_string(), cluster: XtreamCluster::Live };
        let resolver = state.hidden_gate(key.clone());
        let gate = Arc::clone(resolver.gate());
        let waiter = state.hidden_gate(key.clone());
        assert!(Arc::ptr_eq(waiter.gate(), &gate), "waiters share the resolver gate");

        drop(resolver);
        let late = state.hidden_gate(key.clone());
        assert!(Arc::ptr_eq(late.gate(), &gate), "a live waiter keeps the key on the same gate");

        drop(waiter);
        drop(late);
        let fresh = state.hidden_gate(key);
        assert!(!Arc::ptr_eq(fresh.gate(), &gate), "the last drop removes the entry like a canceled request");
    }
}
