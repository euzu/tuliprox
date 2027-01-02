//! TV channel registry: one supervised HLS pipeline per channel.
//!
//! The registry holds one TV channel per configured channel of
//! every `tv_channel` input. A channel resolves its schedule
//! collections from the video catalog, walks the persisted TV
//! playout, and serves the shared local HLS origin to viewers.
//! The playout persists under `channels/tv/` so a restart resumes
//! the same schedule, and the segment directory lives below it per
//! channel. Config reloads stop removed channels (and clean their
//! directory) and mark changed ones for a restart at the next item
//! boundary. An empty collection still plays: the playout fills
//! with the error slate, so the channel stays on air.
//!
//! Viewer sessions join the supervisor once per HLS session. The
//! playlist and segment routes refresh the session's last-seen
//! time; a timer drops the subscription after the HLS session idle
//! timeout, and the supervisor then stops an on-demand pipeline
//! after its idle grace.

mod channel;
mod guide;
mod playout;
mod registry;
mod runtime;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod viewers;
mod watch;

#[cfg(test)]
pub(crate) use self::test_support::{FakeTvInstances, TestGate};
pub use self::{
    channel::TvChannel,
    registry::TvRegistry,
    viewers::{TvTsGuard, TvTsListener},
    watch::TvPlaylistTarget,
};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tuliprox_channels::{supervisor::SupervisorError, TvVideoInfo};
use tuliprox_processing::processor::library::TvCatalogEntry;

/// Retry hint carried by every unavailable TV answer.
pub const TV_RETRY_AFTER_SECS: u64 = 5;

/// How long the playlist handler waits for the first segments.
pub const TV_PLAYLIST_WAIT: Duration = Duration::from_secs(15);

/// Segments a viewer needs before the playlist answers.
pub const TV_MIN_SEGMENTS: usize = 2;

/// How long one catalog snapshot serves channel resolutions.
pub(super) const CATALOG_TTL: Duration = Duration::from_secs(60);

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Why a TV watch failed. The stream handlers turn every variant
/// except `UnknownChannel` into 503 with `Retry-After`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TvWatchError {
    UnknownChannel,
    Saturated,
    Timeout,
    Backoff(u64),
    Unavailable(String),
}

impl TvWatchError {
    pub fn retry_after_secs(&self) -> u64 {
        match self {
            Self::Backoff(secs) => (*secs).max(1),
            Self::UnknownChannel => 0,
            Self::Saturated | Self::Timeout | Self::Unavailable(_) => TV_RETRY_AFTER_SECS,
        }
    }
}

pub(super) fn watch_error(error: SupervisorError) -> TvWatchError {
    match error {
        SupervisorError::Stopped => TvWatchError::UnknownChannel,
        SupervisorError::Backoff { retry_after } => TvWatchError::Backoff(retry_after.as_secs()),
        SupervisorError::Pipeline(inner) => {
            if tuliprox_channels::is_saturated(&inner) {
                TvWatchError::Saturated
            } else {
                TvWatchError::Unavailable(inner.0)
            }
        }
    }
}

/// Builds the shared video facts one catalog snapshot carries:
/// candidate id to playable file, title, and duration.
pub(super) fn video_infos(entries: &[TvCatalogEntry]) -> HashMap<String, TvVideoInfo> {
    entries
        .iter()
        .map(|entry| {
            let raw = entry.item.header.url.as_ref();
            let path = raw.strip_prefix("file://").unwrap_or(raw);
            (
                entry.candidate.candidate.id.clone(),
                TvVideoInfo::new(PathBuf::from(path), entry.candidate.epg.title.clone(), entry.candidate.duration_ms()),
            )
        })
        .collect()
}

/// How long the schedule of a channel stays loaded without a request.
pub(super) const IDLE_RELEASE_AFTER: Duration = Duration::from_mins(5);
pub(super) const IDLE_SWEEP_INTERVAL: Duration = Duration::from_mins(1);
