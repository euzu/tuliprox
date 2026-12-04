use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Wall-clock now in Unix milliseconds, for the timestamps the API reports.
///
/// Durations are measured with `tokio::time::Instant` instead, so they are
/// immune to clock changes and follow a paused test clock.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn duration_ms(duration: Duration) -> u64 { u64::try_from(duration.as_millis()).unwrap_or(u64::MAX) }

pub(crate) fn add_ms(at: i64, duration: Duration) -> i64 {
    at.saturating_add(i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}
