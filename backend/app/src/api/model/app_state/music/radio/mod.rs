//! Radio station registry: one supervised pipeline per station.
//!
//! The registry holds one [`RadioStation`] per configured station of
//! every `music_radio` input. A station resolves the whole scanned
//! music catalog through its filter, walks it with the channels
//! playout core, and fans the encoded audio out to listeners. The
//! playout persists under the storage dir so a restart resumes the
//! same schedule. Config reloads stop removed stations and mark
//! changed ones for a restart at the next item boundary.

mod boundary;
mod catalog;
mod listen;
mod playout;
mod registry;
mod runtime;
mod station;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod visibility;

#[cfg(test)]
pub(crate) use self::test_support::{FakeInstances, FakePipeline};
pub use self::{
    listen::{ListenerGuard, RadioListener},
    registry::RadioRegistry,
    station::RadioStation,
    visibility::{visible_radio_stations, VisibleRadioStation},
};
use shared::model::RadioOrder;
use std::{path::PathBuf, time::Duration};

/// Retry hint carried by every unavailable radio answer.
pub const RADIO_RETRY_AFTER_SECS: u64 = 5;

/// How long one catalog snapshot serves station resolutions.
pub(super) const CATALOG_TTL: Duration = Duration::from_secs(60);

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Marker carried by a listen whose station config changed while
/// its tracks resolved; the caller re-resolves with the new config.
pub(super) const STALE_CONFIG_MESSAGE: &str = "radio station config changed";

pub(super) fn enumerator_for(order: RadioOrder, seed: u64) -> tuliprox_channels::AnyEnumerator {
    match order {
        RadioOrder::Sequential => tuliprox_channels::AnyEnumerator::chronological(),
        RadioOrder::Shuffle => tuliprox_channels::AnyEnumerator::shuffled(seed),
        RadioOrder::Random => tuliprox_channels::AnyEnumerator::random(seed),
    }
}

pub(super) fn enumerator_kind_matches(order: RadioOrder, state: &tuliprox_channels::EnumeratorState) -> bool {
    match order {
        RadioOrder::Sequential => matches!(state, tuliprox_channels::EnumeratorState::Chronological { .. }),
        RadioOrder::Shuffle => matches!(state, tuliprox_channels::EnumeratorState::Shuffled { .. }),
        RadioOrder::Random => matches!(state, tuliprox_channels::EnumeratorState::Random { .. }),
    }
}

pub(super) fn station_seed(station_id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in station_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Why a station listen failed. The stream handlers turn every
/// variant except `UnknownStation` into 503 with `Retry-After`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioListenError {
    UnknownStation,
    EmptyCollection,
    Saturated,
    Backoff(u64),
    Unavailable(String),
}

impl RadioListenError {
    pub fn retry_after_secs(&self) -> u64 {
        match self {
            Self::Backoff(secs) => (*secs).max(1),
            Self::UnknownStation => 0,
            Self::EmptyCollection | Self::Saturated | Self::Unavailable(_) => RADIO_RETRY_AFTER_SECS,
        }
    }
}

/// One catalog track of a station collection.
#[derive(Debug, Clone)]
pub struct RadioTrack {
    pub candidate_id: String,
    pub path: PathBuf,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub album_artist: String,
    pub genre: String,
    pub cover_url: Option<String>,
    pub duration_ms: u64,
    pub track_no: Option<u32>,
}
