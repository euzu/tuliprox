//! Playlist updates a plugin asks the host to run, and the per-plugin limiter.
//!
//! The host calls the app-supplied [`RequestPlaylistUpdate`] closure only when
//! the plugin holds `playlist_write` and the `playlist.managed-channels` hook.
//! At most one accepted request per plugin id is allowed per [`REQUEST_WINDOW`];
//! requests the app rejects do not consume the slot.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::time::Instant;

/// The shortest gap between two accepted requests of one plugin.
pub(crate) const REQUEST_WINDOW: Duration = Duration::from_secs(60);

/// What a plugin asked the host to update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistUpdateRequest {
    /// The plugin that asked; the empty-target list resolves against its bindings.
    pub plugin_id: Arc<str>,
    /// Target names to update; empty means every target with a managed-channel
    /// binding of this plugin, or whose inputs have one.
    pub targets: Vec<String>,
    /// Build from the stored playlist of every input the targets read, without
    /// downloading playlists from providers, whether or not the input has a
    /// `cache_duration` (configured EPG sources still follow their normal fetch and cache rules).
    pub stored_inputs: bool,
}

/// Why the app refused a [`PlaylistUpdateRequest`]. The host maps these onto the
/// `err` strings of `request-playlist-update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistUpdateRequestError {
    /// An update request is already queued; the queue has one slot.
    Busy,
    /// The plugin asked again within [`REQUEST_WINDOW`].
    RateLimited,
    /// The plugin lacks the capability or the hook, or no binding resolved.
    Forbidden,
    /// The named target does not exist.
    UnknownTarget(String),
    /// The host has no update queue (CLI mode, or no closure).
    Unavailable,
}

/// The app's implementation of `request-playlist-update`.
pub type RequestPlaylistUpdate =
    Arc<dyn Fn(PlaylistUpdateRequest) -> Result<String, PlaylistUpdateRequestError> + Send + Sync>;

/// One accepted request per plugin id per [`REQUEST_WINDOW`], measured on the
/// monotonic Tokio clock. The map lives in the plugin system, so a reload does
/// not reset it.
pub(crate) struct PlaylistUpdateLimiter {
    accepted: Mutex<HashMap<Arc<str>, Instant>>,
}

impl PlaylistUpdateLimiter {
    pub(crate) fn new() -> Self { Self { accepted: Mutex::new(HashMap::new()) } }

    /// Reserves this plugin's slot for one request. `None` means the previous
    /// accepted request is younger than [`REQUEST_WINDOW`]. Dropping the
    /// reservation without [`PlaylistUpdateReservation::commit`] returns the slot.
    pub(crate) fn try_reserve(&self, id: &Arc<str>) -> Option<PlaylistUpdateReservation<'_>> {
        let now = Instant::now();
        let mut accepted = self.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = accepted.get(id).copied();
        if previous.is_some_and(|at| now.saturating_duration_since(at) < REQUEST_WINDOW) {
            return None;
        }
        accepted.insert(Arc::clone(id), now);
        Some(PlaylistUpdateReservation { limiter: self, id: Arc::clone(id), at: now, previous, committed: false })
    }
}

/// A held slot. Commit it once the app accepted the request.
pub(crate) struct PlaylistUpdateReservation<'a> {
    limiter: &'a PlaylistUpdateLimiter,
    id: Arc<str>,
    at: Instant,
    previous: Option<Instant>,
    committed: bool,
}

impl PlaylistUpdateReservation<'_> {
    pub(crate) fn commit(mut self) { self.committed = true; }
}

impl Drop for PlaylistUpdateReservation<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut accepted = self.limiter.accepted.lock().unwrap_or_else(PoisonError::into_inner);
        if accepted.get(&self.id).is_some_and(|at| *at == self.at) {
            match self.previous {
                Some(previous) => accepted.insert(Arc::clone(&self.id), previous),
                None => accepted.remove(&self.id),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> Arc<str> { Arc::from("sports") }

    #[tokio::test(start_paused = true)]
    async fn one_accepted_request_per_window_and_the_boundary_opens_it_again() {
        let limiter = PlaylistUpdateLimiter::new();
        limiter.try_reserve(&id()).expect("the first request").commit();

        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(limiter.try_reserve(&id()).is_none(), "59 s is within the window");

        tokio::time::advance(Duration::from_secs(1)).await;
        limiter.try_reserve(&id()).expect("exactly 60 s opens the window again").commit();
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_request_returns_the_slot() {
        let limiter = PlaylistUpdateLimiter::new();
        drop(limiter.try_reserve(&id()).expect("the first request"));

        tokio::time::advance(Duration::from_secs(1)).await;
        limiter.try_reserve(&id()).expect("a rejected request does not consume the slot").commit();
    }

    #[tokio::test(start_paused = true)]
    async fn the_window_is_per_plugin() {
        let limiter = PlaylistUpdateLimiter::new();
        limiter.try_reserve(&id()).expect("the first request").commit();
        limiter.try_reserve(&Arc::from("other")).expect("another plugin has its own slot").commit();
    }
}
