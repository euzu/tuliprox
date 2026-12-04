use std::sync::Arc;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore};

/// Gates for the long-running update domains.
///
/// Playlist updates take the playlist gate *shared*: several may run at once,
/// and the job queue is what keeps two updates of the same target or input
/// apart. Work that must not overlap any playlist update - background metadata
/// resolution, the interner sweep - takes it *exclusively* with
/// [`UpdateGuard::try_playlist`], which fails while any update runs.
///
/// The library gate stays one-at-a-time.
#[derive(Debug, Clone)]
pub struct UpdateGuard {
    playlist: Arc<RwLock<()>>,
    library: Arc<Semaphore>,
}

impl Default for UpdateGuard {
    fn default() -> Self { Self { playlist: Arc::new(RwLock::new(())), library: Arc::new(Semaphore::new(1)) } }
}

impl UpdateGuard {
    pub fn new() -> Self { Self::default() }

    /// Succeeds only while no playlist update runs, and holds new ones off until dropped.
    pub fn try_playlist(&self) -> Option<UpdateGuardPermit> {
        Arc::clone(&self.playlist).try_write_owned().ok().map(|guard| UpdateGuardPermit::from(Permit::Exclusive(guard)))
    }

    /// The gate a playlist update holds while it runs; shared with other updates.
    ///
    /// Waits only while something holds the gate exclusively.
    pub async fn acquire_playlist_lock(&self) -> Option<UpdateGuardPermit> {
        Some(UpdateGuardPermit::from(Permit::Shared(Arc::clone(&self.playlist).read_owned().await)))
    }

    /// Whether a playlist update - or exclusive work - currently holds the gate.
    pub fn is_playlist_update_running(&self) -> bool { self.playlist.try_write().is_err() }

    /// Waits for the library gate. A library scan job holds it while it runs, so a
    /// playlist update's library rescan (which only tries) skips rather than overlaps.
    pub async fn acquire_library_lock(&self) -> Option<UpdateGuardPermit> {
        Arc::clone(&self.library)
            .acquire_owned()
            .await
            .ok()
            .map(|permit| UpdateGuardPermit::from(Permit::Library(permit)))
    }

    pub fn try_library(&self) -> Option<UpdateGuardPermit> {
        Arc::clone(&self.library)
            .try_acquire_owned()
            .ok()
            .map(|permit| UpdateGuardPermit::from(Permit::Library(permit)))
    }
}

/// The guard behind a permit; held only so that dropping the permit releases it.
#[derive(Debug)]
enum Permit {
    Shared(#[allow(dead_code)] OwnedRwLockReadGuard<()>),
    Exclusive(#[allow(dead_code)] OwnedRwLockWriteGuard<()>),
    Library(#[allow(dead_code)] OwnedSemaphorePermit),
}

/// Held for as long as the gate it came from must stay taken.
#[derive(Debug)]
pub struct UpdateGuardPermit {
    _permit: Permit,
}

impl From<Permit> for UpdateGuardPermit {
    fn from(permit: Permit) -> Self { Self { _permit: permit } }
}

#[cfg(test)]
mod tests {
    use super::UpdateGuard;

    #[tokio::test]
    async fn playlist_updates_share_the_gate_and_exclusive_work_waits_for_all_of_them() {
        let guard = UpdateGuard::new();
        let first = guard.acquire_playlist_lock().await.expect("first update");
        let second = guard.acquire_playlist_lock().await.expect("a second update runs beside the first");
        assert!(guard.is_playlist_update_running());
        assert!(guard.try_playlist().is_none(), "exclusive work must not start while an update runs");
        drop(first);
        assert!(guard.try_playlist().is_none());
        drop(second);
        assert!(!guard.is_playlist_update_running());
        let exclusive = guard.try_playlist().expect("idle gate");
        assert!(guard.is_playlist_update_running(), "exclusive work also counts as holding the gate");
        drop(exclusive);
    }

    #[test]
    fn the_library_gate_is_one_at_a_time() {
        let guard = UpdateGuard::new();
        let scan = guard.try_library().expect("library permit");
        assert!(guard.try_library().is_none());
        drop(scan);
        assert!(guard.try_library().is_some());
    }
}
