use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// One-at-a-time gates for the long-running update domains.
///
/// Each domain has its own permit, so a standalone EPG refresh never waits behind a playlist ingest
/// (which can spend many minutes resolving VOD/series metadata or probing streams). Code holding one
/// permit must not then wait for another domain's permit: there is no global order between them.
/// Target files written by both domains are protected by the target commit lock, not by these gates.
#[derive(Debug, Clone)]
pub struct UpdateGuard {
    /// Input playlist download + target processing (`PlaylistUpdate`, manual updates).
    playlist_ingest: Arc<Semaphore>,
    /// Standalone EPG source refresh + target guide rebuild (`EpgUpdate`).
    epg_refresh: Arc<Semaphore>,
    library: Arc<Semaphore>,
}

impl Default for UpdateGuard {
    fn default() -> Self {
        Self {
            playlist_ingest: Arc::new(Semaphore::new(1)),
            epg_refresh: Arc::new(Semaphore::new(1)),
            library: Arc::new(Semaphore::new(1)),
        }
    }
}

fn try_permit(semaphore: &Arc<Semaphore>) -> Option<UpdateGuardPermit> {
    Arc::clone(semaphore).try_acquire_owned().ok().map(|permit| UpdateGuardPermit { _permit: permit })
}

async fn acquire_permit(semaphore: &Arc<Semaphore>) -> Option<UpdateGuardPermit> {
    Arc::clone(semaphore).acquire_owned().await.ok().map(|permit| UpdateGuardPermit { _permit: permit })
}

impl UpdateGuard {
    pub fn new() -> Self { Self::default() }

    pub fn try_playlist(&self) -> Option<UpdateGuardPermit> { try_permit(&self.playlist_ingest) }

    pub async fn acquire_playlist_lock(&self) -> Option<UpdateGuardPermit> {
        acquire_permit(&self.playlist_ingest).await
    }

    pub fn try_epg(&self) -> Option<UpdateGuardPermit> { try_permit(&self.epg_refresh) }

    pub async fn acquire_epg_lock(&self) -> Option<UpdateGuardPermit> { acquire_permit(&self.epg_refresh).await }

    /// Whether a standalone EPG refresh currently holds its permit.
    pub fn is_epg_refresh_running(&self) -> bool { self.epg_refresh.available_permits() == 0 }

    pub fn try_library(&self) -> Option<UpdateGuardPermit> { try_permit(&self.library) }
}

pub struct UpdateGuardPermit {
    _permit: OwnedSemaphorePermit,
}

#[cfg(test)]
mod tests {
    use super::UpdateGuard;

    #[test]
    fn epg_refresh_does_not_wait_for_playlist_ingest() {
        let guard = UpdateGuard::new();
        let ingest = guard.try_playlist().expect("ingest permit");
        let epg = guard.try_epg().expect("an EPG refresh runs while a playlist ingest holds its permit");
        assert!(guard.try_playlist().is_none());
        assert!(guard.try_epg().is_none(), "EPG refreshes are serialised with each other");
        assert!(guard.is_epg_refresh_running());
        drop(epg);
        assert!(!guard.is_epg_refresh_running());
        drop(ingest);
        assert!(guard.try_playlist().is_some());
    }
}
