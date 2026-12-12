//! Concurrency cap for Subsonic ffmpeg transcodes.
//!
//! The cap is read from the live config on every acquire, so a reload
//! changes admission at once. A permit releases its slot exactly once,
//! when the permit drops; the response body owns the permit.

use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Counts running transcodes and hands out permits up to a live cap.
pub struct TranscodeGate {
    active: Mutex<usize>,
    notify: Notify,
}

impl Default for TranscodeGate {
    fn default() -> Self { Self::new() }
}

impl TranscodeGate {
    pub fn new() -> Self { Self { active: Mutex::new(0), notify: Notify::new() } }

    /// Waits up to `wait` for a free slot under `max`. Returns None when
    /// the wait runs out or `max` admits nothing.
    pub async fn acquire(self: &Arc<Self>, max: usize, wait: std::time::Duration) -> Option<TranscodePermit> {
        let deadline = tokio::time::Instant::now().checked_add(wait);
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register wakeup interest before the check, so a release
            // between the check and the wait still wakes this waiter.
            let _ = notified.as_mut().enable();
            {
                let mut active = self.lock_active();
                if *active < max {
                    *active += 1;
                    return Some(TranscodePermit { gate: Arc::clone(self) });
                }
            }
            let deadline = deadline?;
            let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
            if remaining.is_zero() {
                return None;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return None;
            }
        }
    }

    fn lock_active(&self) -> std::sync::MutexGuard<'_, usize> {
        self.active.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn release(&self) {
        {
            let mut active = self.lock_active();
            *active = active.saturating_sub(1);
        }
        self.notify.notify_waiters();
    }
}

/// One held transcode slot. Dropping it frees the slot and wakes one
/// waiter round; a second drop cannot happen.
pub struct TranscodePermit {
    gate: Arc<TranscodeGate>,
}

impl Drop for TranscodePermit {
    fn drop(&mut self) { self.gate.release(); }
}

#[cfg(test)]
mod tests {
    use super::TranscodeGate;
    use std::{sync::Arc, time::Duration};

    #[tokio::test(start_paused = true)]
    async fn acquire_admits_up_to_max_then_times_out() {
        let gate = Arc::new(TranscodeGate::new());
        let first = gate.acquire(1, Duration::from_secs(5)).await;
        assert!(first.is_some());
        let second = gate.acquire(1, Duration::from_secs(5)).await;
        assert!(second.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_permit_wakes_a_waiter() {
        let gate = Arc::new(TranscodeGate::new());
        let held = gate.acquire(1, Duration::from_secs(5)).await.expect("first permit");
        let waiter_gate = Arc::clone(&gate);
        let waiter = tokio::spawn(async move { waiter_gate.acquire(1, Duration::from_secs(30)).await });
        // Let the waiter register before the release.
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        drop(held);
        let admitted = waiter.await.expect("waiter finishes");
        assert!(admitted.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_max_never_admits() {
        let gate = Arc::new(TranscodeGate::new());
        assert!(gate.acquire(0, Duration::ZERO).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn raised_max_admits_more_after_release_round() {
        let gate = Arc::new(TranscodeGate::new());
        let first = gate.acquire(1, Duration::ZERO).await.expect("first permit");
        assert!(gate.acquire(1, Duration::ZERO).await.is_none());
        let second = gate.acquire(2, Duration::ZERO).await;
        assert!(second.is_some());
        drop(first);
        assert!(gate.acquire(2, Duration::ZERO).await.is_some());
    }
}
