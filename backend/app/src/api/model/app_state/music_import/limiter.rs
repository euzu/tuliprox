//! Per-user rate limit for Spotify imports: at most one import per
//! 10 seconds and 20 per hour, keyed by the music state key. The
//! window lives in memory and dies with the server state, so a
//! restart clears it. A rejected attempt records nothing, so the
//! wait always measures from the last accepted import.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Minimum gap between two imports of one user.
const MIN_INTERVAL: Duration = Duration::from_secs(10);
/// Length of the hourly window.
const WINDOW: Duration = Duration::from_hours(1);
/// Imports allowed inside the hourly window.
const WINDOW_LIMIT: usize = 20;
/// Sweep idle keys once the map passes this many entries.
const SWEEP_THRESHOLD: usize = 4096;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(PoisonError::into_inner) }

/// Import attempt windows per music state key.
#[derive(Debug, Default)]
pub struct SpotifyImportLimiter {
    attempts: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl SpotifyImportLimiter {
    /// An empty limiter.
    #[must_use]
    pub fn new() -> Self { Self::default() }

    /// Records one import attempt for `key` at `now`. Answers the
    /// wait in whole seconds (rounded up) when the attempt must
    /// wait, and records nothing in that case.
    pub fn check(&self, key: &str, now: Instant) -> Result<(), u64> {
        let mut attempts = lock(&self.attempts);
        let queue = attempts.entry(key.to_string()).or_default();
        prune(queue, now);
        let mut retry: Option<u64> = None;
        if let Some(last) = queue.back() {
            if let Some(elapsed) = now.checked_duration_since(*last) {
                if elapsed < MIN_INTERVAL {
                    retry = retry.max(Some(retry_after_secs(MIN_INTERVAL.saturating_sub(elapsed))));
                }
            } else {
                retry = retry.max(Some(retry_after_secs(MIN_INTERVAL)));
            }
        }
        if queue.len() >= WINDOW_LIMIT {
            let wait = queue
                .front()
                .and_then(|oldest| WINDOW.checked_sub(now.checked_duration_since(*oldest).unwrap_or(Duration::ZERO)))
                .unwrap_or(WINDOW);
            retry = retry.max(Some(retry_after_secs(wait)));
        }
        if let Some(wait) = retry {
            return Err(wait);
        }
        queue.push_back(now);
        if attempts.len() > SWEEP_THRESHOLD {
            attempts.retain(|_, queued| {
                prune(queued, now);
                !queued.is_empty()
            });
        }
        Ok(())
    }

    /// Drops every recorded attempt of one key. Test helper, so a
    /// test can import twice without waiting out the interval.
    #[cfg(test)]
    pub fn clear_for_test(&self, key: &str) { lock(&self.attempts).remove(key); }
}

/// Drops the attempts that fall out of the hourly window.
fn prune(queue: &mut VecDeque<Instant>, now: Instant) {
    while let Some(front) = queue.front() {
        match now.checked_duration_since(*front) {
            Some(age) if age >= WINDOW => {
                queue.pop_front();
            }
            _ => break,
        }
    }
}

/// Whole seconds of `remaining`, rounded up, at least one.
fn retry_after_secs(remaining: Duration) -> u64 {
    let secs = remaining.as_secs();
    let rounded = if remaining.subsec_nanos() > 0 { secs + 1 } else { secs };
    rounded.max(1)
}

#[cfg(test)]
mod tests {
    use super::{SpotifyImportLimiter, MIN_INTERVAL, WINDOW, WINDOW_LIMIT};
    use std::time::{Duration, Instant};

    fn at(base: Instant, secs: u64) -> Instant { base + Duration::from_secs(secs) }

    #[test]
    fn first_attempt_passes_and_second_waits_the_full_interval() {
        let limiter = SpotifyImportLimiter::new();
        let base = Instant::now();
        assert_eq!(limiter.check("music:a", base), Ok(()));
        assert_eq!(limiter.check("music:a", base), Err(10));
        assert_eq!(limiter.check("music:a", at(base, 9)), Err(1));
        assert_eq!(limiter.check("music:a", at(base, 10)), Ok(()));
    }

    #[test]
    fn rejected_attempts_record_nothing() {
        let limiter = SpotifyImportLimiter::new();
        let base = Instant::now();
        assert_eq!(limiter.check("music:a", base), Ok(()));
        assert_eq!(limiter.check("music:a", at(base, 5)), Err(5));
        // The rejected call at +5s does not push the wait out.
        assert_eq!(limiter.check("music:a", at(base, 10)), Ok(()));
    }

    #[test]
    fn keys_are_independent() {
        let limiter = SpotifyImportLimiter::new();
        let base = Instant::now();
        assert_eq!(limiter.check("music:a", base), Ok(()));
        assert_eq!(limiter.check("music:b", base), Ok(()));
        assert_eq!(limiter.check("music:a", base), Err(10));
    }

    #[test]
    fn hourly_limit_waits_for_the_oldest_attempt() {
        let limiter = SpotifyImportLimiter::new();
        let base = Instant::now();
        for index in 0..WINDOW_LIMIT {
            let now = at(base, u64::try_from(index).expect("small index") * MIN_INTERVAL.as_secs());
            assert_eq!(limiter.check("music:a", now), Ok(()), "attempt {index}");
        }
        // 20 attempts at 0..190s; the 21st at 200s waits for the
        // first one to leave the window at 3600s.
        assert_eq!(limiter.check("music:a", at(base, 200)), Err(3400));
        // At 3600s the first attempt leaves the window.
        assert_eq!(limiter.check("music:a", at(base, 3600)), Ok(()));
        assert_eq!(WINDOW.as_secs(), 3600);
    }

    #[test]
    fn clear_for_test_drops_the_window() {
        let limiter = SpotifyImportLimiter::new();
        let base = Instant::now();
        assert_eq!(limiter.check("music:a", base), Ok(()));
        limiter.clear_for_test("music:a");
        assert_eq!(limiter.check("music:a", base), Ok(()));
    }
}
