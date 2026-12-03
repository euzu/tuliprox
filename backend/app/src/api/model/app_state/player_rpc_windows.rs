//! Call windows of the player plugin rpc route, one per caller and plugin.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::Instant;

/// Calls one `(user, plugin)` window admits.
pub const PLAYER_RPC_CALLS: u32 = 30;
/// Length of one window.
pub const PLAYER_RPC_WINDOW: Duration = Duration::from_secs(60);

struct CallWindow {
    opened: Instant,
    calls: u32,
}

/// The open window of every caller that called within the last window. Held by the server state,
/// so a second state in the same process keeps its own windows and a target's limit cannot leak into
/// another server or another test. Pruned on every call, so the map holds at most the users and
/// plugins active in one window and needs no fixed key set.
#[derive(Default)]
pub struct PlayerRpcWindows {
    windows: Mutex<HashMap<(String, String), CallWindow>>,
}

impl PlayerRpcWindows {
    pub fn new() -> Self { Self::default() }

    fn lock(&self) -> MutexGuard<'_, HashMap<(String, String), CallWindow>> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes one call slot of `(username, plugin)`; `Err(retry_after)` when the window is full.
    /// `now` is the caller's reading of the clock, so a test drives the window without waiting.
    pub fn take(&self, username: &str, plugin: &str, now: Instant) -> Result<(), Duration> {
        let mut windows = self.lock();
        windows.retain(|_, window| now.saturating_duration_since(window.opened) < PLAYER_RPC_WINDOW);
        let window =
            windows.entry((username.to_string(), plugin.to_string())).or_insert(CallWindow { opened: now, calls: 0 });
        if window.calls >= PLAYER_RPC_CALLS {
            return Err(PLAYER_RPC_WINDOW.saturating_sub(now.saturating_duration_since(window.opened)));
        }
        window.calls = window.calls.saturating_add(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{PlayerRpcWindows, PLAYER_RPC_CALLS, PLAYER_RPC_WINDOW};
    use tokio::time::Instant;

    #[test]
    fn a_window_admits_its_calls_and_reports_the_rest_of_the_window() {
        let windows = PlayerRpcWindows::new();
        let start = Instant::now();
        for call in 0..PLAYER_RPC_CALLS {
            assert!(windows.take("window-user", "window-plugin", start).is_ok(), "call {call}");
        }
        let refused = windows.take("window-user", "window-plugin", start).expect_err("the 31st call");
        assert_eq!(refused, PLAYER_RPC_WINDOW);
        // A different plugin has its own window.
        assert!(windows.take("window-user", "other-plugin", start).is_ok());
        // A different user has its own window.
        assert!(windows.take("second-user", "window-plugin", start).is_ok());
        // Half a window later the bucket is still closed, and the delay shrinks.
        let later = start + PLAYER_RPC_WINDOW / 2;
        let refused = windows.take("window-user", "window-plugin", later).expect_err("still limited");
        assert_eq!(refused, PLAYER_RPC_WINDOW / 2);
        // After the window a fresh one opens.
        assert!(windows.take("window-user", "window-plugin", start + PLAYER_RPC_WINDOW).is_ok());
    }

    #[test]
    fn two_states_keep_separate_windows() {
        let first = PlayerRpcWindows::new();
        let second = PlayerRpcWindows::new();
        let start = Instant::now();
        for _ in 0..PLAYER_RPC_CALLS {
            assert!(first.take("user", "plugin", start).is_ok());
        }
        assert!(first.take("user", "plugin", start).is_err());
        assert!(second.take("user", "plugin", start).is_ok(), "the limit belongs to its state");
    }
}
