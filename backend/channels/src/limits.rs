//! Global transcode concurrency limit.
//!
//! Hosts share one limiter across channels so simultaneous cold starts
//! cannot exhaust the CPU. Acquisition waits up to a caller timeout and
//! then fails with [`LimitError::Saturated`]; hosts turn that into a
//! retryable unavailable response instead of queueing without bound.
//! The permit count resizes in place: permits already held stay counted
//! against the new limit, so a shrink never admits extras and a grow
//! wakes waiters at once.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("transcode limit saturated")]
    Saturated,
}

#[derive(Debug)]
struct LimiterState {
    permits: usize,
    in_use: usize,
}

#[derive(Debug)]
struct LimiterShared {
    state: Mutex<LimiterState>,
    notify: Notify,
}

/// One held transcode permit. Dropping it returns the permit.
#[derive(Debug)]
pub struct TranscodePermit {
    shared: Arc<LimiterShared>,
}

impl TranscodePermit {
    /// Consumes the permit without returning it to the limiter.
    pub fn forget(self) { std::mem::forget(self); }
}

impl Drop for TranscodePermit {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_use = state.in_use.saturating_sub(1);
        }
        self.shared.notify.notify_waiters();
    }
}

/// Counting limiter for channel transcodes.
#[derive(Debug, Clone)]
pub struct TranscodeLimiter {
    shared: Arc<LimiterShared>,
}

impl TranscodeLimiter {
    pub fn new(permits: usize) -> Self {
        Self {
            shared: Arc::new(LimiterShared {
                state: Mutex::new(LimiterState { permits, in_use: 0 }),
                notify: Notify::new(),
            }),
        }
    }

    pub fn permits(&self) -> usize {
        self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).permits
    }

    /// Resizes the limit in place. Shrinking below the held count admits
    /// nothing new until held permits return; growing wakes waiters.
    pub fn set_permits(&self, permits: usize) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.permits = permits;
        }
        self.shared.notify.notify_waiters();
    }

    pub fn available(&self) -> usize {
        let state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.permits.saturating_sub(state.in_use)
    }

    pub fn try_acquire(&self) -> Result<TranscodePermit, LimitError> {
        let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.in_use < state.permits {
            state.in_use += 1;
            return Ok(TranscodePermit { shared: Arc::clone(&self.shared) });
        }
        Err(LimitError::Saturated)
    }

    pub async fn acquire(&self, timeout: Duration) -> Result<TranscodePermit, LimitError> {
        if self.permits() == 0 {
            return Err(LimitError::Saturated);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Register the wake-up before checking the count, so a
            // release between the check and the wait cannot be lost.
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            {
                let mut state = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.in_use < state.permits {
                    state.in_use += 1;
                    return Ok(TranscodePermit { shared: Arc::clone(&self.shared) });
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(LimitError::Saturated);
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return Err(LimitError::Saturated);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn acquire_grants_permits_up_to_the_limit() {
        let limiter = TranscodeLimiter::new(2);
        let first = limiter.acquire(Duration::from_secs(1)).await.unwrap();
        let second = limiter.acquire(Duration::from_secs(1)).await.unwrap();
        assert_eq!(limiter.available(), 0);
        assert!(matches!(limiter.try_acquire(), Err(LimitError::Saturated)));
        drop(first);
        assert_eq!(limiter.available(), 1);
        let third = limiter.try_acquire().unwrap();
        assert_eq!(limiter.available(), 0);
        drop(second);
        drop(third);
        assert_eq!(limiter.available(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_times_out_when_saturated() {
        let limiter = TranscodeLimiter::new(1);
        let _held = limiter.acquire(Duration::from_secs(1)).await.unwrap();
        let pending = limiter.clone();
        let task =
            tokio::spawn(async move { pending.acquire(Duration::from_secs(5)).await.map(TranscodePermit::forget) });
        // Let the waiter register its deadline before paused time moves.
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        // The waiter must still be blocked just before its deadline.
        tokio::time::advance(Duration::from_millis(4_999)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        tokio::time::advance(Duration::from_millis(1)).await;
        let result = tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert_eq!(result, Err(LimitError::Saturated));
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_acquires_when_a_permit_is_returned() {
        let limiter = TranscodeLimiter::new(1);
        let held = limiter.acquire(Duration::from_secs(1)).await.unwrap();
        let pending = limiter.clone();
        let task =
            tokio::spawn(async move { pending.acquire(Duration::from_secs(30)).await.map(TranscodePermit::forget) });
        tokio::task::yield_now().await;
        drop(held);
        let result = tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_permits_acquire_returns_without_waiting() {
        let limiter = TranscodeLimiter::new(0);
        let start = tokio::time::Instant::now();
        let pending = limiter.clone();
        let task = tokio::spawn(async move { pending.acquire(Duration::from_secs(30)).await });
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(task.is_finished());
        assert_eq!(tokio::time::Instant::now(), start);
        assert_eq!(task.await.unwrap().map(TranscodePermit::forget), Err(LimitError::Saturated));
    }

    #[tokio::test]
    async fn set_permits_shrink_and_grow_preserve_held_permits() {
        let limiter = TranscodeLimiter::new(4);
        let first = limiter.try_acquire().unwrap();
        let second = limiter.try_acquire().unwrap();
        assert_eq!(limiter.available(), 2);
        limiter.set_permits(2);
        assert_eq!(limiter.permits(), 2);
        assert_eq!(limiter.available(), 0);
        assert!(matches!(limiter.try_acquire(), Err(LimitError::Saturated)));
        drop(first);
        assert_eq!(limiter.available(), 1, "the shrunken limit admits exactly the returned permit");
        let third = limiter.try_acquire().unwrap();
        limiter.set_permits(4);
        assert_eq!(limiter.available(), 2);
        let fourth = limiter.try_acquire().unwrap();
        assert_eq!(limiter.available(), 1);
        drop(second);
        drop(third);
        drop(fourth);
        assert_eq!(limiter.available(), 4);
    }

    #[tokio::test]
    async fn zero_permits_saturate_immediately() {
        let limiter = TranscodeLimiter::new(0);
        assert!(matches!(limiter.try_acquire(), Err(LimitError::Saturated)));
        assert_eq!(limiter.acquire(Duration::ZERO).await.map(TranscodePermit::forget), Err(LimitError::Saturated));
    }
}
