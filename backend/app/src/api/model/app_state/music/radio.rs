//! Radio station registry: one supervised pipeline per station.
//!
//! The registry holds one [`RadioStation`] per configured station of
//! every `music_radio` input. A station resolves the whole scanned
//! music catalog through its filter, walks it with the channels
//! playout core, and fans the encoded audio out to listeners. The
//! playout persists under the storage dir so a restart resumes the
//! same schedule. Config reloads stop removed stations and mark
//! changed ones for a restart at the next item boundary.

use crate::{
    api::model::app_state::AppState,
    model::{AppConfig, Config, RadioStation as RadioStationConfig},
};
use futures::StreamExt;
use log::warn;
use shared::{
    foundation::{get_filter, Filter, ValueProvider},
    model::{
        radio_station_id_from_url, LibraryContentType, MusicRadioNowPlayingDto, PlaylistItem, PlaylistItemHeader,
        PlaylistItemType, RadioFormat, RadioIdle, RadioOrder, StreamProperties, TargetType,
        VideoStreamDetailProperties, VideoStreamProperties, XtreamCluster,
    },
    utils::{concat_path_leading_slash, unique_arc_str, Internable},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use tuliprox_channels::{
    channel_dir_name,
    supervisor::{IdlePolicy, SupervisorError},
    AudioPipeline, AudioSettings, ChannelSupervisor, CodecKind, CollectionResolver, FanoutReader, Playout,
    PlayoutCandidate, RingFanout, StaticResolver, TrackInfo, TrackSource, TranscodeLimiter,
};
use tuliprox_core::model::ConfigTarget;
use tuliprox_library::library::{
    apply_override_to_entry_with_derived, apply_resolutions_to_entry, derive_music_names_for_path,
    load_folder_decisions, load_music_overrides, resolve_metadata_storage_path, root_covers_path, MediaMetadata,
    MetadataAsyncIter, MusicScanDir,
};

/// Retry hint carried by every unavailable radio answer.
pub const RADIO_RETRY_AFTER_SECS: u64 = 5;

/// How long one catalog snapshot serves station resolutions.
const CATALOG_TTL: Duration = Duration::from_secs(60);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Marker carried by a listen whose station config changed while
/// its tracks resolved; the caller re-resolves with the new config.
const STALE_CONFIG_MESSAGE: &str = "radio station config changed";

fn enumerator_for(order: RadioOrder, seed: u64) -> tuliprox_channels::AnyEnumerator {
    match order {
        RadioOrder::Sequential => tuliprox_channels::AnyEnumerator::chronological(),
        RadioOrder::Shuffle => tuliprox_channels::AnyEnumerator::shuffled(seed),
        RadioOrder::Random => tuliprox_channels::AnyEnumerator::random(seed),
    }
}

fn enumerator_kind_matches(order: RadioOrder, state: &tuliprox_channels::EnumeratorState) -> bool {
    match order {
        RadioOrder::Sequential => matches!(state, tuliprox_channels::EnumeratorState::Chronological { .. }),
        RadioOrder::Shuffle => matches!(state, tuliprox_channels::EnumeratorState::Shuffled { .. }),
        RadioOrder::Random => matches!(state, tuliprox_channels::EnumeratorState::Random { .. }),
    }
}

fn station_seed(station_id: &str) -> u64 {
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

/// Shared live track source updated whenever a station refreshes its catalog snapshot.
struct LiveTrackSource {
    tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
}

impl TrackSource for LiveTrackSource {
    fn track(&self, candidate_id: &str) -> Option<TrackInfo> {
        let guard = self.tracks.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(candidate_id).cloned()
    }
}

/// Shared candidate resolver updated alongside [`LiveTrackSource`].
struct LiveCollectionResolver {
    candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
}

impl CollectionResolver for LiveCollectionResolver {
    fn resolve(&self) -> Vec<PlayoutCandidate> {
        let guard = self.candidates.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clone()
    }
}

/// The pipeline operations a station listener needs. The real
/// runtime wraps the audio pipeline supervisor; tests substitute a
/// fake pipeline through the same trait. Futures are boxed so the
/// trait stays dyn compatible.
/// Live position future of a station runtime: (candidate,
/// offset, occurrence start) while a session plays.
pub(crate) type StationPositionFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<(String, u64, Option<u64>)>> + Send + 'a>>;

/// Session-id future of a station runtime.
pub(crate) type StationSessionIdFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = u64> + Send + 'a>>;

trait StationRuntime: Send + Sync {
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    /// Subscribe with the scheduled occurrence start. The default
    /// drops the occurrence (test fakes); production forwards it.
    fn subscribe_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        let _ = start_utc_ms;
        self.subscribe(candidate_id, offset_ms)
    }
    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>>;
    fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(std::future::ready(false))
    }
    /// Whether the pipeline is being started or stopped right now.
    fn is_transitioning(&self) -> bool { false }
    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>>;
    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    /// Seeds the paused position on a fresh runtime. The default
    /// ignores it (test fakes); production forwards it.
    fn seed_paused_position<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(std::future::ready(()))
    }
    fn start_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    fn start_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        let _ = start_utc_ms;
        self.start_boundary(candidate_id, offset_ms)
    }
    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn on_item_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    fn on_item_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        let _ = start_utc_ms;
        self.on_item_boundary(candidate_id, offset_ms)
    }
    /// Live playback position as (candidate, offset, occurrence
    /// start). The default reports none (test fakes); production
    /// forwards the supervisor position.
    fn current_position(&self) -> StationPositionFuture<'_> { Box::pin(std::future::ready(None)) }
    /// Position saved when the pipeline paused on idle.
    fn paused_position(&self) -> StationPositionFuture<'_> { Box::pin(std::future::ready(None)) }
    /// Session id of the installed pipeline session, or 0 when no
    /// session runs. Boundary callbacks carry the emitting
    /// session id so stale callbacks from a replaced runtime can
    /// be rejected.
    fn session_id(&self) -> StationSessionIdFuture<'_> { Box::pin(std::future::ready(0)) }
    fn fanout(&self) -> RingFanout<Vec<u8>>;
    fn codec(&self) -> CodecKind;
}

/// Fan-out and codec access of one pipeline implementation.
trait PipelineFanout {
    fn fanout(&self) -> RingFanout<Vec<u8>>;
    fn codec(&self) -> CodecKind;
}

impl PipelineFanout for AudioPipeline {
    fn fanout(&self) -> RingFanout<Vec<u8>> { AudioPipeline::fanout(self) }

    fn codec(&self) -> CodecKind { self.settings().codec }
}

struct SupervisorRuntime<P: tuliprox_channels::Pipeline + PipelineFanout + 'static>
where
    P::Handle: Send,
{
    supervisor: Arc<ChannelSupervisor<P>>,
    pipeline: Arc<P>,
}

impl<P: tuliprox_channels::Pipeline + PipelineFanout + 'static> StationRuntime for SupervisorRuntime<P>
where
    P::Handle: Send,
{
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.subscribe(candidate_id, offset_ms))
    }

    fn subscribe_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.subscribe_at(candidate_id, offset_ms, start_utc_ms))
    }

    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.supervisor);
        Box::pin(async move { supervisor.unsubscribe().await })
    }

    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(self.supervisor.is_running())
    }

    fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            self.supervisor.status().await.state == tuliprox_channels::supervisor::SupervisorRuntimeState::Starting
        })
    }

    fn is_transitioning(&self) -> bool { self.supervisor.is_transitioning() }

    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        Box::pin(self.supervisor.subscriber_count())
    }

    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.seed_subscribers(count))
    }

    fn start_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.start_boundary(candidate_id, offset_ms))
    }

    fn start_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.start_boundary_at(candidate_id, offset_ms, start_utc_ms))
    }

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.mark_stopped())
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.stop())
    }

    fn on_item_boundary<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.on_item_boundary(candidate_id, offset_ms))
    }

    fn on_item_boundary_at<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.supervisor.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms))
    }

    fn current_position(&self) -> StationPositionFuture<'_> { Box::pin(self.supervisor.current_position()) }

    fn paused_position(&self) -> StationPositionFuture<'_> { Box::pin(self.supervisor.paused_position()) }

    fn seed_paused_position<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move { self.supervisor.seed_paused_position(candidate_id, offset_ms, start_utc_ms).await })
    }

    fn session_id(&self) -> StationSessionIdFuture<'_> { Box::pin(self.supervisor.handle_session_id()) }

    fn fanout(&self) -> RingFanout<Vec<u8>> { self.pipeline.fanout() }

    fn codec(&self) -> CodecKind { self.pipeline.codec() }
}

/// Builds one station runtime from the current station facts. The
/// production builder wraps the audio pipeline; tests substitute a
/// fake pipeline through the same signature. A shared fan-out lets
/// a rebuilt pipeline keep feeding listeners that stayed connected.
type RuntimeBuilder = Arc<
    dyn Fn(
            &RadioStationConfig,
            &HashMap<String, RadioTrack>,
            Option<&Playout>,
            TranscodeLimiter,
            Option<RingFanout<Vec<u8>>>,
        ) -> Arc<dyn StationRuntime>
        + Send
        + Sync,
>;

/// Releases one supervisor subscription when the listener goes away.
/// The release runs inside the station lock so a concurrent boundary
/// rebuild sees the exact surviving count before swapping `runtime`,
/// and checks the seeded-transfer chain so a closed format-change
/// listener never unsubscribes from the new-format runtime.
pub struct ListenerGuard {
    station: std::sync::Weak<RadioStation>,
    runtime: Arc<dyn StationRuntime>,
    handle: tokio::runtime::Handle,
}

/// Cancellation-safe subscription reservation, recorded under the
/// station lock before `subscribe_at` runs, so a handoff sees the
/// joining listener in the predecessor chain before it can transfer
/// the subscriber count to the fresh runtime. Dropping uncommitted
/// rolls back only the joined count: `subscribe_at` increments the
/// supervisor count only on the path that returns `Ok`, with no
/// await after the increment, so a failed or cancelled subscribe
/// never counted a subscriber to release.
struct SubscriptionReservation {
    station: std::sync::Weak<RadioStation>,
    runtime: Arc<dyn StationRuntime>,
    handle: tokio::runtime::Handle,
    committed: bool,
}

impl Drop for SubscriptionReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let station = self.station.clone();
        let runtime = Arc::clone(&self.runtime);
        self.handle.spawn(async move {
            if let Some(station) = station.upgrade() {
                let mut inner = station.inner.lock().await;
                inner.note_listener_left(&runtime);
            }
        });
    }
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        let station = self.station.clone();
        let runtime = Arc::clone(&self.runtime);
        // The guard can drop on a thread without a runtime context,
        // so it spawns through the handle captured at listen time.
        self.handle.spawn(async move {
            if let Some(station) = station.upgrade() {
                station.release_listener(&runtime).await;
            } else {
                runtime.unsubscribe().await;
            }
        });
    }
}

/// One opened station listener: the fan-out reader, its release
/// guard, and the station facts the response headers need.
pub struct RadioListener {
    pub reader: FanoutReader<Vec<u8>>,
    pub guard: ListenerGuard,
    pub codec: CodecKind,
    pub station_name: String,
}

type SharedPlayout = Arc<std::sync::Mutex<Playout>>;

/// Replacement schedule and maps built by a boundary refresh before
/// the handoff installs them. The running runtime keeps its previous
/// maps and playout object until the install swaps them under the
/// station lock.
struct StagedPlayout {
    candidates: Vec<PlayoutCandidate>,
    tracks: std::collections::HashMap<String, TrackInfo>,
    #[cfg(test)]
    tracks_test: std::collections::HashMap<String, RadioTrack>,
    playout: SharedPlayout,
    current: Option<(String, u64, Option<u64>)>,
    /// Snapshot to persist when (and only when) the handoff fence
    /// accepts this staged playout. Staging itself never writes
    /// the authoritative file, or a discarded refresh would change
    /// what the station plays after a restart.
    pending_save: Option<(SharedPlayout, u64, tuliprox_channels::PlayoutData)>,
}

enum ListenStep {
    WaitHandoff,
    Subscribe {
        runtime: Arc<dyn StationRuntime>,
        candidate_id: String,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
        station_name: String,
        pin: PendingStartPin,
    },
}

enum BoundaryPhase {
    Delegate(Option<Arc<dyn StationRuntime>>),
    HandoffBusy,
    Prepared {
        fresh: Arc<dyn StationRuntime>,
        format_changed: bool,
        should_start: bool,
        pending_save: Option<(SharedPlayout, u64, tuliprox_channels::PlayoutData)>,
    },
}

struct StationInner {
    station: RadioStationConfig,
    /// The live pipeline handle. It stays resident while the
    /// station plays and through the idle grace; the idle release
    /// drops it after the supervisor stop. A `KeepRunning` station
    /// keeps it resident by design.
    runtime: Option<Arc<dyn StationRuntime>>,
    builder: Option<RuntimeBuilder>,
    limiter: Option<TranscodeLimiter>,
    /// The in-memory schedule. It stays resident while the
    /// station plays and through the idle grace; the idle release
    /// drops it after the supervisor stop. The next listen
    /// reloads the persisted playout through `ensure_playout`.
    playout: Option<SharedPlayout>,
    /// The paused occurrence a `PauseOnIdle` station resumes. The
    /// idle release captures it from the runtime it drops; the
    /// next cold listen copies it and clears this slot once the
    /// fresh runtime is installed. One tuple per station.
    paused_cursor: Option<(String, u64, Option<u64>)>,
    #[cfg(test)]
    tracks: HashMap<String, RadioTrack>,
    publish_generation: u64,
    shared_tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
    shared_candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
    pending_rebuild: bool,
    stopped: bool,
    config_generation: u64,
    handoff_in_progress: Arc<std::sync::Mutex<bool>>,
    /// The runtime a boundary handoff is about to install. A
    /// listener leaving during the handoff unsubscribes here, so
    /// the seeded count on the fresh runtime drops with it.
    handoff_runtime: Option<Arc<dyn StationRuntime>>,
    /// Runtimes whose subscriptions a same-format handoff seeded
    /// into `runtime`, oldest first. A listener guard releases
    /// through this identity chain instead of the fan-out ring:
    /// only a seeded transfer moves a subscription, never a
    /// format change or a fresh rebuild.
    runtime_predecessors: Vec<Arc<dyn StationRuntime>>,
    /// The predecessor chain of `handoff_runtime` while a handoff
    /// is prepared: the current runtime and its own chain.
    handoff_predecessors: Vec<Arc<dyn StationRuntime>>,
    /// Live listeners per joined runtime, keyed by runtime
    /// address. A predecessor entry is pruned once no listener
    /// guard references it, so repeated handoffs cannot grow the
    /// chain beyond the runtimes live listeners actually joined.
    joined_listener_counts: HashMap<usize, usize>,
    /// Cold listens that published the shared track maps and have
    /// not yet subscribed, committed, or failed. While any start is
    /// pending, another listen's failure rollback must not clear
    /// the maps the pending start is about to play from.
    pending_starts: usize,
}

fn runtime_key(runtime: &Arc<dyn StationRuntime>) -> usize { Arc::as_ptr(runtime).cast::<std::ffi::c_void>() as usize }

impl StationInner {
    /// Drops predecessor entries no live listener joined. Their
    /// seeded subscriptions already left with the last listener
    /// that referenced them, so only the identity chain shrinks.
    fn prune_predecessors(&mut self) {
        let counts = &self.joined_listener_counts;
        self.runtime_predecessors.retain(|runtime| counts.get(&runtime_key(runtime)).copied().unwrap_or(0) > 0);
        self.handoff_predecessors.retain(|runtime| counts.get(&runtime_key(runtime)).copied().unwrap_or(0) > 0);
    }

    fn note_listener_joined(&mut self, runtime: &Arc<dyn StationRuntime>) {
        *self.joined_listener_counts.entry(runtime_key(runtime)).or_insert(0) += 1;
    }

    fn note_listener_left(&mut self, runtime: &Arc<dyn StationRuntime>) {
        let key = runtime_key(runtime);
        match self.joined_listener_counts.get_mut(&key) {
            Some(count) if *count > 1 => *count -= 1,
            Some(_) => {
                self.joined_listener_counts.remove(&key);
            }
            None => {}
        }
        self.prune_predecessors();
    }
}

/// Clears the handoff flag on every exit path of a boundary handoff,
/// including cancellation, so listeners never wait on a dead handoff.
struct HandoffGuard {
    flag: Arc<std::sync::Mutex<bool>>,
    notify: Arc<tokio::sync::Notify>,
    armed: bool,
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        if self.armed {
            *self.flag.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            self.notify.notify_waiters();
        }
    }
}

/// Ownership of one pending listen's place in
/// `StationInner::pending_starts`, taken before the shared track
/// maps are published. Dropping it without an explicit release (a
/// cancelled listen future) spawns the same rollback an error path
/// runs, so the maps cannot leak behind a dead listen.
struct PendingStartPin {
    station: std::sync::Weak<RadioStation>,
    /// `None` in the pin of a spawned rollback: a rollback dropped by a
    /// runtime shutdown must not spawn the next one.
    handle: Option<tokio::runtime::Handle>,
    released: bool,
}

impl PendingStartPin {
    fn new(station: &Arc<RadioStation>) -> Self {
        Self { station: Arc::downgrade(station), handle: Some(tokio::runtime::Handle::current()), released: false }
    }
}

impl Drop for PendingStartPin {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let (Some(handle), Some(station)) = (self.handle.take(), self.station.upgrade()) else {
            return;
        };
        let mut pin = Self { station: self.station.clone(), handle: None, released: false };
        handle.spawn(async move { station.release_pending_start(&mut pin, true).await });
    }
}

/// Whether a pending-rebuild handoff adopts the replacement
/// schedule's current item instead of starting at the hook
/// boundary. The feeder can report the start of the next track
/// while the wall clock still falls inside the previous one;
/// adopting that earlier occurrence would restart the previous
/// track, so an upcoming hook item the schedule still contains
/// is kept. A hook item the refresh already passed moves forward
/// to the current item, unless the feeder still plays exactly
/// that occurrence (a station resumed behind the wall clock on
/// its paused cursor): then the occurrence the listener hears
/// now stays the start, or the resumed track would be skipped.
fn live_replacement_adopt_decision(
    hook_start: Option<u64>,
    current_start: Option<u64>,
    same_position: bool,
    feeder_on_hook: bool,
    hook_contained: bool,
) -> bool {
    match (hook_start, current_start) {
        (Some(hook), Some(current)) if current < hook => !hook_contained,
        (Some(hook), Some(current)) => {
            if feeder_on_hook && current > hook && hook_contained {
                return false;
            }
            current != hook || !same_position
        }
        _ => !same_position,
    }
}

/// One configured station and its lazy pipeline runtime.
pub struct RadioStation {
    id: String,
    inner: Mutex<StationInner>,
    app_state_ref: std::sync::Mutex<Option<std::sync::Weak<AppState>>>,
    handoff_notify: Arc<tokio::sync::Notify>,
    /// Serializes playout snapshot writes so an older commit can
    /// never overwrite a newer one on disk.
    playout_save_lock: Arc<tokio::sync::Mutex<()>>,
    #[cfg(test)]
    boundary_gate: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    #[cfg(test)]
    boundary_reached: Arc<tokio::sync::Notify>,
}

impl RadioStation {
    fn new(id: String, station: RadioStationConfig) -> Self {
        Self {
            id,
            inner: Mutex::new(StationInner {
                station,
                runtime: None,
                builder: None,
                limiter: None,
                playout: None,
                paused_cursor: None,
                #[cfg(test)]
                tracks: HashMap::new(),
                publish_generation: 0,
                shared_tracks: Arc::new(std::sync::RwLock::new(HashMap::new())),
                shared_candidates: Arc::new(std::sync::RwLock::new(Vec::new())),
                pending_rebuild: false,
                pending_starts: 0,
                stopped: false,
                config_generation: 0,
                handoff_in_progress: Arc::new(std::sync::Mutex::new(false)),
                handoff_runtime: None,
                runtime_predecessors: Vec::new(),
                handoff_predecessors: Vec::new(),
                joined_listener_counts: HashMap::new(),
            }),
            app_state_ref: std::sync::Mutex::new(None),
            handoff_notify: Arc::new(tokio::sync::Notify::new()),
            playout_save_lock: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(test)]
            boundary_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            boundary_reached: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn id(&self) -> &str { &self.id }

    fn set_app_state(&self, app_state: std::sync::Weak<AppState>) {
        *self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(app_state);
    }

    fn app_state(&self) -> Option<Arc<AppState>> {
        let slot = self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().and_then(std::sync::Weak::upgrade)
    }

    #[cfg(test)]
    async fn current_runtime(&self) -> Option<Arc<dyn StationRuntime>> { self.inner.lock().await.runtime.clone() }

    async fn release_listener(self: &Arc<Self>, joined_runtime: &Arc<dyn StationRuntime>) {
        let mut inner = self.inner.lock().await;
        // Resolve through the seeded-transfer identity chain: a
        // same-format handoff moved this subscription onto the
        // fresh runtime, a format change or a fresh rebuild did
        // not. The fan-out ring cannot tell those apart.
        let in_chain = |runtime: &Arc<dyn StationRuntime>, predecessors: &[Arc<dyn StationRuntime>]| {
            Arc::ptr_eq(runtime, joined_runtime)
                || predecessors.iter().any(|predecessor| Arc::ptr_eq(predecessor, joined_runtime))
        };
        let handoff_active = *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let target = match &inner.handoff_runtime {
            Some(fresh) if handoff_active && in_chain(fresh, &inner.handoff_predecessors) => Arc::clone(fresh),
            _ => match inner.runtime.as_ref() {
                Some(current) if in_chain(current, &inner.runtime_predecessors) => Arc::clone(current),
                _ => Arc::clone(joined_runtime),
            },
        };
        let publish_generation = inner.publish_generation;
        let keep_running = matches!(inner.station.idle, RadioIdle::KeepRunning);
        // The target is resolved above; only now may this leaving
        // listener stop keeping its joined runtime in the chain.
        inner.note_listener_left(joined_runtime);
        target.unsubscribe().await;
        if keep_running || target.subscriber_count().await > 0 {
            return;
        }
        drop(inner);
        // The supervisor stops the pipeline after its idle grace.
        // Release the published track maps then, fenced on the
        // publish generation so a listen that republished since
        // this release keeps its maps.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let station_ref = Arc::downgrade(self);
            handle.spawn(async move {
                Self::release_shared_maps_after_idle(station_ref, target, publish_generation).await;
            });
        }
    }

    /// Clears the shared track maps, the playout object, and the
    /// runtime handle once the supervisor idle stop landed for
    /// the runtime captured at the last release. A newer publish,
    /// a replacement runtime, a running handoff, or a stopped
    /// station fences the release off. A `KeepRunning` station
    /// keeps its playout and runtime resident by design.
    async fn release_shared_maps_after_idle(
        station_ref: std::sync::Weak<RadioStation>,
        runtime: Arc<dyn StationRuntime>,
        publish_generation: u64,
    ) {
        let grace = tuliprox_channels::SupervisorConfig::default().idle_grace;
        tokio::time::sleep(grace).await;
        for _ in 0..40 {
            let Some(station) = station_ref.upgrade() else { return };
            // Cheap pre-check outside the lock. The reads under
            // the lock decide: a listener can complete its start
            // and subscribe between the pre-check and the lock.
            if runtime.subscriber_count().await != 0
                || runtime.is_running().await
                || runtime.is_starting().await
                || runtime.is_transitioning()
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let cleared = {
                let mut inner = station.inner.lock().await;
                if inner.stopped
                    || inner.publish_generation != publish_generation
                    || !inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &runtime))
                {
                    return;
                }
                if matches!(inner.station.idle, RadioIdle::KeepRunning)
                    || inner.pending_starts > 0
                    || *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                    || runtime.subscriber_count().await != 0
                    || runtime.is_running().await
                    || runtime.is_starting().await
                    || runtime.is_transitioning()
                {
                    false
                } else {
                    // A dirty playout reaches disk before the drop,
                    // through the snapshot save. The drop needs the
                    // same playout object installed and unchanged
                    // and still idle after the save; a mutation
                    // landing during the save keeps the object
                    // resident for the next retry.
                    let mut ready = true;
                    let dirty = inner.playout.as_ref().and_then(|shared| {
                        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.is_dirty().then(|| (Arc::clone(shared), guard.mutation_generation(), guard.data()))
                    });
                    if let Some((shared, generation, data)) = dirty {
                        match station.app_state().map(|state| state.app_config.config.load().storage_dir.clone()) {
                            Some(storage_dir) => {
                                station.save_playout_snapshot(&storage_dir, &shared, generation, &data).await;
                                ready = inner.playout.as_ref().is_some_and(|current| Arc::ptr_eq(current, &shared))
                                    && !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty()
                                    && runtime.subscriber_count().await == 0
                                    && !runtime.is_running().await
                                    && !runtime.is_starting().await
                                    && !runtime.is_transitioning();
                            }
                            None => ready = false,
                        }
                    }
                    if ready {
                        let paused_cursor = runtime.paused_position().await;
                        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                        inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                        #[cfg(test)]
                        inner.tracks.clear();
                        if matches!(inner.station.idle, RadioIdle::PauseOnIdle) {
                            inner.paused_cursor = paused_cursor;
                        }
                        inner.playout = None;
                        inner.runtime = None;
                        inner.prune_predecessors();
                        true
                    } else {
                        false
                    }
                }
            };
            if cleared {
                if let Some(state) = station.app_state() {
                    state.radio.expire_catalog_if_stale().await;
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    fn playout_directory(storage_dir: &str) -> PathBuf { Path::new(storage_dir).join("channels").join("radio") }

    fn playout_file_name(&self) -> String { format!("{}.json", channel_dir_name(&self.id)) }

    /// Persists one playout snapshot and marks it saved only when
    /// the shared playout still is that snapshot. A replacement
    /// landing during the save restarts at generation 1, so the
    /// generation alone cannot tell the snapshots apart.
    async fn save_playout_snapshot(
        &self,
        storage_dir: &str,
        shared: &SharedPlayout,
        generation: u64,
        data: &tuliprox_channels::PlayoutData,
    ) {
        let _save_guard = self.playout_save_lock.lock().await;
        match Playout::save_data(&Self::playout_directory(storage_dir), &self.playout_file_name(), data).await {
            Ok(()) => {
                let mut playout = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if playout.mutation_generation() == generation && playout.data() == *data {
                    playout.mark_saved(generation);
                }
            }
            Err(err) => warn!("radio station {} playout save failed: {err}", self.id),
        }
    }

    /// Builds the replacement schedule and track maps without touching
    /// the live runtime's inputs. The boundary refresh stages through
    /// here so the running feeder keeps reading its own snapshot until
    /// the handoff preparation validates ownership and installs the
    /// staged maps and playout for the fresh runtime.
    async fn stage_playout(
        &self,
        station_config: &RadioStationConfig,
        storage_dir: &str,
        filtered: &[RadioTrack],
        current_playout: Option<SharedPlayout>,
    ) -> StagedPlayout {
        let candidates: Vec<PlayoutCandidate> = filtered
            .iter()
            .map(|track| {
                let mut candidate =
                    PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                        .with_group(track.album_artist.clone());
                if let Some(number) = track.track_no {
                    candidate =
                        candidate.with_order_key(tuliprox_channels::OrderKey::track(number, track.title.clone()));
                }
                candidate
            })
            .collect();
        let resolver = StaticResolver::new(candidates.clone());
        let resolved_candidates = resolver.resolve();
        let now = now_ms();
        let directory = Self::playout_directory(storage_dir);
        let file_name = self.playout_file_name();
        let mut playout = match current_playout {
            Some(shared) => shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            None => match Playout::load_playout(&directory, &file_name, &resolved_candidates).await {
                Ok(Some(playout)) => playout,
                Ok(None) => {
                    Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now)
                }
                Err(err) => {
                    warn!("radio station {} playout load failed: {err}", self.id);
                    Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now)
                }
            },
        };
        if !enumerator_kind_matches(station_config.order, &playout.data().enumerator) {
            playout = Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now);
        }
        let known_ids: std::collections::HashSet<&str> =
            filtered.iter().map(|track| track.candidate_id.as_str()).collect();
        playout.ensure_horizon(&resolver, now);
        if let Some((item, _)) = playout.item_at(now) {
            if !known_ids.contains(item.candidate_id.as_str()) {
                playout = Playout::build(&resolver, enumerator_for(station_config.order, station_seed(&self.id)), now);
                playout.ensure_horizon(&resolver, now);
            }
        }
        let current =
            playout.item_at(now).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)));
        let shared = Arc::new(std::sync::Mutex::new(playout));
        let pending_save = {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.is_dirty().then(|| (Arc::clone(&shared), guard.mutation_generation(), guard.data()))
        };
        StagedPlayout {
            pending_save,
            candidates,
            tracks: filtered
                .iter()
                .map(|track| {
                    (
                        track.candidate_id.clone(),
                        TrackInfo::new(
                            track.path.clone(),
                            tuliprox_channels::audio::pipeline::format_track_title(&track.artist, &track.title),
                            track.duration_ms,
                        ),
                    )
                })
                .collect(),
            #[cfg(test)]
            tracks_test: filtered.iter().map(|track| (track.candidate_id.clone(), track.clone())).collect(),
            playout: shared,
            current,
        }
    }

    /// Loads the persisted playout or builds one over the snapshot,
    /// extends its horizon, and persists only when created, pruned,
    /// Extends the horizon for this listen and returns the instant
    /// its current item resolves at: a paused resume keeps the
    /// segment after the paused occurrence instead of pruning at
    /// wall-clock now, and resolves there because the bounded
    /// refill may not reach the wall clock after a long pause.
    fn apply_playout_horizon(
        playout: &mut Playout,
        resolver: &StaticResolver,
        prune_before_ms: Option<u64>,
        now: u64,
    ) -> u64 {
        match prune_before_ms {
            Some(prune_before) if prune_before < now => {
                playout.ensure_horizon_pruned_before(resolver, now, prune_before);
                prune_before
            }
            _ => {
                playout.ensure_horizon(resolver, now);
                now
            }
        }
    }

    /// The playout item covering one schedule instant, as the
    /// subscribe and now-playing positions consume it.
    fn playout_current_item(playout: &Playout, at_ms: u64) -> Option<(String, u64, Option<u64>)> {
        playout.item_at(at_ms).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
    }

    /// or extended. A cached or persisted enumerator whose kind does
    /// not match the configured order rebuilds, and a playout whose
    /// current item left the snapshot rebuilds from now: horizon
    /// extension protects the current item, so it would otherwise
    /// keep playing a track the live maps no longer hold. Returns
    /// the item covering now plus whether the playout was rebuilt
    /// or freshly installed by this call. With `publish_shared`
    /// off (now-playing polls) the snapshot only drives the
    /// playout; the live track maps stay untouched.
    async fn ensure_playout(
        &self,
        inner: &mut StationInner,
        storage_dir: &str,
        filtered: &[RadioTrack],
        publish_shared: bool,
        prune_before_ms: Option<u64>,
    ) -> (Option<(String, u64, Option<u64>)>, bool) {
        let candidates: Vec<PlayoutCandidate> = filtered
            .iter()
            .map(|track| {
                let mut candidate =
                    PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                        .with_group(track.album_artist.clone());
                if let Some(number) = track.track_no {
                    candidate =
                        candidate.with_order_key(tuliprox_channels::OrderKey::track(number, track.title.clone()));
                }
                candidate
            })
            .collect();
        let resolver = StaticResolver::new(candidates.clone());
        let resolved_candidates = resolver.resolve();
        if publish_shared {
            {
                let mut slot = inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = candidates;
            }
            {
                let mut slot = inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = filtered
                    .iter()
                    .map(|track| {
                        (
                            track.candidate_id.clone(),
                            TrackInfo::new(
                                track.path.clone(),
                                tuliprox_channels::audio::pipeline::format_track_title(&track.artist, &track.title),
                                track.duration_ms,
                            ),
                        )
                    })
                    .collect();
            }
            inner.publish_generation = inner.publish_generation.saturating_add(1);
            #[cfg(test)]
            {
                inner.tracks = filtered.iter().map(|track| (track.candidate_id.clone(), track.clone())).collect();
            }
        }
        let now = now_ms();
        let mut rebuilt = false;
        if inner.playout.is_none() {
            rebuilt = true;
            let directory = Self::playout_directory(storage_dir);
            let file_name = self.playout_file_name();
            let built = match Playout::load_playout(&directory, &file_name, &resolved_candidates).await {
                Ok(Some(playout)) => playout,
                Ok(None) => Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now),
                Err(err) => {
                    warn!("radio station {} playout load failed: {err}", self.id);
                    Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now)
                }
            };
            inner.playout = Some(Arc::new(std::sync::Mutex::new(built)));
        }
        let Some(shared_playout) = inner.playout.clone() else { return (None, rebuilt) };
        let order_mismatch = {
            let playout = shared_playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            !enumerator_kind_matches(inner.station.order, &playout.data().enumerator)
        };
        if order_mismatch {
            let built = Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now);
            inner.playout = Some(Arc::new(std::sync::Mutex::new(built)));
            rebuilt = true;
        }
        let shared_playout = inner.playout.clone().unwrap_or(shared_playout);
        let known_ids: std::collections::HashSet<&str> =
            filtered.iter().map(|track| track.candidate_id.as_str()).collect();
        let (save_info, current) = {
            let mut playout = shared_playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let current_at = Self::apply_playout_horizon(&mut playout, &resolver, prune_before_ms, now);
            let current = Self::playout_current_item(&playout, current_at);
            if let Some((candidate_id, _, _)) = current.as_ref() {
                if !known_ids.contains(candidate_id.as_str()) {
                    *playout =
                        Playout::build(&resolver, enumerator_for(inner.station.order, station_seed(&self.id)), now);
                    playout.ensure_horizon(&resolver, now);
                    rebuilt = true;
                }
            }
            let save_info = playout.is_dirty().then(|| (playout.mutation_generation(), playout.data()));
            let current = Self::playout_current_item(&playout, current_at);
            (save_info, current)
        };
        if let Some((gen, data)) = save_info {
            self.save_playout_snapshot(storage_dir, &shared_playout, gen, &data).await;
        }
        (current, rebuilt)
    }

    fn audio_settings(station: &RadioStationConfig) -> AudioSettings {
        AudioSettings {
            codec: match station.format {
                RadioFormat::Mp3 => CodecKind::Mp3,
                RadioFormat::Aac => CodecKind::Aac,
            },
            bitrate_kbps: u32::from(station.bitrate_kbps),
            ..AudioSettings::default()
        }
    }

    fn supervisor_config(station: &RadioStationConfig) -> tuliprox_channels::SupervisorConfig {
        tuliprox_channels::SupervisorConfig {
            idle_policy: match station.idle {
                RadioIdle::OnDemand => IdlePolicy::OnDemand,
                RadioIdle::PauseOnIdle => IdlePolicy::PauseOnIdle,
                RadioIdle::KeepRunning => IdlePolicy::KeepRunning,
            },
            ..tuliprox_channels::SupervisorConfig::default()
        }
    }

    fn build_runtime(
        station: &RadioStationConfig,
        shared_tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
        shared_candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
        playout: Option<SharedPlayout>,
        limiter: TranscodeLimiter,
        shared_fanout: Option<RingFanout<Vec<u8>>>,
        station_ref: &std::sync::Weak<RadioStation>,
    ) -> Arc<dyn StationRuntime> {
        let settings = Self::audio_settings(station);
        Self::build_runtime_with_settings(
            station,
            shared_tracks,
            shared_candidates,
            playout,
            limiter,
            shared_fanout,
            station_ref,
            settings,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_runtime_with_settings(
        station: &RadioStationConfig,
        shared_tracks: Arc<std::sync::RwLock<HashMap<String, TrackInfo>>>,
        shared_candidates: Arc<std::sync::RwLock<Vec<PlayoutCandidate>>>,
        playout: Option<SharedPlayout>,
        limiter: TranscodeLimiter,
        shared_fanout: Option<RingFanout<Vec<u8>>>,
        station_ref: &std::sync::Weak<RadioStation>,
        settings: AudioSettings,
    ) -> Arc<dyn StationRuntime> {
        let source: Arc<dyn TrackSource> = Arc::new(LiveTrackSource { tracks: shared_tracks });
        let resolver: Arc<dyn CollectionResolver> = Arc::new(LiveCollectionResolver { candidates: shared_candidates });
        let playout = playout.unwrap_or_else(|| {
            Arc::new(std::sync::Mutex::new(Playout::build(
                &StaticResolver::default(),
                tuliprox_channels::AnyEnumerator::chronological(),
                now_ms(),
            )))
        });
        let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(settings.fanout_capacity));
        let pipeline = Arc::new(AudioPipeline::with_fanout(settings, source, resolver, playout, Some(limiter), fanout));
        // Production boundary driver: the feeder reports every
        // track transition, and the station applies a pending
        // encoder rebuild at exactly that boundary.
        let hook_station = station_ref.clone();
        let hook_handle = tokio::runtime::Handle::try_current().ok();
        let transition_handle = hook_handle.clone();
        pipeline.set_transition_hook(Arc::new(
            move |session_id: u64, candidate_id: String, offset_ms: u64, start_utc_ms: Option<u64>| {
                if let Some(station) = hook_station.upgrade() {
                    let handle = transition_handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
                    if let Some(handle) = handle {
                        handle.spawn(async move {
                            let _ =
                                station.on_item_boundary_from(session_id, &candidate_id, offset_ms, start_utc_ms).await;
                        });
                    }
                }
            },
        ));
        let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), Self::supervisor_config(station));
        // An encoder that exits on its own reports the failure to
        // its supervisor so it clears the handle and backs off.
        let sup_weak = Arc::downgrade(&supervisor);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(supervisor) = sup_weak.upgrade() {
                let handle = hook_handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
                if let Some(handle) = handle {
                    handle.spawn(async move { supervisor.report_failure_for(session_id).await });
                }
            }
        }));
        Arc::new(SupervisorRuntime { supervisor, pipeline })
    }

    /// Builds the next runtime from the station facts in `inner`:
    /// the test builder when one is installed, the audio pipeline
    /// otherwise.
    fn build_runtime_for(
        inner: &StationInner,
        limiter: TranscodeLimiter,
        shared_fanout: Option<RingFanout<Vec<u8>>>,
        station_ref: &std::sync::Weak<RadioStation>,
    ) -> Arc<dyn StationRuntime> {
        match inner.builder.as_ref() {
            Some(builder) => {
                let snapshot =
                    inner.playout.as_ref().map(|p| p.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone());
                #[cfg(test)]
                let tracks = &inner.tracks;
                #[cfg(not(test))]
                let empty_tracks = HashMap::new();
                #[cfg(not(test))]
                let tracks = &empty_tracks;
                builder(&inner.station, tracks, snapshot.as_ref(), limiter, shared_fanout)
            }
            None => Self::build_runtime(
                &inner.station,
                Arc::clone(&inner.shared_tracks),
                Arc::clone(&inner.shared_candidates),
                inner.playout.clone(),
                limiter,
                shared_fanout,
                station_ref,
            ),
        }
    }
}

/// The stations of the loaded sources, keyed by stable station id.
fn desired_stations(state: &AppState) -> HashMap<String, (Arc<str>, RadioStationConfig)> {
    let sources = state.app_config.sources.load();
    let mut desired = HashMap::new();
    for input in &sources.inputs {
        if !input.input_type.is_music_radio() || !input.enabled {
            continue;
        }
        if let Some(radio) = input.radio.as_ref() {
            for station in &radio.stations {
                let id = shared::model::radio_station_id(&input.name, &station.name);
                desired.insert(id, (Arc::clone(&input.name), station.clone()));
            }
        }
    }
    desired
}

fn radio_permits(config: &Config) -> usize {
    usize::from(config.library.as_ref().map_or(4, |library| library.max_radio_transcodes))
}

/// The cached catalog snapshot cell, shared with the TTL expiry
/// timer armed at store time.
type CatalogSnapshotCell = Arc<Mutex<Option<(tokio::time::Instant, Arc<Vec<RadioTrack>>)>>>;

/// Shared radio state of the server: the station registry, the
/// global transcode limiter, and a short-lived catalog snapshot.
pub struct RadioRegistry {
    stations: Mutex<HashMap<String, Arc<RadioStation>>>,
    limiter: Mutex<TranscodeLimiter>,
    catalog: CatalogSnapshotCell,
    catalog_generation: Arc<Mutex<u64>>,
    catalog_load: Arc<Mutex<()>>,
    sync_lock: Mutex<()>,
    stopped: std::sync::atomic::AtomicBool,
}

impl RadioRegistry {
    pub fn new(permits: usize) -> Self {
        Self {
            stations: Mutex::new(HashMap::new()),
            limiter: Mutex::new(TranscodeLimiter::new(permits)),
            catalog: Arc::new(Mutex::new(None)),
            catalog_generation: Arc::new(Mutex::new(0)),
            catalog_load: Arc::new(Mutex::new(())),
            sync_lock: Mutex::new(()),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn from_config(config: &Config) -> Self { Self::new(radio_permits(config)) }

    async fn limiter(&self) -> TranscodeLimiter { self.limiter.lock().await.clone() }

    /// The whole scanned music catalog, refreshed outside its TTL.
    /// A disabled or unreadable library reads as an empty catalog.
    /// A scan that started before an invalidation never overwrites
    /// the fresher state; it rescans instead.
    pub async fn catalog(&self, app_config: &AppConfig) -> Arc<Vec<RadioTrack>> {
        loop {
            {
                let cached = self.catalog.lock().await;
                if let Some((at, tracks)) = cached.as_ref() {
                    if at.elapsed() < CATALOG_TTL {
                        return Arc::clone(tracks);
                    }
                }
            }
            // Shutdown is terminal for catalog loads: a scan that
            // loses its store fence to shutdown must not retry
            // with the shutdown generation and repopulate the
            // cache shutdown just cleared.
            if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                return Arc::new(Vec::new());
            }
            // Single-flight per scan: the load gate serializes misses
            // so concurrent callers share one library scan instead of
            // materializing one catalog each. Waiters recheck the
            // cache under the gate and take the winner's snapshot.
            let _load_guard = self.catalog_load.lock().await;
            {
                let mut cached = self.catalog.lock().await;
                if let Some((at, tracks)) = cached.as_ref() {
                    if at.elapsed() < CATALOG_TTL {
                        return Arc::clone(tracks);
                    }
                }
                *cached = None;
            }
            let generation = *self.catalog_generation.lock().await;
            // Reload the config on every attempt: a retry after an
            // invalidation must not rescan with the config snapshot
            // the caller took before the reload landed.
            let config = app_config.config.load();
            let tracks = Arc::new(load_music_catalog(&config).await);
            if self.store_catalog_if_current(generation, Arc::clone(&tracks)).await {
                return tracks;
            }
        }
    }

    /// Drops the cached catalog snapshot so the next listen re-reads
    /// the scanned library. In-flight scans started earlier lose
    /// their store fence and rescan.
    pub async fn invalidate_catalog(&self) {
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        *self.catalog.lock().await = None;
    }

    /// Releases the cached catalog snapshot once its TTL passed,
    /// so an idle server does not hold the whole catalog between
    /// listens. Returns whether a snapshot was released.
    pub async fn expire_catalog_if_stale(&self) -> bool {
        let mut cached = self.catalog.lock().await;
        let expired = cached.as_ref().is_some_and(|(at, _)| at.elapsed() >= CATALOG_TTL);
        if expired {
            *cached = None;
        }
        expired
    }

    async fn store_catalog_if_current(&self, generation: u64, tracks: Arc<Vec<RadioTrack>>) -> bool {
        let current = self.catalog_generation.lock().await;
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) || *current != generation {
            return false;
        }
        let stored_at = tokio::time::Instant::now();
        *self.catalog.lock().await = Some((stored_at, tracks));
        drop(current);
        // Arm the TTL expiry at store time: an idle server must not
        // hold the whole catalog between listens, and no later call
        // is guaranteed to run the expiry check. The timer expires
        // only the snapshot it was armed for, fenced on the scan
        // generation, so a fresher snapshot keeps its own timer.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let catalog = Arc::clone(&self.catalog);
            let catalog_generation = Arc::clone(&self.catalog_generation);
            handle.spawn(async move {
                tokio::time::sleep_until(stored_at + CATALOG_TTL).await;
                if *catalog_generation.lock().await != generation {
                    return;
                }
                let mut cached = catalog.lock().await;
                if cached.as_ref().is_some_and(|(at, _)| *at == stored_at) {
                    *cached = None;
                }
            });
        }
        true
    }

    pub async fn station(&self, station_id: &str) -> Option<Arc<RadioStation>> {
        self.stations.lock().await.get(station_id).cloned()
    }

    pub async fn station_count(&self) -> usize { self.stations.lock().await.len() }

    /// Codec and station name for `HEAD` responses, without starting any pipeline.
    /// The codec is the one `GET` would join: a running runtime
    /// keeps serving until the boundary handoff installs the
    /// configured format, and a handoff in flight serves its fresh
    /// runtime next. An idle or missing runtime would be built
    /// from the configured format at the next listen.
    pub async fn station_head_info(&self, station_id: &str) -> Option<(CodecKind, String)> {
        let station = self.station(station_id).await?;
        let inner = station.inner.lock().await;
        let configured = match inner.station.format {
            RadioFormat::Mp3 => CodecKind::Mp3,
            RadioFormat::Aac => CodecKind::Aac,
        };
        let handoff_busy = *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let codec = if handoff_busy {
            inner.handoff_runtime.as_ref().map_or(configured, |runtime| runtime.codec())
        } else {
            match inner.runtime.as_ref() {
                Some(runtime)
                    if !inner.pending_rebuild || runtime.is_running().await || runtime.is_starting().await =>
                {
                    runtime.codec()
                }
                _ => configured,
            }
        };
        Some((codec, inner.station.name.to_string()))
    }

    /// Stops every registered station so encoders reap and connected
    /// listener bodies finish before server connections drain.
    /// Serialized with `sync`: a sync that started earlier finishes
    /// first, then the drain removes whatever it registered.
    pub async fn shutdown(&self) {
        let _sync_guard = self.sync_lock.lock().await;
        self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        *self.catalog.lock().await = None;
        let stations: Vec<Arc<RadioStation>> = {
            let mut stations = self.stations.lock().await;
            stations.drain().map(|(_, station)| station).collect()
        };
        futures::future::join_all(stations.into_iter().map(|station| async move { station.stop().await })).await;
    }

    /// Applies the loaded sources: removed stations stop and lose
    /// their playout file, changed stations keep their pipeline and
    /// restart at the next item boundary, new stations register
    /// without starting anything. Serialized with `shutdown` and
    /// other syncs so a late sync cannot resurrect stopped stations.
    pub async fn sync(&self, state: &AppState) {
        let _sync_guard = self.sync_lock.lock().await;
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let desired = desired_stations(state);
        let permits = radio_permits(&state.app_config.config.load());
        {
            let limiter = self.limiter.lock().await;
            if limiter.permits() != permits {
                limiter.set_permits(permits);
            }
        }
        self.invalidate_catalog().await;
        let storage_dir = state.app_config.config.load().storage_dir.clone();
        let mut stations = self.stations.lock().await;
        let mut removed: Vec<Arc<RadioStation>> = Vec::new();
        stations.retain(|id, station| {
            if desired.contains_key(id) {
                true
            } else {
                removed.push(Arc::clone(station));
                false
            }
        });
        drop(stations);
        // Stop removed stations together: one encoder stuck in its
        // stop must not hold the remaining stops (and a reload under
        // the save lock) behind its full timeout each.
        futures::future::join_all(removed.iter().map(|station| station.stop())).await;
        futures::future::join_all(removed.iter().map(|station| async {
            let playout_path = RadioStation::playout_directory(&storage_dir).join(station.playout_file_name());
            let _ = tokio::fs::remove_file(playout_path).await;
        }))
        .await;
        let mut stations = self.stations.lock().await;
        for (id, (_input_name, config)) in desired {
            match stations.get(&id) {
                Some(existing) => {
                    let existing = Arc::clone(existing);
                    drop(stations);
                    existing.apply_config(config).await;
                    stations = self.stations.lock().await;
                }
                None => {
                    stations.insert(id.clone(), Arc::new(RadioStation::new(id, config)));
                }
            }
        }
    }

    /// Points every station at the live app state so boundary
    /// rebuilds can re-resolve tracks after a filter change.
    /// Owners holding the `Arc<AppState>` call this after `sync`.
    pub async fn bind_app_state(&self, state: &Arc<AppState>) {
        let stations: Vec<Arc<RadioStation>> = self.stations.lock().await.values().cloned().collect();
        for station in stations {
            station.set_app_state(Arc::downgrade(state));
        }
    }

    /// Opens one listener on a station: resolves the collection,
    /// subscribes to the supervisor (lazy start), and joins the
    /// fan-out at the live edge.
    pub async fn listen(&self, state: &AppState, station_id: &str) -> Result<RadioListener, RadioListenError> {
        let station = self.station(station_id).await.ok_or(RadioListenError::UnknownStation)?;
        station.listen(self, state).await
    }

    /// The track the station plays now, without starting its pipeline.
    pub async fn now_playing(&self, state: &AppState, station_id: &str) -> Option<MusicRadioNowPlayingDto> {
        let station = self.station(station_id).await?;
        station.now_playing(self, state).await
    }
}

impl RadioStation {
    async fn filtered_tracks(
        &self,
        registry: &RadioRegistry,
        state: &AppState,
        station: &RadioStationConfig,
    ) -> Arc<Vec<RadioTrack>> {
        let catalog = registry.catalog(&state.app_config).await;
        let parsed_fallback;
        let filter = match station.t_filter.as_ref() {
            Some(filter) => Some(filter),
            None => match station.filter.as_deref() {
                Some(text) => {
                    let sources = state.app_config.sources.load();
                    match get_filter(text, sources.templates.as_deref()) {
                        Ok(filter) => {
                            parsed_fallback = filter;
                            Some(&parsed_fallback)
                        }
                        Err(err) => {
                            warn!("radio station {} filter does not parse: {err}", self.id);
                            return Arc::new(Vec::new());
                        }
                    }
                }
                None => None,
            },
        };
        // A filter-less station reuses the cached catalog snapshot
        // directly instead of deep-cloning every track per request.
        match filter {
            None => catalog,
            Some(filter) => Arc::new(filter_tracks(&catalog, Some(filter), &station.name)),
        }
    }

    async fn listen(
        self: &Arc<Self>,
        registry: &RadioRegistry,
        state: &AppState,
    ) -> Result<RadioListener, RadioListenError> {
        for _attempt in 0..3 {
            let (station_config, generation) = {
                let inner = self.inner.lock().await;
                (inner.station.clone(), inner.config_generation)
            };
            let filtered = self.filtered_tracks(registry, state, &station_config).await;
            let storage_dir = state.app_config.config.load().storage_dir.clone();
            let limiter = registry.limiter().await;
            match self.listen_on_tracks_fenced(filtered, limiter, &storage_dir, generation).await {
                Err(RadioListenError::Unavailable(message)) if message == STALE_CONFIG_MESSAGE => {}
                other => return other,
            }
        }
        Err(RadioListenError::Unavailable(STALE_CONFIG_MESSAGE.to_string()))
    }

    /// Opens a listener over an already resolved collection. The
    /// runtime builds lazily on the first listen and rebuilds after
    /// an idle stop when a reload marked it pending. While the
    /// pipeline runs, a pending rebuild waits for the next item
    /// boundary instead of switching mid-item.
    #[cfg(test)]
    async fn listen_on_tracks(
        self: &Arc<Self>,
        filtered: Vec<RadioTrack>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
    ) -> Result<RadioListener, RadioListenError> {
        self.listen_on_tracks_inner(Arc::new(filtered), limiter, storage_dir, None).await
    }

    /// Opens a listener only while the station config still matches
    /// the generation the tracks resolved under.
    async fn listen_on_tracks_fenced(
        self: &Arc<Self>,
        filtered: Arc<Vec<RadioTrack>>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        expected_generation: u64,
    ) -> Result<RadioListener, RadioListenError> {
        self.listen_on_tracks_inner(filtered, limiter, storage_dir, Some(expected_generation)).await
    }

    #[allow(clippy::too_many_lines)]
    async fn listen_on_tracks_inner(
        self: &Arc<Self>,
        filtered: Arc<Vec<RadioTrack>>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        expected_generation: Option<u64>,
    ) -> Result<RadioListener, RadioListenError> {
        let mut stopped_retries = 0u32;
        let handoff_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let notified = self.handoff_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            let step = {
                let mut inner = self.inner.lock().await;
                if inner.stopped {
                    return Err(RadioListenError::UnknownStation);
                }
                if let Some(expected) = expected_generation {
                    if inner.config_generation != expected {
                        return Err(RadioListenError::Unavailable(STALE_CONFIG_MESSAGE.to_string()));
                    }
                }
                if *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                    ListenStep::WaitHandoff
                } else {
                    // A cancelled handoff leaves its fresh runtime
                    // unpublished; drop the stale pointer here.
                    inner.handoff_runtime = None;
                    inner.handoff_predecessors.clear();
                    inner.limiter = Some(limiter.clone());
                    let (is_running, is_starting) = match inner.runtime.as_ref() {
                        Some(runtime) => (runtime.is_running().await, runtime.is_starting().await),
                        None => (false, false),
                    };
                    // A running pipeline is joined as-is, rebuild
                    // pending or not: republishing or pruning its
                    // schedule under the feeder would skip the item
                    // the feeder is about to play (a resumed pause
                    // walks a retained segment the wall clock has
                    // already passed). An empty snapshot must not
                    // turn away a listener the pipeline can serve.
                    // A starting pipeline has no feeder yet and may
                    // have no published position: only join it as-is
                    // when a rebuild is pending, else fall through
                    // to the start path that publishes the playout.
                    let join_running = is_running || (is_starting && inner.pending_rebuild);
                    if filtered.is_empty() && !join_running {
                        return Err(RadioListenError::EmptyCollection);
                    }
                    if !join_running && filtered.iter().all(|track| track.duration_ms == 0) {
                        return Err(RadioListenError::Unavailable(format!(
                            "radio station '{}' tracks have no probed duration ({} track(s) without a duration)",
                            inner.station.name,
                            filtered.len()
                        )));
                    }
                    let mut paused_cursor: Option<(String, u64, Option<u64>)> = None;
                    // Pin this listen before the lock is released: the
                    // idle release must not detach the runtime while a
                    // warm listen still waits to subscribe, a
                    // concurrent listen failing must not clear the
                    // published maps, and cancellation while this
                    // listen waits rolls back here.
                    inner.pending_starts += 1;
                    let mut step_pin = PendingStartPin::new(self);
                    let (candidate_id, offset_ms, start_utc_ms) = if join_running {
                        let live = match inner.runtime.as_ref() {
                            Some(runtime) => runtime.current_position().await,
                            None => None,
                        };
                        let current = live.or_else(|| {
                            inner.playout.as_ref().and_then(|playout| {
                                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard
                                    .item_at(now_ms())
                                    .map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
                            })
                        });
                        match current {
                            Some(current) => current,
                            None => {
                                return Err(RadioListenError::Unavailable("radio pipeline unavailable".to_string()))
                            }
                        }
                    } else {
                        paused_cursor = match inner.runtime.as_ref() {
                            Some(runtime) => runtime.paused_position().await,
                            None => inner.paused_cursor.clone(),
                        };
                        let paused_start = paused_cursor.as_ref().and_then(|(_, _, start)| *start);
                        let (current, _rebuilt) =
                            self.ensure_playout(&mut inner, storage_dir, &filtered, true, paused_start).await;
                        let Some(current) = current else {
                            // ensure_playout already published the maps;
                            // an unplayable collection must not leave
                            // them behind for the process lifetime. The
                            // last pin to leave an idle station clears
                            // them.
                            drop(inner);
                            self.release_pending_start(&mut step_pin, true).await;
                            return Err(RadioListenError::EmptyCollection);
                        };
                        current
                    };
                    if inner.runtime.is_none() || (inner.pending_rebuild && !(is_running || is_starting)) {
                        let fresh = Self::build_runtime_for(&inner, limiter.clone(), None, &Arc::downgrade(self));
                        // Carry the paused cursor into the replacement
                        // when the idle policy and the refreshed
                        // schedule still contain that occurrence, so
                        // the next subscribe resumes it instead of
                        // joining the wall-clock position. An edit
                        // that invalidates the cursor falls back to
                        // the new schedule.
                        if inner.station.idle == RadioIdle::PauseOnIdle {
                            if let Some((paused_id, paused_offset, Some(paused_start))) = &paused_cursor {
                                let still_valid = filtered.iter().any(|track| &track.candidate_id == paused_id)
                                    && inner.playout.as_ref().is_some_and(|playout| {
                                        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                        guard.item_at(*paused_start).is_some_and(|(item, _)| {
                                            &item.candidate_id == paused_id && item.start_utc_ms == *paused_start
                                        })
                                    });
                                if still_valid {
                                    fresh.seed_paused_position(paused_id, *paused_offset, Some(*paused_start)).await;
                                }
                            }
                        }
                        // A fresh rebuild seeds nobody: subscriptions
                        // of the replaced runtime keep releasing on
                        // that runtime alone.
                        inner.runtime_predecessors.clear();
                        inner.handoff_predecessors.clear();
                        if let Some(old) = inner.runtime.replace(fresh) {
                            // Fence subscribes still landing on the old
                            // runtime, then close its fan-out: the fresh
                            // runtime owns a new ring, so old listeners
                            // end instead of hanging on a dead fan-out.
                            old.mark_stopped().await;
                            old.fanout().close();
                            tokio::spawn(async move { old.stop().await });
                        }
                        // Spend the stored paused cursor with this
                        // install: the fresh runtime carries it, or
                        // the refreshed schedule invalidated it.
                        inner.paused_cursor = None;
                        inner.pending_rebuild = false;
                    }
                    let Some(runtime) = inner.runtime.clone() else {
                        return Err(RadioListenError::Unavailable("radio pipeline unavailable".to_string()));
                    };
                    ListenStep::Subscribe {
                        runtime,
                        candidate_id,
                        offset_ms,
                        start_utc_ms,
                        station_name: inner.station.name.to_string(),
                        pin: step_pin,
                    }
                }
            };
            let (runtime, candidate_id, offset_ms, start_utc_ms, station_name, mut pin) = match step {
                ListenStep::WaitHandoff => {
                    let Some(remaining) = handoff_deadline.checked_duration_since(tokio::time::Instant::now()) else {
                        return Err(RadioListenError::Unavailable(
                            "radio pipeline boundary handoff in progress".to_string(),
                        ));
                    };
                    if remaining.is_zero() {
                        return Err(RadioListenError::Unavailable(
                            "radio pipeline boundary handoff in progress".to_string(),
                        ));
                    }
                    let _ = tokio::time::timeout(remaining, notified).await;
                    continue;
                }
                ListenStep::Subscribe { runtime, candidate_id, offset_ms, start_utc_ms, station_name, pin } => {
                    (runtime, candidate_id, offset_ms, start_utc_ms, station_name, pin)
                }
            };
            if !runtime.is_running().await && !runtime.is_starting().await && limiter.available() == 0 {
                self.release_pending_start(&mut pin, true).await;
                return Err(RadioListenError::Saturated);
            }
            // Reserve before subscribing: the joined identity is
            // visible to a racing handoff before the supervisor
            // count can transfer, and the guard rolls it back when
            // admission fails or this listen is cancelled.
            self.inner.lock().await.note_listener_joined(&runtime);
            let mut reservation = SubscriptionReservation {
                station: Arc::downgrade(self),
                runtime: Arc::clone(&runtime),
                handle: tokio::runtime::Handle::current(),
                committed: false,
            };
            match runtime.subscribe_at(&candidate_id, offset_ms, start_utc_ms).await {
                Ok(()) => {
                    // The guard owns the subscription before the next
                    // await, so a cancelled listen still hands it back.
                    let guard = ListenerGuard {
                        station: Arc::downgrade(self),
                        runtime: Arc::clone(&runtime),
                        handle: tokio::runtime::Handle::current(),
                    };
                    reservation.committed = true;
                    let codec = runtime.codec();
                    let reader = runtime.fanout().subscribe_live();
                    self.release_pending_start(&mut pin, false).await;
                    return Ok(RadioListener { reader, guard, codec, station_name });
                }
                Err(SupervisorError::Stopped) => {
                    if self.inner.lock().await.stopped {
                        self.release_pending_start(&mut pin, true).await;
                        return Err(RadioListenError::UnknownStation);
                    }
                    // A concurrent boundary rebuild retired `runtime` before `subscribe` ran; retry on the replacement.
                    stopped_retries += 1;
                    if stopped_retries > 3 {
                        self.release_pending_start(&mut pin, true).await;
                        return Err(RadioListenError::Unavailable(
                            "radio pipeline boundary handoff in progress".to_string(),
                        ));
                    }
                    self.release_pending_start(&mut pin, false).await;
                }
                Err(SupervisorError::Backoff { retry_after }) => {
                    self.release_pending_start(&mut pin, true).await;
                    return Err(RadioListenError::Backoff(retry_after.as_secs()));
                }
                Err(SupervisorError::Pipeline(err)) => {
                    self.release_pending_start(&mut pin, true).await;
                    if err.0.contains("transcode limit saturated") {
                        return Err(RadioListenError::Saturated);
                    }
                    return Err(RadioListenError::Unavailable(err.0));
                }
            }
        }
    }

    /// Hands one pending listen back. With `clear_if_last` the
    /// last failed start to leave releases the shared track maps
    /// when the runtime sits idle, so a failed or cancelled cold
    /// listen cannot leak them for the process lifetime.
    async fn release_pending_start(self: &Arc<Self>, pin: &mut PendingStartPin, clear_if_last: bool) {
        let mut inner = self.inner.lock().await;
        if pin.released {
            return;
        }
        let idle = match inner.runtime.as_ref() {
            Some(runtime) => {
                !runtime.is_running().await && !runtime.is_starting().await && runtime.subscriber_count().await == 0
            }
            None => true,
        };
        // No await from here on: a cancelled listen has either
        // handed its pin back or its drop does it.
        pin.released = true;
        inner.pending_starts = inner.pending_starts.saturating_sub(1);
        if !clear_if_last
            || inner.pending_starts > 0
            || !idle
            || *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            return;
        }
        #[cfg(test)]
        inner.tracks.clear();
        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        // The failed start can have replaced the publish that an
        // earlier idle release waits for.
        if let Some(runtime) = inner.runtime.clone() {
            tokio::spawn(Self::release_shared_maps_after_idle(Arc::downgrade(self), runtime, inner.publish_generation));
        }
    }

    /// The candidate a running station reports: the active
    /// session position when one is live (a resumed pause plays
    /// its saved occurrence while the wall clock already stands
    /// on a later item), else the wall-clock schedule item.
    async fn running_now_playing_candidate(
        &self,
        inner: &StationInner,
        playout: &SharedPlayout,
    ) -> Option<(String, u64, Option<u64>)> {
        let live_position = match inner.runtime.as_ref() {
            Some(runtime) => runtime.current_position().await,
            None => None,
        };
        if let Some((candidate, _offset, occurrence_start)) = live_position {
            let duration = {
                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .items()
                    .iter()
                    .find(|item| {
                        item.candidate_id == candidate
                            && occurrence_start.is_none_or(|start| item.start_utc_ms == start)
                    })
                    .map(|item| item.duration_ms)
            };
            return Some((candidate, occurrence_start.unwrap_or_else(now_ms), duration));
        }
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (item, _) = guard.item_at(now_ms())?;
        Some((item.candidate_id.clone(), item.start_utc_ms, Some(item.duration_ms)))
    }

    async fn now_playing(&self, registry: &RadioRegistry, state: &AppState) -> Option<MusicRadioNowPlayingDto> {
        for _attempt in 0..3 {
            let (station_config, generation) = {
                let inner = self.inner.lock().await;
                (inner.station.clone(), inner.config_generation)
            };
            let filtered = self.filtered_tracks(registry, state, &station_config).await;
            let mut inner = self.inner.lock().await;
            if inner.stopped || inner.config_generation != generation {
                if inner.stopped {
                    return None;
                }
                continue;
            }
            // While playback runs, the poll only reads the active
            // schedule and its published snapshot: rebuilding the
            // playout here (order mismatch, removed current track)
            // would swap the object the feeder holds and desync it
            // from its track map. A pending config applies at the
            // next boundary handoff, never in a poll.
            let running = match inner.runtime.as_ref() {
                Some(runtime) => runtime.is_running().await || runtime.is_starting().await,
                None => false,
            };
            if running {
                let playout = inner.playout.clone()?;
                let (candidate_id, started_at, live_duration) =
                    self.running_now_playing_candidate(&inner, &playout).await?;
                let catalog = registry.catalog(&state.app_config).await;
                let dto = catalog.iter().chain(filtered.iter()).find(|track| track.candidate_id == candidate_id).map(
                    |track| MusicRadioNowPlayingDto {
                        artist: track.artist.clone(),
                        title: track.title.clone(),
                        cover_url: track.cover_url.clone(),
                        started_at: i64::try_from(started_at).unwrap_or(i64::MAX),
                        duration: live_duration.unwrap_or(track.duration_ms),
                    },
                );
                if let Some(dto) = dto {
                    return Some(dto);
                }
                // The track left the catalog after the edit but is
                // still the active snapshot's item: report it from
                // the published track info (formatted title).
                let info = inner
                    .shared_tracks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&candidate_id)
                    .cloned();
                return info.map(|info| {
                    let (artist, title) = match info.title.split_once(" - ") {
                        Some((artist, title)) => (artist.to_string(), title.to_string()),
                        None => (String::new(), info.title.clone()),
                    };
                    MusicRadioNowPlayingDto {
                        artist,
                        title,
                        cover_url: None,
                        started_at: i64::try_from(started_at).unwrap_or(i64::MAX),
                        duration: live_duration.unwrap_or(info.duration_ms),
                    }
                });
            }
            // No active runtime supplied the track above: an empty
            // pending collection has nothing to report or rebuild.
            if filtered.is_empty() {
                return None;
            }
            let storage_dir = state.app_config.config.load().storage_dir.clone();
            let paused_start = match inner.runtime.as_ref() {
                Some(runtime) => runtime.paused_position().await.and_then(|(_, _, start)| start),
                None => inner.paused_cursor.as_ref().and_then(|(_, _, start)| *start),
            };
            let (current, _rebuilt) =
                self.ensure_playout(&mut inner, &storage_dir, &filtered, false, paused_start).await;
            current?;
            let playout = inner.playout.as_ref()?;
            let (candidate_id, started_at, duration) = {
                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (item, _) = guard.item_at(now_ms())?;
                (item.candidate_id.clone(), item.start_utc_ms, item.duration_ms)
            };
            let track = filtered.iter().find(|track| track.candidate_id == candidate_id)?;
            return Some(MusicRadioNowPlayingDto {
                artist: track.artist.clone(),
                title: track.title.clone(),
                cover_url: track.cover_url.clone(),
                started_at: i64::try_from(started_at).unwrap_or(i64::MAX),
                duration,
            });
        }
        None
    }

    /// Applies a changed station configuration. Nothing restarts
    /// here: the next item boundary swaps in a new pipeline with
    /// the new settings, and a listen after an idle stop rebuilds
    /// immediately when the pipeline is not running.
    async fn apply_config(&self, config: RadioStationConfig) {
        let mut inner = self.inner.lock().await;
        if inner.station == config {
            return;
        }
        // Keep the current playout: a listen joining the running
        // pipeline reads its current item from it, and the next
        // ensure_playout rebuilds on an order mismatch.
        inner.station = config;
        inner.pending_rebuild = true;
        inner.config_generation = inner.config_generation.saturating_add(1);
    }

    /// Retires the runtime and clears the published maps for an
    /// empty refreshed collection, but only while this refresh
    /// still owns both: the runtime is still the installed one (or
    /// already gone) and the config generation has not moved. A
    /// newer reload and listen that published a replacement in the
    /// meantime keep their runtime and maps intact. Returns
    /// whether the retirement happened.
    async fn retire_empty_collection(&self, runtime: &Arc<dyn StationRuntime>, generation: u64) -> bool {
        let mut inner = self.inner.lock().await;
        let still_current = inner.runtime.as_ref().is_none_or(|current| Arc::ptr_eq(current, runtime));
        let owns = still_current && inner.config_generation == generation;
        if owns {
            // Arm the stop barrier in the same critical section as
            // the detach: a concurrent station stop between the two
            // would otherwise see neither runtime nor barrier and
            // return while the encoder still cleans up.
            *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            inner.runtime = None;
            inner.runtime_predecessors.clear();
            inner.paused_cursor = None;
            inner.pending_rebuild = false;
            // Clearing the runtime above fences the idle release
            // off, so drop any maps the refresh published here.
            #[cfg(test)]
            inner.tracks.clear();
            inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        }
        owns
    }

    /// Item boundary hook. A pending rebuild swaps in a new
    /// pipeline instance with the new settings at exactly this
    /// boundary, keeping the playout position. A same-format
    /// rebuild shares the fan-out, so connected listeners stay
    /// connected. A format change changes the response content
    /// type, so the old fan-out closes and existing listener
    /// responses end at the boundary; new listeners join the new
    /// format. Without a pending rebuild the hook delegates to
    /// the supervisor unchanged. In production the feeder reports
    /// every track start here through the pipeline transition
    /// hook; tests call it directly.
    pub async fn on_item_boundary(self: &Arc<Self>, candidate_id: &str, offset_ms: u64) -> Result<(), SupervisorError> {
        self.on_item_boundary_at(candidate_id, offset_ms, None).await
    }

    pub async fn on_item_boundary_at(
        self: &Arc<Self>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        self.on_item_boundary_inner(None, candidate_id, offset_ms, start_utc_ms).await
    }

    /// Boundary callback tagged with the emitting pipeline
    /// session. A callback queued by a runtime that has since
    /// been replaced is rejected before it can update the new
    /// runtime position or retire it for a pending rebuild.
    async fn on_item_boundary_from(
        self: &Arc<Self>,
        session_id: u64,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        self.on_item_boundary_inner(Some(session_id), candidate_id, offset_ms, start_utc_ms).await
    }

    #[allow(clippy::too_many_lines)]
    async fn on_item_boundary_inner(
        self: &Arc<Self>,
        emitter_session: Option<u64>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        let (runtime, pending, mut generation) = {
            let inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            (inner.runtime.clone(), inner.pending_rebuild, inner.config_generation)
        };
        let Some(runtime) = runtime else { return Ok(()) };
        if let Some(emitter) = emitter_session {
            if runtime.session_id().await != emitter {
                return Ok(());
            }
        }
        if !pending {
            return runtime.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await;
        }
        // Whether the feeder still plays exactly the hook
        // occurrence, captured before the refresh fetch: a
        // station resumed on its paused cursor sits behind the
        // wall clock on that occurrence.
        let feeder_on_hook = match start_utc_ms {
            Some(hook_start) => matches!(
                runtime.current_position().await,
                Some((id, _, Some(start))) if id == candidate_id && start == hook_start
            ),
            None => false,
        };
        // Refresh the track snapshot for a filter or order change
        // before rebuilding, so the fresh pipeline never plays the
        // previous filter's tracks. Production stations hold a weak
        // app-state reference; test stations skip the refresh. The
        // config and its generation read under one lock, and a
        // reload landing during the fetch retries the refresh
        // under the latest config instead of building the fresh
        // runtime from the older snapshot.
        let mut collection_empty = false;
        let mut boundary_start = (candidate_id.to_string(), offset_ms, start_utc_ms);
        let mut staged_playout: Option<StagedPlayout> = None;
        if let Some(state) = self.app_state() {
            let mut refreshed = false;
            for _attempt in 0..3 {
                let (station_config, attempt_generation) = {
                    let inner = self.inner.lock().await;
                    (inner.station.clone(), inner.config_generation)
                };
                let filtered = self.filtered_tracks(&state.radio, &state, &station_config).await;
                let storage_dir = state.app_config.config.load().storage_dir.clone();
                let inner = self.inner.lock().await;
                if inner.stopped {
                    return Err(SupervisorError::Stopped);
                }
                if !inner.pending_rebuild {
                    // A listen already rebuilt for the current
                    // config; the Prepared phase delegates below.
                    refreshed = true;
                    break;
                }
                if inner.config_generation != attempt_generation {
                    continue;
                }
                generation = attempt_generation;
                if filtered.is_empty() {
                    // Stage nothing and mutate nothing: the retirement
                    // below clears the live maps only while this
                    // refresh still owns the runtime and generation.
                    collection_empty = true;
                } else {
                    let staged =
                        self.stage_playout(&station_config, &storage_dir, &filtered, inner.playout.clone()).await;
                    let current = staged.current.clone();
                    let staged_arc = Arc::clone(&staged.playout);
                    staged_playout = Some(staged);
                    match current {
                        Some(current) => {
                            // The refresh fetch can outlast the hook
                            // track: compare scheduled occurrence
                            // times, not candidate and offset (see
                            // live_replacement_adopt_decision).
                            let same_position = (current.0.as_str(), current.1) == (candidate_id, offset_ms);
                            let hook_contained = match (start_utc_ms, current.2) {
                                (Some(hook_start), Some(current_start))
                                    if current_start < hook_start || (feeder_on_hook && current_start > hook_start) =>
                                {
                                    let guard = staged_arc.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    guard.item_at(hook_start).is_some_and(|(item, _)| {
                                        item.candidate_id == candidate_id && item.start_utc_ms == hook_start
                                    })
                                }
                                _ => false,
                            };
                            let adopt = live_replacement_adopt_decision(
                                start_utc_ms,
                                current.2,
                                same_position,
                                feeder_on_hook,
                                hook_contained,
                            );
                            if adopt {
                                boundary_start = current;
                            }
                        }
                        None => collection_empty = true,
                    }
                }
                refreshed = true;
                break;
            }
            if !refreshed {
                return runtime.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await;
            }
        }
        #[cfg(test)]
        let boundary_gate = { self.boundary_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone() };
        #[cfg(test)]
        if let Some(gate) = boundary_gate {
            self.boundary_reached.notify_one();
            gate.notified().await;
        }
        if collection_empty {
            // The edited filter matches nothing: end the connected
            // listeners and stop the old pipeline instead of
            // rebuilding it on the previous filter's tracks. The
            // refresh released the lock during its fetch, so a
            // newer reload and listen can have published a playable
            // replacement meanwhile: only retire and clear when
            // this refresh still owns the runtime and its
            // generation. Otherwise the newer runtime and its maps
            // stay intact and the pending rebuild re-evaluates at
            // the next boundary.
            // Clone the barrier before retiring: the retirement
            // arms it under the same lock that detaches the
            // runtime, and the guard below keeps it armed until
            // the stop completes without an await in between.
            let (flag, notify) = {
                let inner = self.inner.lock().await;
                (Arc::clone(&inner.handoff_in_progress), Arc::clone(&self.handoff_notify))
            };
            let owns = self.retire_empty_collection(&runtime, generation).await;
            if owns {
                let _guard = HandoffGuard { flag, notify, armed: true };
                runtime.fanout().close();
                runtime.stop().await;
            }
            return Ok(());
        }
        let limiter = self.inner.lock().await.limiter.clone();
        let limiter = limiter.unwrap_or_else(|| TranscodeLimiter::new(0));
        let (phase, mut handoff_guard) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            if *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                (BoundaryPhase::HandoffBusy, None)
            } else {
                let still_current =
                    inner.runtime.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &runtime));
                // Recheck the refresh generation under the
                // preparation lock: a reload that landed after the
                // refresh released `inner` must not retire the old
                // runtime for a build that mixes the new settings
                // with the previous refresh's tracks. Leaving the
                // old runtime in place lets the next boundary
                // refresh under the new generation.
                let generation_current = inner.config_generation == generation;
                // The refresh above released the lock: a runtime
                // that failed and restarted on the same supervisor
                // carries a different session id by now. Its boundary
                // is not this emitter's to hand off; delegate to the
                // current runtime and keep the rebuild pending.
                let emitter_current = match emitter_session {
                    None => true,
                    Some(emitter) => runtime.session_id().await == emitter,
                };
                if still_current && generation_current && emitter_current {
                    // Install the staged snapshot only now that ownership
                    // and generation check out: the fresh runtime built
                    // below picks up the staged Arcs, while the old
                    // runtime keeps its own snapshot until it stops.
                    let mut accepted_save = None;
                    if let Some(staged) = staged_playout.take() {
                        accepted_save = staged.pending_save;
                        inner.shared_candidates = Arc::new(std::sync::RwLock::new(staged.candidates));
                        inner.shared_tracks = Arc::new(std::sync::RwLock::new(staged.tracks));
                        #[cfg(test)]
                        {
                            inner.tracks = staged.tracks_test;
                        }
                        inner.playout = Some(staged.playout);
                        inner.publish_generation = inner.publish_generation.saturating_add(1);
                    }
                    let running = runtime.is_running().await;
                    // Freeze `runtime` before sampling subscribers so a concurrent
                    // `listen_on_tracks` either lands before the snapshot or retries
                    // on `fresh` instead of joining a retired runtime.
                    runtime.mark_stopped().await;
                    let format_changed = runtime.codec() != Self::audio_settings(&inner.station).codec;
                    let surviving = if format_changed { 0 } else { runtime.subscriber_count().await };
                    let should_start = running && (surviving > 0 || inner.station.idle == RadioIdle::KeepRunning);
                    let shared_fanout = (!format_changed).then(|| runtime.fanout());
                    let fresh = Self::build_runtime_for(&inner, limiter, shared_fanout, &Arc::downgrade(self));
                    if should_start && surviving > 0 {
                        fresh.seed_subscribers(surviving).await;
                    }
                    // Listen calls wait out the handoff flag from here
                    // until the fresh runtime installs below. The guard
                    // clears it on cancellation too. Listener releases
                    // during the handoff target the fresh runtime.
                    *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                    inner.handoff_runtime = Some(Arc::clone(&fresh));
                    inner.handoff_predecessors = if format_changed {
                        Vec::new()
                    } else {
                        let mut chain = inner.runtime_predecessors.clone();
                        chain.push(Arc::clone(&runtime));
                        chain
                    };
                    // The chain carries only runtimes a live
                    // listener joined; seeded counts on the fresh
                    // runtime keep the rest accounted for.
                    inner.prune_predecessors();
                    let guard = HandoffGuard {
                        flag: Arc::clone(&inner.handoff_in_progress),
                        notify: Arc::clone(&self.handoff_notify),
                        armed: true,
                    };
                    (
                        BoundaryPhase::Prepared { fresh, format_changed, should_start, pending_save: accepted_save },
                        Some(guard),
                    )
                } else {
                    // A listen rebuilt the runtime first; this boundary
                    // belongs to the current runtime.
                    (BoundaryPhase::Delegate(inner.runtime.clone()), None)
                }
            }
        };
        let (fresh, format_changed, should_start, pending_save) = match phase {
            BoundaryPhase::Delegate(current) => {
                return match current {
                    Some(current) => current.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await,
                    None => Ok(()),
                };
            }
            BoundaryPhase::HandoffBusy => return Ok(()),
            BoundaryPhase::Prepared { fresh, format_changed, should_start, pending_save } => {
                (fresh, format_changed, should_start, pending_save)
            }
        };
        // The fence accepted this snapshot: persist it now. A
        // discarded refresh never reaches this point, so its
        // schedule cannot become the restart schedule.
        if let Some((shared, gen, data)) = &pending_save {
            if let Some(state) = self.app_state() {
                let storage_dir = state.app_config.config.load().storage_dir.clone();
                self.save_playout_snapshot(&storage_dir, shared, *gen, data).await;
            }
        }
        if format_changed {
            // Responses already sent carry the old content type.
            // Closing drains the retained chunks, then ends them.
            runtime.fanout().close();
        }
        // Stop the old pipeline before the fresh one starts: its
        // transcode permit frees first, and no second encoder ever
        // writes into the shared fan-out at the same time.
        runtime.stop().await;
        if !should_start && self.inner.lock().await.station.idle == RadioIdle::PauseOnIdle {
            // No encoder starts now, but the next listener must
            // resume the paused sequence at this boundary instead
            // of joining the wall clock. OnDemand keeps its
            // wall-clock lookup.
            fresh.seed_paused_position(&boundary_start.0, boundary_start.1, boundary_start.2).await;
        }
        if should_start {
            if let Err(err) = fresh.start_boundary_at(&boundary_start.0, boundary_start.1, boundary_start.2).await {
                {
                    let mut inner = self.inner.lock().await;
                    if inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &runtime)) {
                        inner.runtime = None;
                        inner.runtime_predecessors.clear();
                    }
                    inner.handoff_runtime = None;
                    inner.handoff_predecessors.clear();
                }
                fresh.fanout().close();
                fresh.stop().await;
                {
                    let inner = self.inner.lock().await;
                    *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
                }
                if let Some(guard) = handoff_guard.as_mut() {
                    guard.armed = false;
                }
                self.handoff_notify.notify_waiters();
                return Err(err);
            }
        }
        let stopped_now;
        let installed = {
            let mut inner = self.inner.lock().await;
            stopped_now = inner.stopped;
            let still_current = inner.runtime.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &runtime));
            // A reload landing mid-handoff still installs the fresh
            // runtime: connected listeners stay on its fan-out, and
            // pending_rebuild stays set so the next boundary rebuilds
            // with the newer config. Only a stop or a superseding
            // runtime keeps the fresh one unpublished.
            let installed = !inner.stopped && still_current;
            if installed {
                inner.runtime = Some(Arc::clone(&fresh));
                inner.handoff_runtime = None;
                inner.runtime_predecessors = std::mem::take(&mut inner.handoff_predecessors);
                if inner.config_generation == generation {
                    inner.pending_rebuild = false;
                    if !should_start {
                        // An idle fresh runtime holds no tracks until the
                        // next listen republishes them.
                        #[cfg(test)]
                        inner.tracks.clear();
                        inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                        inner.shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                    }
                }
                *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            }
            installed
        };
        if installed {
            if let Some(guard) = handoff_guard.as_mut() {
                guard.armed = false;
            }
            self.handoff_notify.notify_waiters();
        } else {
            // Stop the unpublished fresh runtime before clearing the
            // handoff flag, so a waiting stop never returns while it
            // still runs. Its shared fan-out stays open for the
            // listeners that still own it.
            fresh.stop().await;
            {
                let mut inner = self.inner.lock().await;
                inner.handoff_runtime = None;
                inner.handoff_predecessors.clear();
                *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            }
            if let Some(guard) = handoff_guard.as_mut() {
                guard.armed = false;
            }
            self.handoff_notify.notify_waiters();
            if stopped_now {
                return Err(SupervisorError::Stopped);
            }
        }
        Ok(())
    }

    /// Stops the pipeline for good, closes any connected fan-out, and refuses later listens.
    pub async fn stop(&self) {
        {
            let mut inner = self.inner.lock().await;
            inner.stopped = true;
            inner.paused_cursor = None;
            #[cfg(test)]
            inner.tracks.clear();
        }
        // Wait out an in-flight boundary handoff: it stops and
        // starts runtimes behind the flag, and the flag clears only
        // after that work finished, so no encoder outlives the stop.
        loop {
            let notified = self.handoff_notify.notified();
            tokio::pin!(notified);
            let _ = notified.as_mut().enable();
            let busy = {
                let inner = self.inner.lock().await;
                let busy = *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                busy
            };
            if !busy {
                break;
            }
            notified.await;
        }
        let runtime = {
            let mut inner = self.inner.lock().await;
            inner.handoff_runtime = None;
            inner.handoff_predecessors.clear();
            inner.runtime_predecessors.clear();
            inner.runtime.take()
        };
        {
            let shared_tracks = {
                let inner = self.inner.lock().await;
                Arc::clone(&inner.shared_tracks)
            };
            shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            let shared_candidates = {
                let inner = self.inner.lock().await;
                Arc::clone(&inner.shared_candidates)
            };
            shared_candidates.write().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        }
        self.handoff_notify.notify_waiters();
        if let Some(runtime) = runtime {
            runtime.fanout().close();
            runtime.stop().await;
        }
    }
}

/// Reads the whole scanned music catalog: music entries under the
/// enabled Music and Auto scan roots.
async fn load_music_catalog(config: &Config) -> Vec<RadioTrack> {
    let Some(library) = config.library.as_ref().filter(|library| library.enabled) else {
        return Vec::new();
    };
    let api_base_path =
        concat_path_leading_slash(config.web_ui.as_ref().and_then(|w| w.path.as_deref()).unwrap_or(""), "api/v1");
    let storage_path =
        resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir).join("library");
    let Ok(mut iter) = MetadataAsyncIter::try_new(&storage_path).await else {
        return Vec::new();
    };
    let roots: Vec<(PathBuf, bool, String)> = library
        .scan_directories
        .iter()
        .filter(|dir| dir.enabled && matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto))
        .map(|dir| (PathBuf::from(&dir.path), dir.recursive, dir.name_pattern.clone()))
        .collect();
    if roots.is_empty() {
        return Vec::new();
    }
    // Stored folder resolutions refine the artist and album the
    // station filters read as Group and Caption. Tags win inside
    // the overlay.
    // An unreadable override store yields no station tracks
    // instead of tag-based ones that ignore the edits.
    let Ok(overrides) =
        load_music_overrides(&resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir))
            .await
    else {
        return Vec::new();
    };
    let deezer_dir = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir).join("deezer");
    let deezer_enabled = config.metadata_update.as_ref().is_some_and(|update| update.deezer.enabled);
    let folder_decisions = load_folder_decisions(&deezer_dir, deezer_enabled).await;
    let scan_dirs: Vec<MusicScanDir> = library
        .scan_directories
        .iter()
        .filter(|dir| dir.enabled && matches!(dir.content_type, LibraryContentType::Music | LibraryContentType::Auto))
        .map(|dir| MusicScanDir {
            path: dir.path.clone(),
            name: dir.name.clone(),
            content_type: dir.content_type,
            recursive: dir.recursive,
            name_pattern: dir.name_pattern.clone(),
        })
        .collect();
    let mut tracks = Vec::new();
    loop {
        let entry = match iter.try_next().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => return Vec::new(),
        };
        let entry = apply_resolutions_to_entry(&entry, &scan_dirs, &folder_decisions);
        let track_override = overrides.get(&entry.file_path);
        let derived = track_override.map(|_| derive_music_names_for_path(Path::new(&entry.file_path), &roots));
        let entry = apply_override_to_entry_with_derived(&entry, track_override, derived.as_ref());
        let MediaMetadata::Music(music) = &entry.metadata else { continue };
        let path = Path::new(&entry.file_path);
        if !roots.iter().any(|(root, recursive, _)| root_covers_path(root, *recursive, path)) {
            continue;
        }
        let artist = music.artist.trim().to_string();
        let album_artist = music
            .album_artist
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map_or_else(|| artist.clone(), str::to_string);
        let genre =
            if music.genres.is_empty() { music.genre.clone().unwrap_or_default() } else { music.genres.join(", ") };
        let cover_url =
            entry.thumbnail_hash.as_ref().map(|_| format!("{api_base_path}/library/thumbnail/{}", entry.uuid));
        tracks.push(RadioTrack {
            candidate_id: entry.uuid.clone(),
            path: path.to_path_buf(),
            artist,
            title: music.title.clone(),
            album: music.album.clone(),
            album_artist,
            genre,
            cover_url,
            duration_ms: u64::from(music.duration_secs.filter(|value| *value > 0).unwrap_or_default()) * 1000,
            track_no: music.track,
        });
    }
    tracks
}

/// Evaluates one station filter over catalog tracks with the music
/// field mapping: Title is the track title, Genre the genre text,
/// Url the file path, Group the album artist, and Caption the album
/// (carried in the name slot, which Caption matches against).
fn filter_tracks(catalog: &[RadioTrack], filter: Option<&Filter>, _station_name: &str) -> Vec<RadioTrack> {
    let Some(filter) = filter else {
        return catalog.to_vec();
    };
    catalog
        .iter()
        .filter(|track| {
            let properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                name: unique_arc_str(track.title.as_str()),
                details: Some(VideoStreamDetailProperties {
                    genre: (!track.genre.is_empty()).then(|| unique_arc_str(track.genre.as_str())),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            })));
            let item = PlaylistItem {
                header: PlaylistItemHeader {
                    title: unique_arc_str(track.title.as_str()),
                    name: unique_arc_str(track.album.as_str()),
                    group: unique_arc_str(track.album_artist.as_str()),
                    url: track.path.to_string_lossy().into_owned().into(),
                    item_type: PlaylistItemType::LocalAudio,
                    additional_properties: properties,
                    ..PlaylistItemHeader::default()
                },
            };
            filter.filter(&ValueProvider { pli: &item, match_as_ascii: false })
        })
        .cloned()
        .collect()
}

/// One station item visible in a target.
#[derive(Debug, Clone)]
pub struct VisibleRadioStation {
    pub id: String,
    pub name: String,
    pub logo: Option<String>,
    pub virtual_id: u32,
    pub xtream_item: Option<shared::model::XtreamPlaylistItem>,
    pub m3u_item: Option<shared::model::M3uPlaylistItem>,
}

/// Whether a persisted playlist item may expose its station in
/// `target_name`: the item's own input must be an enabled
/// `music_radio` source of the target, and the station id must
/// name a configured station of that same input. A `radio://` URL
/// inside any other input never qualifies.
fn playlist_station_allowed(app_config: &AppConfig, target_name: &str, input_name: &str, station_id: &str) -> bool {
    let sources = app_config.sources.load();
    let Some(input_names) = sources.get_source_inputs_by_target_by_name(target_name) else {
        return false;
    };
    if !input_names.iter().any(|name| name.as_ref() == input_name) {
        return false;
    }
    let Some(input) = sources.get_input_by_name(&input_name.intern()) else {
        return false;
    };
    if !input.enabled || !input.input_type.is_music_radio() {
        return false;
    }
    let Some((parsed_input, parsed_station)) = shared::model::parse_radio_station_id(station_id) else {
        return false;
    };
    if parsed_input != input_name {
        return false;
    }
    input
        .radio
        .as_ref()
        .is_some_and(|radio| radio.stations.iter().any(|station| station.name.as_ref() == parsed_station.as_str()))
}

/// Stations visible in the output of one target, read from its
/// persisted playlists (the M3U database also serves
/// `subsonic`-only targets) or, when no persisted playlist exists,
/// from the configured `music_radio` inputs.
/// Whether the configuration fallback must stay off: a lineup was
/// published before, or the marker lookup failed (a failed lookup
/// is not proof of absence, so it fails closed as well).
async fn lineup_was_published(app_config: &AppConfig, target: &ConfigTarget, has_iptv_playlist: bool) -> bool {
    if has_iptv_playlist {
        return false;
    }
    match tuliprox_repository::radio_lineup_was_published(app_config, target).await {
        Ok(published) => published,
        Err(err) => {
            warn!(
                "Radio lineup marker of target {} could not be checked, configuration fallback stays off: {err}",
                target.name
            );
            true
        }
    }
}

pub async fn visible_radio_stations(app_config: &AppConfig, target: &ConfigTarget) -> Vec<VisibleRadioStation> {
    // The music radio lists follow the same gate as the music view: a
    // `subsonic` output next to a music input. Live items in IPTV
    // outputs of mixed targets stay readable on those outputs.
    if !app_config.target_has_music(&target.name) {
        return Vec::new();
    }
    let mut visible: Vec<VisibleRadioStation> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut has_iptv_playlist = false;
    if target.has_output(TargetType::Xtream) {
        if let Some(mut iter) =
            tuliprox_repository::iter_raw_xtream_target_playlist(app_config, target, XtreamCluster::Live).await
        {
            has_iptv_playlist = true;
            while let Some(entry) = iter.next().await {
                let Ok(item) = entry else { continue };
                let Some(id) = radio_station_id_from_url(item.override_source_url()).map(str::to_string) else {
                    continue;
                };
                if !playlist_station_allowed(app_config, &target.name, &item.input_name, &id) {
                    continue;
                }
                if !seen.insert(id.clone()) {
                    continue;
                }
                visible.push(VisibleRadioStation {
                    name: if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() },
                    logo: (!item.logo.is_empty()).then(|| item.logo.to_string()),
                    virtual_id: item.virtual_id.get(),
                    xtream_item: Some(item),
                    m3u_item: None,
                    id,
                });
            }
        }
    }
    // Persistence writes the M3U database for Subsonic-only
    // targets too, so the processed names win over the configured
    // ones there as well. An existing database without visible
    // stations suppresses the configuration fallback below.
    if target.has_output(TargetType::M3u) || target.has_output(TargetType::Subsonic) {
        if let Some(mut iter) =
            tuliprox_repository::iter_raw_m3u_target_playlist(app_config, target, Some(XtreamCluster::Live)).await
        {
            has_iptv_playlist = true;
            while let Some(entry) = iter.next().await {
                let Ok(item) = entry else { continue };
                let Some(id) = radio_station_id_from_url(item.override_source_url()).map(str::to_string) else {
                    continue;
                };
                if !playlist_station_allowed(app_config, &target.name, &item.input_name, &id) {
                    continue;
                }
                if !seen.insert(id.clone()) {
                    continue;
                }
                visible.push(VisibleRadioStation {
                    name: if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() },
                    logo: (!item.logo.is_empty()).then(|| item.logo.to_string()),
                    virtual_id: item.virtual_id.get(),
                    xtream_item: None,
                    m3u_item: Some(item),
                    id,
                });
            }
        }
    }
    let lineup_was_published = lineup_was_published(app_config, target, has_iptv_playlist).await;
    if !has_iptv_playlist && !lineup_was_published {
        let sources = app_config.sources.load();
        if let Some(input_names) = sources.get_source_inputs_by_target_by_name(&target.name) {
            for input in &sources.inputs {
                if !input.input_type.is_music_radio() || !input.enabled || !input_names.contains(&input.name) {
                    continue;
                }
                if let Some(radio) = input.radio.as_ref() {
                    for station in &radio.stations {
                        let id = shared::model::radio_station_id(&input.name, &station.name);
                        if !seen.insert(id.clone()) {
                            continue;
                        }
                        visible.push(VisibleRadioStation {
                            id,
                            name: station.name.to_string(),
                            logo: station.logo.as_ref().map(ToString::to_string),
                            virtual_id: 0,
                            xtream_item: None,
                            m3u_item: None,
                        });
                    }
                }
            }
        }
    }
    visible
}

/// Fake pipeline for tests: writes one tagged audio chunk shortly
/// after start, then idles until stopped. No ffmpeg process runs.
#[cfg(test)]
pub(crate) struct FakePipeline {
    starts: std::sync::atomic::AtomicUsize,
    stops: std::sync::atomic::AtomicUsize,
    last_start: std::sync::Mutex<Option<(String, u64, Option<u64>)>>,
    fanout: RingFanout<Vec<u8>>,
    codec: CodecKind,
    bitrate_kbps: u16,
    marker: u8,
    stop_delay_ms: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
pub(crate) struct FakeHandle {
    writer: tokio::task::AbortHandle,
}

#[cfg(test)]
impl FakePipeline {
    pub(crate) fn new() -> Arc<Self> { Self::with_settings(CodecKind::Mp3, 192, b'a', None) }

    pub(crate) fn with_settings(
        codec: CodecKind,
        bitrate_kbps: u16,
        marker: u8,
        fanout: Option<RingFanout<Vec<u8>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
            last_start: std::sync::Mutex::new(None),
            fanout: fanout.unwrap_or_else(|| RingFanout::new(16)),
            codec,
            bitrate_kbps,
            marker,
            stop_delay_ms: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub(crate) fn starts(&self) -> usize { self.starts.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn stops(&self) -> usize { self.stops.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn bitrate_kbps(&self) -> u16 { self.bitrate_kbps }

    pub(crate) fn last_start(&self) -> Option<(String, u64, Option<u64>)> {
        self.last_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

#[cfg(test)]
impl PipelineFanout for FakePipeline {
    fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }

    fn codec(&self) -> CodecKind { self.codec }
}

#[cfg(test)]
impl tuliprox_channels::supervisor::Pipeline for FakePipeline {
    type Handle = FakeHandle;

    async fn start(
        &self,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, tuliprox_channels::PipelineError> {
        tokio::task::yield_now().await;
        *self.last_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((candidate_id.to_string(), offset_ms, start_utc_ms));
        self.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let fanout = self.fanout.clone();
        let marker = self.marker;
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            fanout.write(vec![marker; 20_000], Some("Pink Floyd - Time".to_string()));
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        Ok(FakeHandle { writer: task.abort_handle() })
    }

    async fn stop(&self, handle: Self::Handle) {
        let delay = self.stop_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        handle.writer.abort();
    }
}

/// Every fake pipeline instance a test station built, in build
/// order, with the supervisor that drives it. A boundary rebuild
/// appends the next instance; tests read settings, starts, and
/// stops per instance.
#[cfg(test)]
pub(crate) struct FakeInstances {
    pipelines: std::sync::Mutex<Vec<Arc<FakePipeline>>>,
    supervisors: std::sync::Mutex<Vec<Arc<ChannelSupervisor<FakePipeline>>>>,
}

#[cfg(test)]
impl FakeInstances {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { pipelines: std::sync::Mutex::new(Vec::new()), supervisors: std::sync::Mutex::new(Vec::new()) })
    }

    fn seed(&self, pipeline: Arc<FakePipeline>, supervisor: Arc<ChannelSupervisor<FakePipeline>>) {
        self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(pipeline);
        self.supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(supervisor);
    }

    /// The runtime builder a test station installs: each build
    /// creates a new fake instance from the station settings at
    /// build time and records it before handing out the runtime.
    fn builder(self: &Arc<Self>) -> RuntimeBuilder {
        let instances = Arc::clone(self);
        Arc::new(move |station, _tracks, _playout, _limiter, shared_fanout| {
            let mut pipelines = instances.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let marker = b'a'.saturating_add(u8::try_from(pipelines.len()).unwrap_or(u8::MAX));
            let codec = match station.format {
                RadioFormat::Mp3 => CodecKind::Mp3,
                RadioFormat::Aac => CodecKind::Aac,
            };
            let pipeline = FakePipeline::with_settings(codec, station.bitrate_kbps, marker, shared_fanout);
            pipelines.push(Arc::clone(&pipeline));
            drop(pipelines);
            let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), RadioStation::supervisor_config(station));
            instances
                .supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&supervisor));
            let runtime: Arc<dyn StationRuntime> = Arc::new(SupervisorRuntime { supervisor, pipeline });
            runtime
        })
    }

    pub(crate) fn count(&self) -> usize {
        self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    pub(crate) fn pipeline(&self, index: usize) -> Arc<FakePipeline> {
        Arc::clone(&self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn supervisor(&self, index: usize) -> Arc<ChannelSupervisor<FakePipeline>> {
        Arc::clone(&self.supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }
}

#[cfg(test)]
impl RadioRegistry {
    /// Seeds the catalog snapshot served to station resolutions.
    pub(crate) async fn seed_catalog_for_test(&self, tracks: Vec<RadioTrack>) {
        *self.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(tracks)));
    }

    /// Registers one station running on a fake pipeline and returns
    /// the pipeline so tests can count starts and stops.
    pub(crate) async fn register_fake_station_for_test(
        &self,
        station_id: &str,
        station: RadioStationConfig,
    ) -> Arc<FakePipeline> {
        let codec = match station.format {
            RadioFormat::Mp3 => CodecKind::Mp3,
            RadioFormat::Aac => CodecKind::Aac,
        };
        let pipeline = FakePipeline::with_settings(codec, station.bitrate_kbps, b'a', None);
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            tuliprox_channels::SupervisorConfig {
                idle_policy: IdlePolicy::KeepRunning,
                ..tuliprox_channels::SupervisorConfig::default()
            },
        );
        let entry = RadioStation::new(station_id.to_string(), station);
        let instances = FakeInstances::new();
        instances.seed(Arc::clone(&pipeline), Arc::clone(&supervisor));
        let runtime: Arc<dyn StationRuntime> =
            Arc::new(SupervisorRuntime { supervisor, pipeline: Arc::clone(&pipeline) });
        {
            let mut inner = entry.inner.lock().await;
            inner.runtime = Some(runtime);
            inner.builder = Some(instances.builder());
        }
        self.stations.lock().await.insert(station_id.to_string(), Arc::new(entry));
        pipeline
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::api_utils::radio_body_stream,
        auth::Fingerprint,
        model::{Config, ConfigInput, ProxyUserCredentials},
    };
    use futures::StreamExt;
    use shared::model::{ProcessingOrder, StreamChannel, UserConnectionPermission};
    use std::sync::{atomic::Ordering, Arc};
    use tuliprox_channels::{supervisor::SupervisorConfig, ChannelSupervisor};

    fn fake_track() -> RadioTrack {
        RadioTrack {
            candidate_id: "track-1".to_string(),
            path: PathBuf::from("/music/song.mp3"),
            artist: "Pink Floyd".to_string(),
            title: "Time".to_string(),
            album: "Dark Side".to_string(),
            album_artist: "Pink Floyd".to_string(),
            genre: "Rock".to_string(),
            cover_url: Some("/api/v1/library/thumbnail/track-1".to_string()),
            duration_ms: 3_600_000,
            track_no: Some(1),
        }
    }

    /// Delegating runtime with a fixed session id, boundary
    /// recording, and an optionally blocking stop.
    struct DelegatingRuntime {
        inner: Arc<dyn StationRuntime>,
        session: u64,
        boundary_calls: Arc<std::sync::Mutex<Vec<String>>>,
        stop_entered: Arc<tokio::sync::Notify>,
        stop_release: Arc<tokio::sync::Notify>,
        stop_blocking: bool,
    }

    impl DelegatingRuntime {
        fn new(inner: Arc<dyn StationRuntime>, session: u64) -> Self {
            Self {
                inner,
                session,
                boundary_calls: Arc::new(std::sync::Mutex::new(Vec::new())),
                stop_entered: Arc::new(tokio::sync::Notify::new()),
                stop_release: Arc::new(tokio::sync::Notify::new()),
                stop_blocking: false,
            }
        }
    }

    impl StationRuntime for DelegatingRuntime {
        fn subscribe<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move { self.inner.subscribe(candidate_id, offset_ms).await })
        }

        fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move { self.inner.unsubscribe().await })
        }

        fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(async move { self.inner.is_running().await })
        }

        fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
            Box::pin(async move { self.inner.subscriber_count().await })
        }

        fn seed_subscribers(
            &self,
            count: usize,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move { self.inner.seed_subscribers(count).await })
        }

        fn start_boundary<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move { self.inner.start_boundary(candidate_id, offset_ms).await })
        }

        fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move { self.inner.mark_stopped().await })
        }

        fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                if self.stop_blocking {
                    self.stop_entered.notify_one();
                    self.stop_release.notified().await;
                }
                self.inner.stop().await;
            })
        }

        fn on_item_boundary<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move { self.inner.on_item_boundary(candidate_id, offset_ms).await })
        }

        fn on_item_boundary_at<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
            start_utc_ms: Option<u64>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.boundary_calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(candidate_id.to_string());
                self.inner.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await
            })
        }

        fn session_id(&self) -> StationSessionIdFuture<'_> { Box::pin(std::future::ready(self.session)) }

        fn fanout(&self) -> RingFanout<Vec<u8>> { self.inner.fanout() }

        fn codec(&self) -> CodecKind { self.inner.codec() }
    }

    fn station_config(bitrate_kbps: u16) -> RadioStationConfig {
        station_config_with_format(bitrate_kbps, RadioFormat::Mp3)
    }

    fn station_config_with_format(bitrate_kbps: u16, format: RadioFormat) -> RadioStationConfig {
        RadioStationConfig {
            name: Arc::from("Jazz"),
            logo: None,
            filter: None,
            order: RadioOrder::Shuffle,
            format,
            bitrate_kbps,
            idle: RadioIdle::KeepRunning,
            ..Default::default()
        }
    }

    async fn fake_station(
        pipeline: Arc<FakePipeline>,
        bitrate_kbps: u16,
    ) -> (Arc<RadioStation>, Arc<ChannelSupervisor<FakePipeline>>) {
        let supervisor = ChannelSupervisor::new(
            Arc::clone(&pipeline),
            SupervisorConfig { idle_policy: IdlePolicy::KeepRunning, ..SupervisorConfig::default() },
        );
        let station = RadioStation::new("test-radio::Jazz".to_string(), station_config(bitrate_kbps));
        let instances = FakeInstances::new();
        instances.seed(Arc::clone(&pipeline), Arc::clone(&supervisor));
        let runtime: Arc<dyn StationRuntime> =
            Arc::new(SupervisorRuntime { supervisor: Arc::clone(&supervisor), pipeline });
        {
            let mut inner = station.inner.lock().await;
            inner.runtime = Some(runtime);
            inner.builder = Some(instances.builder());
        }
        (Arc::new(station), supervisor)
    }

    #[tokio::test]
    async fn uncommitted_subscription_reservation_rolls_back_the_joined_count() {
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline, 192).await;
        let runtime = station.inner.lock().await.runtime.clone().expect("installed runtime");
        station.inner.lock().await.note_listener_joined(&runtime);
        assert_eq!(station.inner.lock().await.joined_listener_counts.values().sum::<usize>(), 1);
        let reservation = SubscriptionReservation {
            station: Arc::downgrade(&station),
            runtime: Arc::clone(&runtime),
            handle: tokio::runtime::Handle::current(),
            committed: false,
        };
        drop(reservation);
        // The rollback runs on a spawned task; yield until it lands.
        for _ in 0..100 {
            if station.inner.lock().await.joined_listener_counts.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            station.inner.lock().await.joined_listener_counts.is_empty(),
            "uncommitted reservation must roll back its joined count"
        );
    }

    /// A station whose runtimes come from its own fake instances
    /// registry, so tests can watch every rebuilt pipeline.
    async fn fake_station_with_instances(
        bitrate_kbps: u16,
        format: RadioFormat,
    ) -> (Arc<RadioStation>, Arc<FakeInstances>) {
        let instances = FakeInstances::new();
        let station =
            RadioStation::new("test-radio::Jazz".to_string(), station_config_with_format(bitrate_kbps, format));
        station.inner.lock().await.builder = Some(instances.builder());
        (Arc::new(station), instances)
    }

    fn test_target(name: &str) -> ConfigTarget {
        ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: name.to_string(),
            options: None,
            sort: None,
            filter: shared::foundation::Filter::default().into(),
            output: Vec::new(),
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(arc_swap::ArcSwapOption::default()),
            favourites: None,
            processing_order: ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        }
    }

    #[tokio::test]
    async fn two_listeners_share_one_supervisor_start() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pipeline = FakePipeline::new();
        let (station, supervisor) = fake_station(pipeline.clone(), 192).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let limiter = TranscodeLimiter::new(4);

        let first = station.listen_on_tracks(vec![fake_track()], limiter.clone(), &storage).await.unwrap();
        let second = station.listen_on_tracks(vec![fake_track()], limiter, &storage).await.unwrap();

        assert_eq!(pipeline.starts(), 1, "one pipeline start for two listeners");
        assert_eq!(supervisor.subscriber_count().await, 2);
        drop(first);
        drop(second);
        for _ in 0..50 {
            if supervisor.subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(supervisor.subscriber_count().await, 0, "both listeners released their subscription");
    }

    #[tokio::test]
    async fn empty_collection_and_saturated_limiter_never_start_the_pipeline() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        let storage = temp.path().to_string_lossy().into_owned();

        let empty = station.listen_on_tracks(Vec::new(), TranscodeLimiter::new(4), &storage).await;
        let empty_err = empty.err().unwrap();
        assert_eq!(empty_err, RadioListenError::EmptyCollection);
        assert_eq!(empty_err.retry_after_secs(), 5);

        let saturated = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await;
        assert_eq!(saturated.err().unwrap(), RadioListenError::Saturated);
        assert_eq!(pipeline.starts(), 0, "no pipeline start for empty or saturated stations");
    }

    async fn collect_body_bytes(stream: crate::api::model::BoxedProviderStream, want: usize) -> Vec<u8> {
        let mut stream = Box::pin(stream);
        let mut bytes = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while bytes.len() < want {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, stream.next()).await {
                Ok(Some(Ok(chunk))) => bytes.extend_from_slice(&chunk),
                Ok(_) | Err(_) => break,
            }
        }
        bytes
    }

    #[tokio::test]
    async fn icy_metadata_switches_the_body_at_the_exact_boundary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();

        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let plain = collect_body_bytes(radio_body_stream(listener, false), 20_000).await;
        assert_eq!(plain.len(), 20_000);
        assert!(plain.iter().all(|byte| *byte == b'a'), "plain body is audio only");

        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let icy = collect_body_bytes(radio_body_stream(listener, true), 16_000 + 64).await;
        assert!(icy[..16_000].iter().all(|byte| *byte == b'a'), "audio fills the first metaint bytes");
        // "StreamTitle='Pink Floyd - Time';" is 32 bytes: two 16 byte blocks.
        assert_eq!(icy[16_000], 2, "metadata length byte at the exact boundary");
        let block = &icy[16_001..16_001 + 32];
        assert_eq!(&block[..32], b"StreamTitle='Pink Floyd - Time';", "exact metadata block");
        assert_eq!(icy[16_001 + 32], b'a', "audio resumes after the block");
    }

    #[tokio::test]
    async fn radio_handler_counts_and_releases_the_user_stream_without_a_provider() {
        use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
        use axum::response::IntoResponse;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), user_access_control: true, ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

        let mut user = ProxyUserCredentials::default();
        user.username = "radio-alice".to_string();
        user.max_connections = 1;
        let target = test_target("test");
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        };
        let channel = || StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-radio"),
            title: Arc::from("Jazz"),
            url: Arc::from("radio://test-radio::Jazz"),
            ..StreamChannel::default()
        };

        let first_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55141".parse().unwrap());
        let first_token = create_session_fingerprint(&first_fp, &user.username, 42, false);
        let first = radio_stream_response_guarded(
            &first_fp,
            &state,
            channel(),
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(first_token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(first.status(), axum::http::StatusCode::OK);
        assert_eq!(first.headers().get("content-type").unwrap(), "audio/mpeg");
        assert_eq!(first.headers().get("icy-name").unwrap(), "Jazz");
        assert_eq!(first.headers().get("icy-metaint"), None);
        assert_eq!(first.headers().get("cache-control").unwrap(), "private, no-cache");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "listener counts as a user stream");
        assert_eq!(pipeline.starts(), 1);

        let second_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55142".parse().unwrap());
        let second_token = create_session_fingerprint(&second_fp, &user.username, 42, false);
        let _second = radio_stream_response_guarded(
            &second_fp,
            &state,
            channel(),
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(second_token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "second listener is refused");
        assert_eq!(pipeline.starts(), 1, "still one shared pipeline start");

        drop(first);
        for _ in 0..100 {
            if state.active_users.user_connections(&user.username).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "slot releases when the body ends");
    }

    #[tokio::test]
    async fn radio_handler_sends_icy_metaint_only_when_requested() {
        use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
        use axum::response::IntoResponse;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config =
            Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

        let mut user = ProxyUserCredentials::default();
        user.username = "radio-icy".to_string();
        user.max_connections = 1;
        let target = test_target("test");
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        };
        let channel = StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-radio"),
            title: Arc::from("Jazz"),
            url: Arc::from("radio://test-radio::Jazz"),
            ..StreamChannel::default()
        };

        let mut icy_headers = axum::http::HeaderMap::default();
        icy_headers.insert("Icy-MetaData", axum::http::HeaderValue::from_static("1"));
        let icy_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55143".parse().unwrap());
        let icy_token = create_session_fingerprint(&icy_fp, &user.username, 42, false);
        let icy_resp = radio_stream_response_guarded(
            &icy_fp,
            &state,
            channel,
            "test-radio::Jazz",
            &icy_headers,
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(icy_token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(icy_resp.status(), axum::http::StatusCode::OK);
        assert_eq!(icy_resp.headers().get("icy-metaint").unwrap(), "16000");
        drop(icy_resp);
        for _ in 0..100 {
            if state.active_users.user_connections(&user.username).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 0);
    }

    #[tokio::test]
    async fn mapped_station_url_still_streams_and_non_radio_input_is_refused() {
        use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
        use axum::{http::StatusCode, response::IntoResponse};

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config =
            Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

        let mut user = ProxyUserCredentials::default();
        user.username = "radio-mapped".to_string();
        user.max_connections = 1;
        let target = test_target("test");
        let radio_input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        };
        // A target mapping rewrote the station item url; the
        // channel (and its mappable url) no longer shows radio://.
        let channel = || StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-radio"),
            title: Arc::from("Jazz"),
            url: Arc::from("https://rewritten.example/jazz"),
            ..StreamChannel::default()
        };

        let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55161".parse().unwrap());
        let token = create_session_fingerprint(&fingerprint, &user.username, 42, false);
        let response = radio_stream_response_guarded(
            &fingerprint,
            &state,
            channel(),
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &radio_input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK, "mapped station item still streams the station");
        assert_eq!(response.headers().get("content-type").unwrap(), "audio/mpeg");
        assert_eq!(pipeline.starts(), 1, "station pipeline starts, never a provider stream");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
        drop(response);
        for _ in 0..100 {
            if state.active_users.user_connections(&user.username).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "slot releases on drop");

        // The same station id through a non-radio input is refused
        // before any listen: a live item mapped to radio:// never
        // becomes a station.
        let live_input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::M3u,
            ..ConfigInput::default()
        };
        let refused = radio_stream_response_guarded(
            &fingerprint,
            &state,
            channel(),
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &live_input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(refused.status(), StatusCode::NOT_FOUND);
        assert_eq!(pipeline.starts(), 1, "refused item starts no station pipeline");
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "refused item takes no slot");
    }

    #[tokio::test]
    async fn lagged_listener_body_ends_and_releases_admission() {
        use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
        use axum::{http::StatusCode, response::IntoResponse};
        use http_body_util::BodyExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config =
            Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

        let mut user = ProxyUserCredentials::default();
        user.username = "radio-laggy".to_string();
        user.max_connections = 1;
        let target = test_target("test");
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        };
        let channel = StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-radio"),
            title: Arc::from("Jazz"),
            url: Arc::from("radio://test-radio::Jazz"),
            ..StreamChannel::default()
        };

        let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55151".parse().unwrap());
        let token = create_session_fingerprint(&fingerprint, &user.username, 42, false);
        let response = radio_stream_response_guarded(
            &fingerprint,
            &state,
            channel,
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1, "listener holds the user slot");

        // The fake encoder writes one chunk; the body is never polled, so
        // the listener cursor stays behind what follows.
        let fanout = pipeline.fanout();
        assert_eq!(fanout.capacity(), 16);
        for _ in 0..200 {
            if fanout.next_seq() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fanout.next_seq(), 1, "first chunk landed in the ring");
        // Twenty more chunks push the retained window past the unread cursor.
        for _ in 0..20 {
            fanout.write(vec![b'x'; 100], None);
        }
        assert_eq!(fanout.oldest_seq(), 5, "seq 0 fell out of the 16 chunk window");

        // The body finishes at once: the lagged reader gets no live bytes.
        let body = response.into_body();
        let collected =
            tokio::time::timeout(Duration::from_secs(5), body.collect()).await.expect("lagged body must finish");
        let collected = collected.expect("lagged body collect succeeds");
        assert_eq!(collected.to_bytes().len(), 0, "no byte reaches a listener that lagged out");

        for _ in 0..100 {
            if state.active_users.user_connections(&user.username).await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "lag end releases admission");
    }

    #[tokio::test]
    async fn reload_changed_bitrate_rebuilds_at_boundary_and_removed_station_stops() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));

        // One listener joins the first pipeline and reads its chunk.
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(listener.codec, CodecKind::Mp3);
        let mut body = Box::pin(radio_body_stream(listener, false));
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(first.len(), 20_000);
        assert!(first.iter().all(|byte| *byte == b'a'), "first chunk comes from the first pipeline");
        assert_eq!(instances.count(), 1);
        assert_eq!(instances.pipeline(0).bitrate_kbps(), 192);

        let sources_with = |bitrate: u16| {
            Arc::new(tuliprox_core::model::SourcesConfig {
                inputs: vec![Arc::new(ConfigInput {
                    name: Arc::from("test-radio"),
                    input_type: shared::model::InputType::MusicRadio,
                    enabled: true,
                    radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(bitrate)] }),
                    ..ConfigInput::default()
                })],
                ..tuliprox_core::model::SourcesConfig::default()
            })
        };
        state.app_config.sources.store(sources_with(320));
        state.radio.sync(&state).await;
        assert_eq!(instances.count(), 1, "no new pipeline before the boundary");
        assert_eq!((instances.pipeline(0).starts(), instances.pipeline(0).stops()), (1, 0));

        // At the boundary a new pipeline instance starts with the
        // new bitrate; the listener stays connected and reads the
        // new instance chunk from the shared fan-out.
        station.on_item_boundary("track-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2, "boundary built exactly one new pipeline");
        assert_eq!(instances.pipeline(0).stops(), 1, "old pipeline stops at the boundary");
        assert_eq!(instances.pipeline(1).bitrate_kbps(), 320, "new pipeline carries the new bitrate");
        assert_eq!(instances.pipeline(1).codec(), CodecKind::Mp3);
        assert_eq!(instances.pipeline(1).starts(), 1, "new pipeline starts at the boundary");
        let second = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(second.len(), 20_000);
        assert!(second.iter().all(|byte| *byte == b'b'), "listener still receives, now from the new pipeline");

        // The surviving listener guard releases the current runtime.
        drop(body);
        for _ in 0..100 {
            if instances.supervisor(1).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            instances.supervisor(1).subscriber_count().await,
            0,
            "pre-rebuild listener unsubscribes from the rebuilt runtime"
        );

        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
        state.radio.sync(&state).await;
        assert!(state.radio.station("test-radio::Jazz").await.is_none(), "removed station leaves the registry");
        assert_eq!(instances.pipeline(1).stops(), 1, "removed station stops its current pipeline");
        assert_eq!(
            instances.supervisor(1).subscribe("track-1", 0).await,
            Err(SupervisorError::Stopped),
            "removed station supervisor is stopped"
        );
    }

    #[tokio::test]
    async fn reload_changed_format_ends_listeners_at_the_boundary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(listener.codec, CodecKind::Mp3);
        let mut body = Box::pin(radio_body_stream(listener, false));
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        assert!(first.iter().all(|byte| *byte == b'a'), "first chunk comes from the mp3 pipeline");
        assert_eq!(instances.count(), 1);

        station.apply_config(station_config_with_format(192, RadioFormat::Aac)).await;
        assert_eq!(instances.count(), 1, "no new pipeline before the boundary");

        station.on_item_boundary("track-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2, "boundary built exactly one new pipeline");
        assert_eq!(instances.pipeline(0).stops(), 1, "mp3 pipeline stops at the boundary");
        assert_eq!(instances.pipeline(1).codec(), CodecKind::Aac, "new pipeline encodes aac");
        assert_eq!(instances.pipeline(1).starts(), 1, "aac pipeline starts at the boundary");

        // The mp3 response ends here: its content type cannot
        // become audio/aac mid-response.
        let ended = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap();
        assert!(ended.is_none(), "format change ends the existing listener response at the boundary");
        drop(body);

        // A listener that joins now gets the new format.
        let joined = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(joined.codec, CodecKind::Aac);
        let mut joined_body = Box::pin(radio_body_stream(joined, false));
        let chunk = tokio::time::timeout(Duration::from_secs(5), joined_body.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(chunk.len(), 20_000);
        assert!(chunk.iter().all(|byte| *byte == b'b'), "new listener hears the aac pipeline");
        assert_eq!(instances.count(), 2, "joining the rebuilt station builds no further pipeline");
    }

    #[tokio::test]
    async fn radio_station_stop_closes_connected_listener_stream() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let pipeline = FakePipeline::new();
        let (station, supervisor) = fake_station(pipeline.clone(), 192).await;

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let mut body = Box::pin(radio_body_stream(listener, false));
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(first.len(), 20_000);

        station.stop().await;
        assert_eq!(pipeline.stops(), 1);
        assert!(!supervisor.is_running().await);
        let ended = tokio::time::timeout(Duration::from_secs(1), body.next()).await.expect("stop must end body stream");
        assert!(ended.is_none(), "listener body must finish when station stops");
    }

    /// An encoder stand-in that stays alive until the gate file
    /// named by `TULIPROX_TEST_ENCODER_GATE` appears, then exits.
    #[cfg(unix)]
    fn gated_encoder_script(dir: &std::path::Path) -> PathBuf {
        let script = dir.join("gated-encoder.sh");
        tuliprox_channels::test_support::write_executable_script(
            &script,
            "#!/bin/sh\nwhile [ ! -e \"$TULIPROX_TEST_ENCODER_GATE\" ]; do sleep 0.02; done\nexit 0\n",
        );
        script
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dead_encoder_on_radio_station_reports_failure_and_closes_listener() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let gate = temp.path().join("encoder-gate");
        std::env::set_var("TULIPROX_TEST_ENCODER_GATE", &gate);
        let cfg = station_config(192);
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), cfg.clone()));
        let settings = AudioSettings {
            ffmpeg_path: gated_encoder_script(temp.path()),
            stall_timeout: Duration::from_secs(30),
            stop_timeout: Duration::from_secs(5),
            ..AudioSettings::default()
        };
        let station_ref = Arc::downgrade(&station);
        let builder: RuntimeBuilder = Arc::new(move |cfg, tracks, playout, limiter, shared_fanout| {
            let shared_tracks = Arc::new(std::sync::RwLock::new(
                tracks
                    .values()
                    .map(|track| {
                        (
                            track.candidate_id.clone(),
                            TrackInfo::new(
                                track.path.clone(),
                                tuliprox_channels::audio::pipeline::format_track_title(&track.artist, &track.title),
                                track.duration_ms,
                            ),
                        )
                    })
                    .collect(),
            ));
            let shared_candidates = Arc::new(std::sync::RwLock::new(
                tracks
                    .values()
                    .map(|track| {
                        PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                    })
                    .collect(),
            ));
            let shared_playout = playout.map(|p| Arc::new(std::sync::Mutex::new(p.clone())));
            RadioStation::build_runtime_with_settings(
                cfg,
                shared_tracks,
                shared_candidates,
                shared_playout,
                limiter,
                shared_fanout,
                &station_ref,
                settings.clone(),
            )
        });
        station.inner.lock().await.builder = Some(builder);

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let mut body = Box::pin(radio_body_stream(listener, false));
        // Release the encoder only after the session is installed.
        std::fs::write(&gate, b"").unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .expect("dead encoder must close listener body");
        assert!(ended.is_none());

        let runtime = station.current_runtime().await.expect("runtime");
        let started = tokio::time::Instant::now();
        while started.elapsed() < Duration::from_secs(2) {
            if !runtime.is_running().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!runtime.is_running().await, "dead encoder must report failure to supervisor");
        // No retry assertion here: whether the backoff still covers
        // the next listen depends on real elapsed time, and the
        // paused-clock supervisor tests own the retry timing.
    }

    fn tagged_catalog_entry(path: String) -> tuliprox_library::library::MetadataCacheEntry {
        use tuliprox_library::library::{MetadataCacheEntry, MusicMetadata};
        MetadataCacheEntry::new(
            path,
            1,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: "Canim".to_string(),
                artist: "Tag Artist".to_string(),
                album_artist: Some("Tag Artist".to_string()),
                album: "Tag Album".to_string(),
                artists: vec!["Tag Artist".to_string()],
                album_artists: vec!["Tag Artist".to_string()],
                title_tagged: true,
                artist_tagged: true,
                album_artist_tagged: true,
                album_tagged: true,
                ..MusicMetadata::default()
            }),
        )
    }

    #[tokio::test]
    async fn catalog_applies_the_stored_folder_resolution_and_tags_win() {
        use std::collections::BTreeMap;
        use tuliprox_library::library::{
            folder_cache_key, DeezerCache, FolderDecision, FolderRole, MetadataCacheEntry, MetadataStorage,
            MusicMetadata, UNKNOWN_ARTIST,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().join("storage");
        let lib = dir.path().join("lib");
        let resolved_path = resolve_metadata_storage_path(None, &storage_dir.to_string_lossy());
        let storage = MetadataStorage::new(resolved_path);
        storage.initialize().await.expect("storage init");
        let mut cache = DeezerCache::default();
        cache.folders.insert(
            folder_cache_key(&lib, Path::new("DarioMoreno")),
            FolderDecision {
                role: FolderRole::Artist,
                artist: Some("Dario Moreno".to_string()),
                track_albums: BTreeMap::from([
                    ("Away.mp3".to_string(), "First Album".to_string()),
                    ("Canim.mp3".to_string(), "Second Album".to_string()),
                ]),
                fingerprint: "fp".to_string(),
                updated_at: 1,
            },
        );
        cache.save(&storage.deezer_dir()).await.expect("cache save");

        let plain = MetadataCacheEntry::new(
            lib.join("DarioMoreno").join("Away.mp3").to_string_lossy().into_owned(),
            1,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: "Away".to_string(),
                artist: UNKNOWN_ARTIST.to_string(),
                album_artist: Some(UNKNOWN_ARTIST.to_string()),
                album: "Dario Moreno".to_string(),
                artists: vec![UNKNOWN_ARTIST.to_string()],
                album_artists: vec![UNKNOWN_ARTIST.to_string()],
                ..MusicMetadata::default()
            }),
        );
        storage.store(&plain).await.expect("store plain");
        let tagged = tagged_catalog_entry(lib.join("DarioMoreno").join("Canim.mp3").to_string_lossy().into_owned());
        storage.store(&tagged).await.expect("store tagged");

        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            metadata_update: Some(tuliprox_core::model::MetadataUpdateConfig {
                deezer: tuliprox_core::model::DeezerConfig { enabled: true, ..Default::default() },
                ..Default::default()
            }),
            library: Some(crate::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![crate::model::LibraryScanDirectory {
                    enabled: true,
                    path: lib.to_string_lossy().into_owned(),
                    content_type: LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: Arc::from(""),
                    series_category: Arc::from(""),
                    music_category: Arc::from(""),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..Config::default()
        };
        let tracks = load_music_catalog(&config).await;
        assert_eq!(tracks.len(), 2);
        let away = tracks.iter().find(|track| track.title == "Away").expect("away track");
        assert_eq!(away.artist, "Dario Moreno");
        assert_eq!(away.album, "First Album");
        assert_eq!(away.album_artist, "Dario Moreno");
        let canim = tracks.iter().find(|track| track.title == "Canim").expect("canim track");
        assert_eq!(canim.artist, "Tag Artist");
        assert_eq!(canim.album, "Tag Album");
    }

    #[tokio::test]
    async fn station_filter_sees_the_admin_genre_override() {
        use tuliprox_library::library::{
            MetadataCacheEntry, MetadataStorage, MusicMetadata, MusicOverrideStore, TrackMetadataPatch,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().join("storage");
        let lib = dir.path().join("lib");
        let resolved_path = resolve_metadata_storage_path(None, &storage_dir.to_string_lossy());
        let storage = MetadataStorage::new(resolved_path.clone());
        storage.initialize().await.expect("storage init");
        let path = lib.join("Band").join("Song.mp3").to_string_lossy().into_owned();
        let entry = MetadataCacheEntry::new(
            path.clone(),
            1,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: "Song".to_string(),
                artist: "Band".to_string(),
                album: "Album".to_string(),
                genre: Some("Rock".to_string()),
                genres: vec!["Rock".to_string()],
                ..MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("store entry");
        let overrides = MusicOverrideStore::new(resolved_path, Arc::new(tokio::sync::Mutex::new(())));
        let field_edits =
            TrackMetadataPatch { genres: Some(Some(vec!["Jazz".to_string()])), ..TrackMetadataPatch::default() };
        overrides.apply(&path, &field_edits, 1000).await.expect("apply override");

        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            library: Some(crate::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![crate::model::LibraryScanDirectory {
                    enabled: true,
                    path: lib.to_string_lossy().into_owned(),
                    content_type: LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: Arc::from(""),
                    series_category: Arc::from(""),
                    music_category: Arc::from(""),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..Config::default()
        };
        let tracks = load_music_catalog(&config).await;
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].genre, "Jazz");
        let jazz_filter = shared::foundation::get_filter(r#"Genre = "Jazz""#, None).expect("filter parses");
        assert_eq!(filter_tracks(&tracks, Some(&jazz_filter), "Jazz Station").len(), 1);
        let rock_filter = shared::foundation::get_filter(r#"Genre = "Rock""#, None).expect("filter parses");
        assert_eq!(filter_tracks(&tracks, Some(&rock_filter), "Rock Station").len(), 0);
    }

    fn station_config_on_demand(bitrate_kbps: u16, format: RadioFormat) -> RadioStationConfig {
        RadioStationConfig {
            name: Arc::from("Jazz"),
            logo: None,
            filter: None,
            order: RadioOrder::Shuffle,
            format,
            bitrate_kbps,
            idle: RadioIdle::OnDemand,
            ..Default::default()
        }
    }

    async fn fake_on_demand_station_with_instances(
        bitrate_kbps: u16,
        format: RadioFormat,
    ) -> (Arc<RadioStation>, Arc<FakeInstances>) {
        let instances = FakeInstances::new();
        let station = RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(bitrate_kbps, format));
        station.inner.lock().await.builder = Some(instances.builder());
        (Arc::new(station), instances)
    }

    async fn flush_tasks() {
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn boundary_rebuild_preserves_multi_listener_count_without_premature_stop() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;

        let listener_one =
            station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let listener_two =
            station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.supervisor(0).subscriber_count().await, 2);

        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
        station.on_item_boundary("track-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2);
        assert_eq!(
            instances.supervisor(1).subscriber_count().await,
            2,
            "same-format boundary rebuild must preserve all surviving listeners"
        );

        drop(listener_one);
        flush_tasks().await;
        assert_eq!(instances.supervisor(1).subscriber_count().await, 1);
        tokio::time::advance(Duration::from_secs(35)).await;
        flush_tasks().await;
        assert!(instances.supervisor(1).is_running().await, "second listener still connected");
        assert_eq!(instances.pipeline(1).stops(), 0);

        drop(listener_two);
        flush_tasks().await;
        assert_eq!(instances.supervisor(1).subscriber_count().await, 0);
        tokio::time::advance(Duration::from_secs(31)).await;
        flush_tasks().await;
        assert!(!instances.supervisor(1).is_running().await);
        assert_eq!(instances.pipeline(1).stops(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn boundary_rebuild_during_idle_grace_with_zero_listeners_does_not_leak_phantom_subscriber() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        flush_tasks().await;
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
        assert!(instances.supervisor(0).is_running().await);

        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
        station.on_item_boundary("track-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2);
        assert_eq!(
            instances.supervisor(1).subscriber_count().await,
            0,
            "zero-listener rebuild must not invent a phantom subscriber"
        );
        assert!(!instances.supervisor(1).is_running().await);
        assert_eq!(instances.pipeline(1).starts(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn boundary_rebuild_on_format_change_seeds_zero_subscribers_and_old_guards_do_not_corrupt_new_listener() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;

        let old_listener =
            station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        station.apply_config(station_config_with_format(192, RadioFormat::Aac)).await;
        station.on_item_boundary("track-1", 0).await.unwrap();

        assert_eq!(instances.pipeline(1).starts(), 1);
        assert_eq!(
            instances.supervisor(1).subscriber_count().await,
            0,
            "format change closes old listeners and seeds zero surviving subscribers"
        );

        let new_listener =
            station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.supervisor(1).subscriber_count().await, 1);

        drop(old_listener);
        flush_tasks().await;
        assert_eq!(
            instances.supervisor(1).subscriber_count().await,
            1,
            "closing old format listener guard must not decrement new format listener count"
        );
        drop(new_listener);
        flush_tasks().await;
        assert_eq!(instances.supervisor(1).subscriber_count().await, 0);
    }

    #[test]
    fn playout_file_name_contains_no_colon_or_path_separator() {
        let station = RadioStation::new("my/input::Jazz:Night".to_string(), station_config(192));
        let file_name = station.playout_file_name();
        assert_eq!(file_name, "my%2Finput%3A%3AJazz%3ANight.json");
        assert!(!file_name.contains(':'), "playout filename must be valid on Windows: {file_name}");
        assert!(!file_name.contains('/'), "playout filename must have no slash: {file_name}");
        assert!(!file_name.contains('\\'), "playout filename must have no backslash: {file_name}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn now_playing_does_not_rewrite_unchanged_playout() {
        use std::os::unix::fs::MetadataExt;
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;

        let first = station.now_playing(&state.radio, &state).await;
        assert!(first.is_some());
        let playout_path = RadioStation::playout_directory(&storage).join(station.playout_file_name());
        let ino_before = std::fs::metadata(&playout_path).expect("playout saved").ino();

        let second = station.now_playing(&state.radio, &state).await;
        assert!(second.is_some());
        let ino_after = std::fs::metadata(&playout_path).expect("playout still present").ino();
        assert_eq!(ino_before, ino_after, "unchanged playout must not be rewritten on every now_playing poll");
    }

    #[tokio::test]
    async fn saturated_cold_listen_releases_published_track_maps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline, 192).await;
        let storage = temp.path().to_string_lossy().into_owned();

        let saturated = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await;
        assert_eq!(saturated.err().unwrap(), RadioListenError::Saturated);

        let inner = station.inner.lock().await;
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "saturated cold listen keeps no track map");
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "saturated cold listen keeps no candidates");
        assert_eq!(inner.tracks.len(), 0, "saturated cold listen keeps no test track map");
    }

    #[tokio::test]
    async fn joining_a_running_station_does_not_prune_its_playout() {
        use tuliprox_channels::playout::{PlayoutData, PlayoutItem};
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        station.inner.lock().await.builder =
            Some(recording_builder_with_gate(Arc::clone(&builds), Arc::new(RunningGate::default())));
        let mut track_b = fake_track();
        track_b.candidate_id = "track-b".to_string();
        let mut track_c = fake_track();
        track_c.candidate_id = "track-c".to_string();
        let tracks = vec![fake_track(), track_b, track_c];
        let first = station.listen_on_tracks(tracks.clone(), TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(builds.lock().unwrap().len(), 1);
        // Rewind the shared schedule to an old segment the feeder is
        // still playing through, with B next after A.
        let candidates: Vec<tuliprox_channels::PlayoutCandidate> = tracks
            .iter()
            .map(|track| {
                tuliprox_channels::PlayoutCandidate::new(
                    track.candidate_id.clone(),
                    track.duration_ms,
                    track.title.clone(),
                )
            })
            .collect();
        let old_schedule = PlayoutData {
            anchor_utc_ms: 1_000,
            horizon_ms: 300_000,
            items: vec![
                PlayoutItem { candidate_id: "track-1".to_string(), start_utc_ms: 1_000, duration_ms: 100_000 },
                PlayoutItem { candidate_id: "track-b".to_string(), start_utc_ms: 101_000, duration_ms: 100_000 },
                PlayoutItem { candidate_id: "track-c".to_string(), start_utc_ms: 201_000, duration_ms: 100_000 },
            ],
            enumerator: tuliprox_channels::enumerator::EnumeratorState::Chronological { position: 3 },
        };
        {
            let mut inner = station.inner.lock().await;
            inner.playout = Some(Arc::new(std::sync::Mutex::new(Playout::from_data(old_schedule, &candidates))));
        }
        builds.lock().unwrap()[0].live_position.lock().unwrap().replace(("track-1".to_string(), 50_000, Some(1_000)));

        let second = station.listen_on_tracks(tracks.clone(), TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(builds.lock().unwrap().len(), 1, "joining a running station builds no fresh runtime");
        let subscribed = builds.lock().unwrap()[0].subscribed.lock().unwrap().clone();
        assert_eq!(subscribed.last().cloned(), Some(("track-1".to_string(), 50_000, Some(1_000))));
        let inner = station.inner.lock().await;
        let items = inner.playout.as_ref().expect("playout kept").lock().unwrap();
        let starts: Vec<u64> = items.items().iter().map(|item| item.start_utc_ms).collect();
        assert!(starts.contains(&101_000), "the running schedule keeps B after A: {starts:?}");
        drop(second);
        drop(first);
    }

    #[tokio::test]
    async fn saturated_second_listen_keeps_pending_start_track_maps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        let gate = Arc::new(RunningGate::default());
        gate.arm();
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        station.inner.lock().await.builder = Some(recording_builder_with_gate(Arc::clone(&builds), Arc::clone(&gate)));
        let station_first = Arc::clone(&station);
        let storage_first = storage.clone();
        let first = tokio::spawn(async move {
            station_first.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage_first).await
        });
        gate.entered().await;
        // A second cold listen publishes newer maps and fails on the
        // saturated limiter: it must not clear the maps the pending
        // first start still needs.
        let saturated = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await;
        assert_eq!(saturated.err().unwrap(), RadioListenError::Saturated);
        gate.open();
        let listener = first.await.unwrap().unwrap();
        let inner = station.inner.lock().await;
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "the pending start keeps its track map");
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 1, "the pending start keeps its candidates");
        drop(listener);
    }

    #[tokio::test]
    async fn cancelled_cold_listen_releases_published_track_maps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        let gate = Arc::new(RunningGate::default());
        gate.arm();
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        station.inner.lock().await.builder = Some(recording_builder_with_gate(Arc::clone(&builds), Arc::clone(&gate)));
        let station_first = Arc::clone(&station);
        let storage_first = storage.clone();
        let first = tokio::spawn(async move {
            station_first.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage_first).await
        });
        gate.entered().await;
        assert_eq!(station.inner.lock().await.shared_tracks.read().unwrap().len(), 1, "maps published before the wait");
        first.abort();
        // The cancellation rollback runs on a spawned task; poll
        // until it lands instead of assuming a fixed delay.
        for _ in 0..200 {
            if station.inner.lock().await.shared_tracks.read().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let inner = station.inner.lock().await;
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "cancelled cold listen releases its maps");
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "cancelled cold listen releases its candidates");
    }

    #[tokio::test]
    async fn idle_handoff_seeds_paused_cursor_on_the_fresh_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let paused_config = RadioStationConfig { idle: RadioIdle::PauseOnIdle, ..station_config(192) };
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig {
                    stations: vec![RadioStationConfig {
                        filter: Some("Genre = \"Jazz\"".to_string()),
                        ..paused_config
                    }],
                }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        let mut jazz = fake_track();
        jazz.genre = "Jazz".to_string();
        state.radio.seed_catalog_for_test(vec![jazz]).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let instances = FakeInstances::new();
        station.inner.lock().await.builder = Some(instances.builder());

        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
        drop(listener);
        for _ in 0..100 {
            if instances.supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        station
            .apply_config(RadioStationConfig {
                filter: Some("Genre = \"Jazz\"".to_string()),
                bitrate_kbps: 256,
                idle: RadioIdle::PauseOnIdle,
                ..station_config(192)
            })
            .await;
        station.on_item_boundary("track-1", 0).await.unwrap();

        assert_eq!(instances.count(), 2, "the handoff installs a fresh runtime");
        let paused = instances.supervisor(1).paused_position().await.expect("fresh runtime carries the paused cursor");
        assert_eq!(paused.0, "track-1");
        assert!(paused.1 < 3_600_000, "the seeded offset lands inside the boundary track: {paused:?}");
        assert!(paused.2.is_some(), "the seeded cursor names its occurrence: {paused:?}");
    }

    #[tokio::test]
    async fn head_info_reports_running_runtime_codec_until_the_format_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline, 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(
            state.radio.station_head_info("test-radio::Jazz").await.map(|(codec, _)| codec),
            Some(CodecKind::Mp3)
        );

        // The configured format flips to AAC, but GET still joins
        // the running MP3 runtime until the boundary handoff.
        station.apply_config(station_config_with_format(192, RadioFormat::Aac)).await;
        assert_eq!(
            state.radio.station_head_info("test-radio::Jazz").await.map(|(codec, _)| codec),
            Some(CodecKind::Mp3),
            "HEAD reports the codec GET would join"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn now_playing_poll_does_not_rewrite_the_playout_of_a_running_station() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline, 192).await;

        let mut other = fake_track();
        other.candidate_id = "track-2".to_string();
        other.title = "Other".to_string();
        let listener = station
            .listen_on_tracks(vec![fake_track(), other.clone()], TranscodeLimiter::new(4), &storage)
            .await
            .unwrap();
        let active_playout = station.inner.lock().await.playout.clone().expect("playout installed");

        // An edit removes the playing track from the catalog and
        // changes the station order; the poll must still read the
        // active schedule instead of rebuilding it mid-playback.
        state.radio.seed_catalog_for_test(vec![other]).await;
        station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(192) }).await;

        let playing = station.now_playing(&state.radio, &state).await.expect("playing track reported");
        assert_eq!(playing.title, "Time", "poll reports the track the feeder still plays");
        assert_eq!(playing.artist, "Pink Floyd");
        let after = station.inner.lock().await.playout.clone().expect("playout still installed");
        assert!(
            Arc::ptr_eq(&active_playout, &after),
            "now-playing poll must not replace the playout object the feeder holds"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn visible_subsonic_only_stations_read_the_processed_m3u_database() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let mut target = test_target("subsonic-only");
        target.output =
            vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
                ..ConfigInput::default()
            })],
            sources: vec![tuliprox_core::model::ConfigSource {
                inputs: vec![Arc::from("test-radio")],
                targets: vec![Arc::new(target.clone())],
            }],
            ..Default::default()
        }));

        let radio_item = |virtual_id: u32, url: &str, name: &str| shared::model::M3uPlaylistItem {
            virtual_id: shared::model::VirtualId::new(virtual_id),
            provider_id: Arc::from("7"),
            name: Arc::from(name),
            chno: 0,
            logo: Arc::from(""),
            logo_small: Arc::from(""),
            group: Arc::from("Radio"),
            title: Arc::from(""),
            parent_code: Arc::from(""),
            audio_track: Arc::from(""),
            time_shift: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(url),
            epg_channel_id: None,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            t_stream_url: Arc::from(""),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: 0,
            additional_properties: None,
            input_stream_id: Arc::from(""),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        };
        let persist = |items: Vec<(u32, shared::model::M3uPlaylistItem)>| {
            let cfg = state.app_config.config.load();
            let target_path =
                tuliprox_repository::get_target_storage_path(&cfg, "subsonic-only").expect("target storage path");
            let path = tuliprox_repository::m3u_get_file_path_for_db(&target_path);
            drop(cfg);
            std::fs::create_dir_all(path.parent().expect("db parent")).expect("target storage dir created");
            let mut tree = crate::repository::BPlusTree::<u32, shared::model::M3uPlaylistItem>::new();
            for (id, item) in items {
                tree.insert(id, item);
            }
            tree.store(&path).expect("m3u database persists");
        };

        // The processed database renamed the station during target
        // processing: the listing shows the processed name.
        persist(vec![(7, radio_item(7, "radio://test-radio::Jazz", "Jazz FM"))]);
        let visible = visible_radio_stations(&state.app_config, &target).await;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].name, "Jazz FM", "subsonic-only listing reads the processed database");

        // A processed database without the station suppresses the
        // configuration fallback instead of resurrecting it.
        persist(vec![(8, radio_item(8, "http://example.invalid/other", "Other"))]);
        let visible = visible_radio_stations(&state.app_config, &target).await;
        assert_eq!(visible.len(), 0, "existing empty database keeps the config fallback off");

        // Losing the database after a publication fails closed: the
        // marker keeps the configuration fallback off.
        let target_path =
            tuliprox_repository::get_target_storage_path(&state.app_config.config.load(), "subsonic-only")
                .expect("target storage path");
        tuliprox_repository::write_radio_lineup_marker(&target_path).expect("marker written");
        std::fs::remove_file(tuliprox_repository::m3u_get_file_path_for_db(&target_path)).expect("database removed");
        let visible = visible_radio_stations(&state.app_config, &target).await;
        assert_eq!(visible.len(), 0, "missing database after publication must not resurrect excluded stations");
    }

    #[tokio::test]
    async fn boundary_keeps_upcoming_occurrence_when_the_feeder_reports_ahead_of_the_clock() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        station.set_app_state(Arc::downgrade(&state));

        let mut other = fake_track();
        other.candidate_id = "track-2".to_string();
        other.title = "Other".to_string();
        state.radio.seed_catalog_for_test(vec![fake_track(), other.clone()]).await;
        let _listener =
            station.listen_on_tracks(vec![fake_track(), other], TranscodeLimiter::new(4), &storage).await.unwrap();

        let first_start = {
            let inner = station.inner.lock().await;
            let playout = inner.playout.as_ref().expect("playout installed");
            let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.item_at(now_ms()).expect("current item").0.start_utc_ms
        };
        let second_start = first_start + 3_600_000;

        station.apply_config(station_config(320)).await;
        station.on_item_boundary_at("track-2", 0, Some(second_start)).await.unwrap();

        assert_eq!(instances.count(), 2, "boundary built the fresh pipeline");
        assert_eq!(
            instances.pipeline(1).last_start(),
            Some(("track-2".to_string(), 0, Some(second_start))),
            "the upcoming boundary wins over the still-current previous track"
        );
    }

    #[tokio::test]
    async fn empty_collection_retirement_is_fenced_to_the_runtime_and_generation_it_retired() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let (old_runtime, generation) = {
            let inner = station.inner.lock().await;
            (inner.runtime.clone().expect("runtime installed"), inner.config_generation)
        };

        // A newer reload and listen publish a replacement runtime
        // and fresh maps after the empty refresh released the lock.
        let replacement = {
            let mut inner = station.inner.lock().await;
            let fresh =
                RadioStation::build_runtime_for(&inner, TranscodeLimiter::new(4), None, &Arc::downgrade(&station));
            inner.runtime = Some(Arc::clone(&fresh));
            inner.runtime_predecessors.clear();
            fresh
        };
        station.apply_config(station_config(320)).await;
        let new_generation = station.inner.lock().await.config_generation;
        assert_ne!(new_generation, generation);

        assert!(
            !station.retire_empty_collection(&old_runtime, generation).await,
            "a superseded runtime retires nothing"
        );
        assert!(!station.retire_empty_collection(&replacement, generation).await, "a stale generation retires nothing");
        {
            let inner = station.inner.lock().await;
            assert!(
                inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &replacement)),
                "replacement runtime stays installed"
            );
            assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "replacement maps stay intact");
            assert_eq!(inner.tracks.len(), 1, "replacement test track map stays intact");
        }

        {
            let inner = station.inner.lock().await;
            assert!(
                !*inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                "a stale retirement arms no stop barrier"
            );
        }
        assert!(station.retire_empty_collection(&replacement, new_generation).await, "the owning refresh retires");
        let inner = station.inner.lock().await;
        assert!(
            *inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            "the owning retirement arms the stop barrier together with the detach"
        );
        assert!(inner.runtime.is_none(), "runtime retired");
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "maps cleared by the owning retirement");
    }

    #[tokio::test]
    async fn reload_during_boundary_refresh_defers_the_prepare_to_the_next_boundary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        station.set_app_state(Arc::downgrade(&state));
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;

        let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let playout_file = RadioStation::playout_directory(&storage).join(station.playout_file_name());
        let saved_before = std::fs::read(&playout_file).expect("listen persists the seeded playout");

        // Order change: the boundary refresh stages a replacement
        // snapshot, then preparation installs it only while the
        // refresh generation still owns the station.
        station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(192) }).await;
        let gate = Arc::new(tokio::sync::Notify::new());
        *station.boundary_gate.lock().unwrap() = Some(Arc::clone(&gate));
        let station_ref = Arc::clone(&station);
        let boundary = tokio::spawn(async move { station_ref.on_item_boundary("track-1", 0).await });

        // Wait until the refresh finished staging and reached the
        // gate, then land the next reload before preparation can
        // reacquire the station lock and install anything.
        tokio::time::timeout(std::time::Duration::from_secs(5), station.boundary_reached.notified())
            .await
            .expect("boundary refresh reaches the gate");
        station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(128) }).await;
        gate.notify_one();
        boundary.await.expect("boundary task").unwrap();

        assert_eq!(instances.count(), 1, "no fresh pipeline is built from the stale refresh");
        assert_eq!(instances.pipeline(0).stops(), 0, "the old runtime is not retired");
        assert!(station.inner.lock().await.pending_rebuild, "the rebuild stays pending for the next boundary");
        assert_eq!(
            std::fs::read(&playout_file).expect("playout file still there"),
            saved_before,
            "a discarded refresh must not persist its staged snapshot"
        );
    }

    #[tokio::test]
    async fn stale_boundary_callback_from_a_replaced_session_is_rejected() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let installed = station.inner.lock().await.runtime.clone().expect("runtime installed");
        let delegating = Arc::new(DelegatingRuntime::new(installed, 7));
        let boundary_calls = Arc::clone(&delegating.boundary_calls);
        station.inner.lock().await.runtime = Some(delegating);

        // A callback emitted by session 9 reaches the station after
        // session 7 was installed: it must not touch the new runtime.
        station.on_item_boundary_from(9, "track-1", 0, None).await.expect("stale callback is dropped");
        assert!(
            boundary_calls.lock().unwrap().is_empty(),
            "the installed runtime must not see a callback from another session"
        );

        station.on_item_boundary_from(7, "track-1", 0, None).await.expect("own callback delegates");
        assert_eq!(boundary_calls.lock().unwrap().as_slice(), ["track-1"], "the emitting session's callback lands");
    }

    #[tokio::test]
    async fn station_stop_waits_for_empty_collection_retirement_to_finish_stopping() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        station.set_app_state(Arc::downgrade(&state));
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;
        let _listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();

        let installed = station.inner.lock().await.runtime.clone().expect("runtime installed");
        let mut delegating = DelegatingRuntime::new(installed, 7);
        delegating.stop_blocking = true;
        let delegating = Arc::new(delegating);
        station.inner.lock().await.runtime = Some(Arc::clone(&delegating) as Arc<dyn StationRuntime>);

        // The filter now matches nothing and a rebuild is pending:
        // the next boundary retires the runtime and stops it.
        state.radio.seed_catalog_for_test(vec![]).await;
        station.apply_config(station_config(128)).await;
        let station_ref = Arc::clone(&station);
        let boundary = tokio::spawn(async move { station_ref.on_item_boundary("track-1", 0).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), delegating.stop_entered.notified())
            .await
            .expect("retirement reaches the blocking stop");

        let station_ref = Arc::clone(&station);
        let stop = tokio::spawn(async move { station_ref.stop().await });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!stop.is_finished(), "station stop must wait out the retirement cleanup");

        delegating.stop_release.notify_one();
        boundary.await.expect("boundary task").expect("boundary completes");
        tokio::time::timeout(std::time::Duration::from_secs(5), stop)
            .await
            .expect("station stop finishes in time")
            .expect("join");
    }

    #[tokio::test]
    async fn visible_radio_stations_resolves_subsonic_only_target_from_inputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let mut target = test_target("subsonic-only");
        target.output =
            vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
        let input = Arc::new(ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig {
                stations: vec![RadioStationConfig {
                    logo: Some(Arc::from("https://example.invalid/jazz.png")),
                    ..station_config(192)
                }],
            }),
            ..ConfigInput::default()
        });
        let sources = tuliprox_core::model::SourcesConfig {
            inputs: vec![input],
            sources: vec![tuliprox_core::model::ConfigSource {
                inputs: vec![Arc::from("test-radio")],
                targets: vec![Arc::new(target.clone())],
            }],
            ..Default::default()
        };
        state.app_config.sources.store(Arc::new(sources));

        let visible = visible_radio_stations(&state.app_config, &target).await;
        assert_eq!(visible.len(), 1, "subsonic-only target must resolve configured music_radio stations");
        assert_eq!(visible[0].id, "test-radio::Jazz");
        assert_eq!(visible[0].name, "Jazz");
        assert_eq!(visible[0].logo.as_deref(), Some("https://example.invalid/jazz.png"));
    }

    #[tokio::test]
    async fn boundary_rebuild_failure_closes_fanout_and_clears_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let instances = FakeInstances::new();
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        let built_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let built_ref = Arc::clone(&built_count);
        let instances_ref = Arc::clone(&instances);
        let builder: RuntimeBuilder = Arc::new(move |cfg, _tracks, _playout, _limiter, shared_fanout| {
            let idx = built_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if idx == 0 {
                let pipeline = FakePipeline::with_settings(CodecKind::Mp3, cfg.bitrate_kbps, b'a', shared_fanout);
                instances_ref
                    .pipelines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Arc::clone(&pipeline));
                let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), RadioStation::supervisor_config(cfg));
                instances_ref
                    .supervisors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Arc::clone(&supervisor));
                Arc::new(SupervisorRuntime { supervisor, pipeline })
            } else {
                struct FailingBoundaryRuntime {
                    fanout: RingFanout<Vec<u8>>,
                }
                impl StationRuntime for FailingBoundaryRuntime {
                    fn subscribe<'a>(
                        &'a self,
                        _candidate_id: &'a str,
                        _offset_ms: u64,
                    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>
                    {
                        Box::pin(async {
                            Err(SupervisorError::Pipeline(tuliprox_channels::PipelineError::new("boom")))
                        })
                    }
                    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                        Box::pin(async {})
                    }
                    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
                        Box::pin(async { false })
                    }
                    fn subscriber_count(
                        &self,
                    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
                        Box::pin(async { 0 })
                    }
                    fn seed_subscribers(
                        &self,
                        _count: usize,
                    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                        Box::pin(async {})
                    }
                    fn start_boundary<'a>(
                        &'a self,
                        _candidate_id: &'a str,
                        _offset_ms: u64,
                    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>
                    {
                        Box::pin(async {
                            Err(SupervisorError::Pipeline(tuliprox_channels::PipelineError::new("boom")))
                        })
                    }
                    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                        Box::pin(async {})
                    }
                    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                        Box::pin(async {})
                    }
                    fn on_item_boundary<'a>(
                        &'a self,
                        _candidate_id: &'a str,
                        _offset_ms: u64,
                    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>
                    {
                        Box::pin(async { Ok(()) })
                    }
                    fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }
                    fn codec(&self) -> CodecKind { CodecKind::Mp3 }
                }
                Arc::new(FailingBoundaryRuntime { fanout: shared_fanout.unwrap_or_else(|| RingFanout::new(16)) })
            }
        });
        station.inner.lock().await.builder = Some(builder);

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let mut body = Box::pin(radio_body_stream(listener, false));
        let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
        assert_eq!(first.len(), 20_000);

        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
        let err = station.on_item_boundary("track-1", 0).await.unwrap_err();
        assert!(matches!(err, SupervisorError::Pipeline(_)));
        assert!(station.current_runtime().await.is_none(), "failed boundary runtime must be cleared");
        assert!(instances.pipeline(0).fanout().is_closed(), "shared fanout must close so surviving listeners finish");
        let ended = tokio::time::timeout(Duration::from_secs(1), body.next()).await.expect("body must finish");
        assert!(ended.is_none());
    }

    /// Test runtime with gated subscribe/start/stop so a test can
    /// hold one handoff step open while another task runs.
    struct GatedRuntime {
        events: Arc<std::sync::Mutex<Vec<String>>>,
        fanout: RingFanout<Vec<u8>>,
        running: Arc<std::sync::atomic::AtomicBool>,
        stopped: Arc<std::sync::atomic::AtomicBool>,
        subscribers: Arc<std::sync::atomic::AtomicUsize>,
        stop_gate: Option<Arc<tokio::sync::Notify>>,
        subscribe_gate: Option<Arc<tokio::sync::Notify>>,
        start_event: Option<&'static str>,
        subscribe_event: Option<&'static str>,
    }

    impl GatedRuntime {
        fn record(&self, event: &str) {
            self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(event.to_string());
        }
    }

    impl StationRuntime for GatedRuntime {
        fn subscribe<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.record("subscribe-entered");
                if let Some(gate) = self.subscribe_gate.as_ref() {
                    gate.notified().await;
                }
                if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(SupervisorError::Stopped);
                }
                if let Some(event) = self.subscribe_event {
                    self.record(event);
                }
                self.running.store(true, std::sync::atomic::Ordering::SeqCst);
                self.subscribers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        }
        fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                self.subscribers.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            })
        }
        fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            let running = Arc::clone(&self.running);
            Box::pin(async move { running.load(std::sync::atomic::Ordering::SeqCst) })
        }
        fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
            let subscribers = Arc::clone(&self.subscribers);
            Box::pin(async move { subscribers.load(std::sync::atomic::Ordering::SeqCst) })
        }
        fn seed_subscribers(
            &self,
            count: usize,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let subscribers = Arc::clone(&self.subscribers);
            Box::pin(async move {
                subscribers.store(count, std::sync::atomic::Ordering::SeqCst);
            })
        }
        fn start_boundary<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                if let Some(event) = self.start_event {
                    self.record(event);
                }
                self.running.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        }
        fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let stopped = Arc::clone(&self.stopped);
            Box::pin(async move {
                stopped.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        }
        fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                self.record("stop-begin");
                if let Some(gate) = self.stop_gate.as_ref() {
                    gate.notified().await;
                }
                self.record("stop-end");
                self.running.store(false, std::sync::atomic::Ordering::SeqCst);
                self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
            })
        }
        fn on_item_boundary<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }
        fn codec(&self) -> CodecKind { CodecKind::Mp3 }
    }

    fn gated_runtime(
        events: Arc<std::sync::Mutex<Vec<String>>>,
        fanout: RingFanout<Vec<u8>>,
        stop_gate: Option<Arc<tokio::sync::Notify>>,
        start_event: Option<&'static str>,
        subscribe_event: Option<&'static str>,
    ) -> Arc<GatedRuntime> {
        Arc::new(GatedRuntime {
            events,
            fanout,
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stop_gate,
            subscribe_gate: None,
            start_event,
            subscribe_event,
        })
    }

    fn recorded_events(events: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    async fn wait_for_event(events: &Arc<std::sync::Mutex<Vec<String>>>, event: &str) {
        for _ in 0..200 {
            if recorded_events(events).iter().any(|recorded| recorded == event) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("event {event} never recorded: {:?}", recorded_events(events));
    }

    #[tokio::test]
    async fn boundary_handoff_stops_old_before_admitting_listeners_to_fresh() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop_gate = Arc::new(tokio::sync::Notify::new());
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let builder: RuntimeBuilder = {
            let events = Arc::clone(&events);
            let stop_gate = Arc::clone(&stop_gate);
            let built = Arc::clone(&built);
            Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
                let index = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
                let runtime: Arc<dyn StationRuntime> = if index == 0 {
                    Arc::new(GatedRuntime {
                        events: Arc::clone(&events),
                        fanout,
                        running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        stop_gate: Some(Arc::clone(&stop_gate)),
                        subscribe_gate: None,
                        start_event: None,
                        subscribe_event: None,
                    })
                } else {
                    Arc::new(GatedRuntime {
                        events: Arc::clone(&events),
                        fanout,
                        running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        stop_gate: None,
                        subscribe_gate: None,
                        start_event: Some("fresh-start"),
                        subscribe_event: Some("fresh-subscribe"),
                    })
                };
                runtime
            })
        };
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        station.inner.lock().await.builder = Some(builder);

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;

        let boundary_station = Arc::clone(&station);
        let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
        wait_for_event(&events, "stop-begin").await;

        let listen_station = Arc::clone(&station);
        let listen_storage = storage.clone();
        let joining = tokio::spawn(async move {
            listen_station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &listen_storage).await
        });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!joining.is_finished(), "listener must wait out the handoff, events: {:?}", recorded_events(&events));
        assert!(
            !recorded_events(&events).iter().any(|event| event == "fresh-subscribe"),
            "fresh runtime must not admit listeners before the old stop completes: {:?}",
            recorded_events(&events)
        );

        stop_gate.notify_one();
        boundary.await.unwrap().unwrap();
        let joined = joining.await.unwrap().unwrap();
        drop(joined);
        drop(listener);
        let events = recorded_events(&events);
        let stop_end = events.iter().position(|event| event == "stop-end").unwrap();
        let fresh_subscribe = events.iter().position(|event| event == "fresh-subscribe").unwrap();
        assert!(stop_end < fresh_subscribe, "old pipeline stops before fresh admits: {events:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_boundary_clears_the_handoff_flag() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop_gate = Arc::new(tokio::sync::Notify::new());
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let builder: RuntimeBuilder = {
            let events = Arc::clone(&events);
            let stop_gate = Arc::clone(&stop_gate);
            let built = Arc::clone(&built);
            Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
                let index = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
                let runtime: Arc<dyn StationRuntime> = Arc::new(GatedRuntime {
                    events: Arc::clone(&events),
                    fanout,
                    running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    stop_gate: if index == 0 { Some(Arc::clone(&stop_gate)) } else { None },
                    subscribe_gate: None,
                    start_event: None,
                    subscribe_event: None,
                });
                runtime
            })
        };
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        station.inner.lock().await.builder = Some(builder);
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;

        let boundary_station = Arc::clone(&station);
        let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
        wait_for_event(&events, "stop-begin").await;
        boundary.abort();
        let mut cleared = false;
        for _ in 0..100 {
            let inner = station.inner.lock().await;
            if !*inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
                cleared = true;
                break;
            }
            drop(inner);
            tokio::task::yield_now().await;
        }
        assert!(cleared, "a cancelled boundary must clear the handoff flag");
        stop_gate.notify_one();
    }

    #[tokio::test(start_paused = true)]
    async fn listener_gives_up_after_the_15_second_handoff_cap() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        *station.inner.lock().await.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            true;

        let listen_station = Arc::clone(&station);
        let listen_storage = storage.clone();
        let started = tokio::time::Instant::now();
        let joining = tokio::spawn(async move {
            listen_station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &listen_storage).await
        });
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(!joining.is_finished(), "listener waits while the handoff runs");

        tokio::time::advance(Duration::from_secs(14)).await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert!(!joining.is_finished(), "listener must still wait before the 15 second cap");

        tokio::time::advance(Duration::from_secs(1)).await;
        let joined = joining.await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(15), "the listener gives up exactly at the cap");
        let Err(err) = joined else { panic!("listener must give up after the cap") };
        assert_eq!(err, RadioListenError::Unavailable("radio pipeline boundary handoff in progress".to_string()));
    }

    #[tokio::test]
    async fn rebuild_replaces_a_starting_runtime_and_closes_its_fanout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscribe_gate = Arc::new(tokio::sync::Notify::new());
        let old_fanout = RingFanout::new(16);
        let mut old = gated_runtime(Arc::clone(&events), old_fanout.clone(), None, None, None);
        Arc::get_mut(&mut old).unwrap().subscribe_gate = Some(Arc::clone(&subscribe_gate));
        let instances = FakeInstances::new();
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        {
            let mut inner = station.inner.lock().await;
            inner.runtime = Some(old as Arc<dyn StationRuntime>);
            inner.builder = Some(instances.builder());
        }

        let starting_station = Arc::clone(&station);
        let starting_storage = storage.clone();
        let starting = tokio::spawn(async move {
            starting_station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &starting_storage).await
        });
        wait_for_event(&events, "subscribe-entered").await;

        station.apply_config(station_config(320)).await;
        let rebuilt = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(rebuilt);

        subscribe_gate.notify_one();
        let started = tokio::time::timeout(Duration::from_secs(2), starting).await.unwrap().unwrap().unwrap();
        drop(started);
        assert!(old_fanout.is_closed(), "the replaced runtime fan-out must close so its listener ends");
    }

    #[tokio::test]
    async fn shutdown_wins_over_a_concurrent_sync() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop_gate = Arc::new(tokio::sync::Notify::new());
        let blues_runtime =
            gated_runtime(Arc::clone(&events), RingFanout::new(16), Some(Arc::clone(&stop_gate)), None, None);
        let blues = Arc::new(RadioStation::new("test-radio::Blues".to_string(), station_config(192)));
        blues.inner.lock().await.runtime = Some(blues_runtime as Arc<dyn StationRuntime>);
        let (jazz, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        {
            let mut stations = state.radio.stations.lock().await;
            stations.insert("test-radio::Jazz".to_string(), Arc::clone(&jazz));
            stations.insert("test-radio::Blues".to_string(), Arc::clone(&blues));
        }
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        }));

        let sync_state = Arc::clone(&state);
        let syncing = tokio::spawn(async move { sync_state.radio.sync(&sync_state).await });
        wait_for_event(&events, "stop-begin").await;

        let shutdown_state = Arc::clone(&state);
        let shutting_down = tokio::spawn(async move { shutdown_state.radio.shutdown().await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        stop_gate.notify_one();
        tokio::time::timeout(Duration::from_secs(5), syncing).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), shutting_down).await.unwrap().unwrap();
        assert_eq!(state.radio.station_count().await, 0, "no station may reappear after shutdown");
    }

    fn forged_radio_state() -> Arc<AppState> {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        // Keep the tempdir alive for the process: the test state
        // writes playout files under it. The OS reclaims /tmp.
        Box::leak(Box::new(temp));
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        super::super::super::test_support::create_test_app_state(config)
    }

    #[tokio::test]
    async fn forged_m3u_radio_item_cannot_stream_a_station_from_another_input() {
        use crate::api::api_utils::serve_visible_radio_station;
        use axum::http::{Method, StatusCode};
        use shared::model::{M3uPlaylistItem, PlaylistItem, PlaylistItemHeader};

        let state = forged_radio_state();
        let mut vip = station_config(192);
        vip.name = Arc::from("Vip");
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("secret-radio::Vip".to_string(), Arc::clone(&station));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![
                Arc::new(ConfigInput {
                    name: Arc::from("evil-m3u"),
                    input_type: shared::model::InputType::M3u,
                    enabled: true,
                    ..ConfigInput::default()
                }),
                Arc::new(ConfigInput {
                    name: Arc::from("secret-radio"),
                    input_type: shared::model::InputType::MusicRadio,
                    enabled: true,
                    radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![vip] }),
                    ..ConfigInput::default()
                }),
            ],
            ..tuliprox_core::model::SourcesConfig::default()
        }));

        let m3u_item = M3uPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader {
                title: Arc::from("Vip"),
                name: Arc::from("Vip"),
                input_name: Arc::from("evil-m3u"),
                url: Arc::from("radio://secret-radio::Vip"),
                input_url: Arc::from("radio://secret-radio::Vip"),
                ..Default::default()
            },
        });
        let station = VisibleRadioStation {
            id: "secret-radio::Vip".to_string(),
            name: "Vip".to_string(),
            logo: None,
            virtual_id: 7,
            xtream_item: None,
            m3u_item: Some(m3u_item),
        };
        let mut credentials = ProxyUserCredentials::default();
        credentials.username = "alice".to_string();
        let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55201".parse().unwrap());
        let target = test_target("test");
        let response = serve_visible_radio_station(
            &state,
            &target,
            &credentials,
            &station,
            &axum::http::HeaderMap::default(),
            &fingerprint,
            &Method::GET,
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(pipeline.starts(), 0, "a forged radio url in an M3U input must not start the station");
    }

    #[tokio::test]
    async fn playlist_station_item_requires_the_music_radio_source_of_the_target() {
        let state = forged_radio_state();
        let mut vip = station_config(192);
        vip.name = Arc::from("Vip");
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![
                Arc::new(ConfigInput {
                    name: Arc::from("evil-m3u"),
                    input_type: shared::model::InputType::M3u,
                    enabled: true,
                    ..ConfigInput::default()
                }),
                Arc::new(ConfigInput {
                    name: Arc::from("secret-radio"),
                    input_type: shared::model::InputType::MusicRadio,
                    enabled: true,
                    radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![vip.clone()] }),
                    ..ConfigInput::default()
                }),
                Arc::new(ConfigInput {
                    name: Arc::from("old-radio"),
                    input_type: shared::model::InputType::MusicRadio,
                    enabled: false,
                    radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![vip] }),
                    ..ConfigInput::default()
                }),
            ],
            sources: vec![tuliprox_core::model::ConfigSource {
                inputs: vec![Arc::from("evil-m3u"), Arc::from("secret-radio"), Arc::from("old-radio")],
                targets: vec![Arc::new(test_target("mixed"))],
            }],
            ..Default::default()
        }));

        assert!(playlist_station_allowed(&state.app_config, "mixed", "secret-radio", "secret-radio::Vip"));
        assert!(!playlist_station_allowed(&state.app_config, "mixed", "evil-m3u", "secret-radio::Vip"));
        assert!(!playlist_station_allowed(&state.app_config, "mixed", "secret-radio", "secret-radio::Nope"));
        assert!(!playlist_station_allowed(&state.app_config, "mixed", "old-radio", "old-radio::Vip"));
        assert!(!playlist_station_allowed(&state.app_config, "mixed", "secret-radio", "other-radio::Vip"));
    }

    #[tokio::test]
    async fn stale_catalog_store_is_rejected_after_invalidation() {
        let registry = RadioRegistry::new(4);
        let stale_generation = *registry.catalog_generation.lock().await;
        registry.invalidate_catalog().await;
        let stored = registry.store_catalog_if_current(stale_generation, Arc::new(vec![fake_track()])).await;
        assert!(!stored, "a scan that finished after invalidation must not repopulate the cache");
        assert!(registry.catalog.lock().await.is_none());

        let generation = *registry.catalog_generation.lock().await;
        let stored = registry.store_catalog_if_current(generation, Arc::new(vec![fake_track()])).await;
        assert!(stored);
        assert_eq!(registry.catalog.lock().await.as_ref().unwrap().1.len(), 1);
    }

    #[tokio::test]
    async fn catalog_loads_with_the_currently_stored_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let registry = RadioRegistry::new(4);

        let tracks = registry.catalog(&state.app_config).await;
        assert_eq!(tracks.len(), 0, "a disabled library reads as an empty catalog");
        assert!(registry.catalog.lock().await.is_some(), "the empty snapshot is cached");
    }

    #[tokio::test]
    async fn stale_listen_generation_is_refused_without_starting() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        let stale_generation = station.inner.lock().await.config_generation;
        station.apply_config(station_config(320)).await;

        let refused = station
            .listen_on_tracks_fenced(Arc::new(vec![fake_track()]), TranscodeLimiter::new(4), &storage, stale_generation)
            .await;
        assert!(matches!(refused, Err(RadioListenError::Unavailable(_))), "stale listen must be refused");
        assert_eq!(instances.count(), 0, "stale listen builds no pipeline");

        let current_generation = station.inner.lock().await.config_generation;
        let listener = station
            .listen_on_tracks_fenced(
                Arc::new(vec![fake_track()]),
                TranscodeLimiter::new(4),
                &storage,
                current_generation,
            )
            .await
            .unwrap();
        drop(listener);
        assert_eq!(instances.count(), 1);
    }

    #[tokio::test]
    async fn order_change_rebuilds_the_playout_with_the_configured_enumerator() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        let candidates = vec![PlayoutCandidate::new("track-1", 3_600_000, "Time")];
        let resolver = StaticResolver::new(candidates);
        let saved = Playout::build(&resolver, tuliprox_channels::AnyEnumerator::chronological(), now_ms());
        Playout::save_data(&RadioStation::playout_directory(&storage), &station.playout_file_name(), &saved.data())
            .await
            .unwrap();

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        let inner = station.inner.lock().await;
        let enumerator = inner.playout.as_ref().unwrap().lock().unwrap().data().enumerator;
        assert!(
            matches!(enumerator, tuliprox_channels::EnumeratorState::Shuffled { .. }),
            "shuffle order must replace the persisted chronological enumerator: {enumerator:?}"
        );
    }

    #[tokio::test]
    async fn corrupt_playout_rebuilds_with_the_configured_order() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let mut config = station_config(192);
        config.order = RadioOrder::Sequential;
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), config));
        let instances = FakeInstances::new();
        station.inner.lock().await.builder = Some(instances.builder());
        let directory = RadioStation::playout_directory(&storage);
        tokio::fs::create_dir_all(&directory).await.unwrap();
        tokio::fs::write(directory.join(station.playout_file_name()), b"not json").await.unwrap();

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        let inner = station.inner.lock().await;
        let enumerator = inner.playout.as_ref().unwrap().lock().unwrap().data().enumerator;
        assert!(
            matches!(enumerator, tuliprox_channels::EnumeratorState::Chronological { .. }),
            "sequential order must rebuild a corrupt playout chronologically: {enumerator:?}"
        );
    }

    #[tokio::test]
    async fn removed_station_playout_file_is_deleted_on_sync() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        state.radio.sync(&state).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let instances = FakeInstances::new();
        station.inner.lock().await.builder = Some(instances.builder());
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        let playout_path = RadioStation::playout_directory(&storage).join(station.playout_file_name());
        assert!(playout_path.exists(), "listen persists the playout");

        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
        state.radio.sync(&state).await;
        assert!(state.radio.station("test-radio::Jazz").await.is_none());
        assert!(!playout_path.exists(), "removed station leaves no playout file behind");
    }

    #[tokio::test]
    async fn sync_stops_removed_stations_concurrently() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        // Two registered stations whose stops block on a boundary
        // handoff, plus their playout files. The desired sources are
        // empty, so the sync removes both.
        let mut stations = Vec::new();
        for id in ["test-radio::Jazz", "test-radio::Rock"] {
            let station = Arc::new(RadioStation::new(id.to_string(), station_config(192)));
            {
                let inner = station.inner.lock().await;
                *inner.handoff_in_progress.lock().unwrap() = true;
            }
            let playout_path = RadioStation::playout_directory(&storage).join(station.playout_file_name());
            tokio::fs::create_dir_all(playout_path.parent().expect("playout parent")).await.expect("playout dir");
            tokio::fs::write(&playout_path, b"playout").await.expect("playout file");
            state.radio.stations.lock().await.insert(id.to_string(), Arc::clone(&station));
            stations.push((station, playout_path));
        }

        let sync_state = Arc::clone(&state);
        let syncing = tokio::spawn(async move { sync_state.radio.sync(&sync_state).await });

        // Both stops must be in flight at once: a sequential stop
        // would leave the second station unstopped behind the first
        // one's blocked handoff.
        let both_stopping = async {
            loop {
                let mut stopped = 0;
                for (station, _) in &stations {
                    if station.inner.lock().await.stopped {
                        stopped += 1;
                    }
                }
                if stopped == stations.len() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), both_stopping)
            .await
            .expect("both removed stations stop concurrently, not one after another");
        assert!(!syncing.is_finished(), "sync still waits for the blocked handoffs");

        for (station, _) in &stations {
            let inner = station.inner.lock().await;
            *inner.handoff_in_progress.lock().unwrap() = false;
        }
        for (station, _) in &stations {
            station.handoff_notify.notify_waiters();
        }
        tokio::time::timeout(Duration::from_secs(5), syncing).await.expect("sync finishes").expect("sync task");
        assert_eq!(state.radio.station_count().await, 0, "removed stations leave the registry");
        for (_, playout_path) in &stations {
            assert!(!playout_path.exists(), "removed station leaves no playout file behind");
        }
    }

    #[tokio::test]
    async fn filter_change_refreshes_tracks_at_the_boundary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let mut jazz_track = fake_track();
        jazz_track.candidate_id = "track-2".to_string();
        jazz_track.genre = "Jazz".to_string();
        jazz_track.title = "Blue".to_string();

        let sources_with_filter = |filter: &str| {
            Arc::new(tuliprox_core::model::SourcesConfig {
                inputs: vec![Arc::new(ConfigInput {
                    name: Arc::from("test-radio"),
                    input_type: shared::model::InputType::MusicRadio,
                    enabled: true,
                    radio: Some(tuliprox_core::model::RadioInputConfig {
                        stations: vec![RadioStationConfig { filter: Some(filter.to_string()), ..station_config(192) }],
                    }),
                    ..ConfigInput::default()
                })],
                ..tuliprox_core::model::SourcesConfig::default()
            })
        };
        state.app_config.sources.store(sources_with_filter("Genre = \"Rock\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![fake_track(), jazz_track.clone()]).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let instances = FakeInstances::new();
        station.inner.lock().await.builder = Some(instances.builder());

        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
        drop(listener);
        {
            let inner = station.inner.lock().await;
            let shared = inner.shared_tracks.read().unwrap();
            assert_eq!(shared.len(), 1);
            assert!(shared.contains_key("track-1"), "rock filter publishes the rock track");
        }

        state.app_config.sources.store(sources_with_filter("Genre = \"Jazz\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![fake_track(), jazz_track]).await;
        station.on_item_boundary("track-2", 0).await.unwrap();
        let inner = station.inner.lock().await;
        let shared = inner.shared_tracks.read().unwrap();
        assert_eq!(shared.len(), 1);
        assert!(shared.contains_key("track-2"), "boundary rebuild must publish the new filter tracks: {shared:?}");
    }

    #[tokio::test]
    async fn now_playing_does_not_retain_track_maps_and_stop_clears_them() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (station, _instances) = fake_station_with_instances(192, RadioFormat::Mp3).await;
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;

        let now_playing = station.now_playing(&state.radio, &state).await;
        assert!(now_playing.is_some());
        {
            let inner = station.inner.lock().await;
            assert_eq!(inner.tracks.len(), 0, "now-playing must not retain the track map");
            assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "now-playing must not publish shared tracks");
        }

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        {
            let inner = station.inner.lock().await;
            assert_eq!(inner.tracks.len(), 1, "listen publishes the track map");
        }
        station.stop().await;
        let inner = station.inner.lock().await;
        assert_eq!(inner.tracks.len(), 0, "stop clears the track map");
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "stop clears shared tracks");
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "stop clears shared candidates");
    }

    #[test]
    fn replacement_adopt_decision_keeps_a_resumed_feeder_occurrence() {
        // The feeder still plays its resumed occurrence (hook at 100)
        // while the wall clock already stands on the next item (200):
        // the replacement must start the hook occurrence, not skip it.
        assert!(!live_replacement_adopt_decision(Some(100), Some(200), false, true, true));
        // The schedule no longer contains the hook occurrence (order
        // or filter change): fall back to the wall-clock item.
        assert!(live_replacement_adopt_decision(Some(100), Some(200), false, true, false));
        // Ordinary boundary, feeder ahead of the wall clock, hook
        // still upcoming in the schedule: keep the hook.
        assert!(!live_replacement_adopt_decision(Some(200), Some(100), false, false, true));
        // Ordinary boundary the refresh already passed: adopt current.
        assert!(live_replacement_adopt_decision(Some(100), Some(100), false, false, true));
        assert!(!live_replacement_adopt_decision(Some(100), Some(100), true, false, true));
        // Without occurrence timestamps the candidate position decides.
        assert!(live_replacement_adopt_decision(None, None, false, false, false));
        assert!(!live_replacement_adopt_decision(None, None, true, false, false));
    }

    #[tokio::test]
    async fn catalog_stays_unstored_after_shutdown() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let registry = RadioRegistry::new(4);
        registry.shutdown().await;

        let generation = *registry.catalog_generation.lock().await;
        assert!(
            !registry.store_catalog_if_current(generation, Arc::new(vec![fake_track()])).await,
            "shutdown is terminal for the store fence"
        );
        let tracks = registry.catalog(&state.app_config).await;
        assert!(tracks.is_empty());
        assert!(registry.catalog.lock().await.is_none(), "no scan repopulates the cache after shutdown");
    }

    #[tokio::test]
    async fn shutdown_clears_the_cached_catalog() {
        let registry = RadioRegistry::new(4);
        registry.seed_catalog_for_test(vec![fake_track()]).await;
        assert!(registry.catalog.lock().await.is_some());
        registry.shutdown().await;
        assert!(registry.catalog.lock().await.is_none(), "shutdown releases the catalog snapshot");
    }

    #[tokio::test]
    async fn disabled_music_radio_input_is_neither_desired_nor_visible() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let mut target = test_target("subsonic-only");
        target.output =
            vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: false,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
                ..ConfigInput::default()
            })],
            sources: vec![tuliprox_core::model::ConfigSource {
                inputs: vec![Arc::from("test-radio")],
                targets: vec![Arc::new(target.clone())],
            }],
            ..Default::default()
        }));

        assert_eq!(desired_stations(&state).len(), 0, "disabled input registers no desired stations");
        let visible = visible_radio_stations(&state.app_config, &target).await;
        assert_eq!(visible.len(), 0, "disabled input exposes no visible stations");
    }

    #[tokio::test]
    async fn head_info_ignores_a_disabled_music_radio_input() {
        use crate::api::api_utils::radio_head_info_for_station;
        let state = forged_radio_state();
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: false,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let station = VisibleRadioStation {
            id: "test-radio::Jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            virtual_id: 0,
            xtream_item: None,
            m3u_item: None,
        };
        assert_eq!(radio_head_info_for_station(&state, &station).await, None);
    }

    #[tokio::test]
    async fn head_info_ignores_a_registered_station_of_a_disabled_input() {
        use crate::api::api_utils::radio_head_info_for_station;
        let state = forged_radio_state();
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline, 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: false,
                radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let visible = VisibleRadioStation {
            id: "test-radio::Jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            virtual_id: 0,
            xtream_item: None,
            m3u_item: None,
        };
        assert_eq!(
            radio_head_info_for_station(&state, &visible).await,
            None,
            "a disabled input answers HEAD like GET: 404, even while its station is still registered"
        );
    }

    #[tokio::test]
    async fn head_request_never_starts_the_radio_pipeline() {
        use crate::api::api_utils::radio_stream_response_guarded;
        use axum::response::IntoResponse;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config =
            Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&station));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

        let mut user = ProxyUserCredentials::default();
        user.username = "head-alice".to_string();
        user.max_connections = 1;
        let target = test_target("test");
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        };
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(input.clone())],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let channel = StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-radio"),
            title: Arc::from("Jazz"),
            url: Arc::from("radio://test-radio::Jazz"),
            ..StreamChannel::default()
        };
        let fingerprint = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55211".parse().unwrap());
        let response = radio_stream_response_guarded(
            &fingerprint,
            &state,
            channel,
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            None,
            None,
            None,
            None,
            true,
        )
        .await
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(response.headers().get("content-type").unwrap(), "audio/mpeg");
        assert_eq!(response.headers().get("icy-name").unwrap(), "Jazz");
        assert_eq!(pipeline.starts(), 0, "HEAD must not start the station pipeline");
        assert_eq!(state.active_users.user_connections(&user.username).await, 0, "HEAD must not take a user slot");
    }

    #[tokio::test]
    async fn exhausted_user_slot_is_refused_before_the_pipeline_starts() {
        use crate::api::api_utils::{create_session_fingerprint, radio_stream_response_guarded};
        use axum::response::IntoResponse;

        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config =
            Config { storage_dir: storage, backup_dir: Some(backup), user_access_control: true, ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let jazz_pipeline = FakePipeline::new();
        let (jazz, _supervisor) = fake_station(jazz_pipeline.clone(), 192).await;
        state.radio.stations.lock().await.insert("test-radio::Jazz".to_string(), Arc::clone(&jazz));

        let blues_instances = FakeInstances::new();
        let mut blues_config = station_config(192);
        blues_config.name = Arc::from("Blues");
        let blues = Arc::new(RadioStation::new("test-radio::Blues".to_string(), blues_config));
        blues.inner.lock().await.builder = Some(blues_instances.builder());
        state.radio.stations.lock().await.insert("test-radio::Blues".to_string(), Arc::clone(&blues));
        *state.radio.catalog.lock().await = Some((tokio::time::Instant::now(), Arc::new(vec![fake_track()])));

        let mut user = ProxyUserCredentials::default();
        user.username = "race-alice".to_string();
        user.max_connections = 1;
        let target = test_target("test");
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: shared::model::InputType::MusicRadio,
            enabled: true,
            radio: Some(tuliprox_core::model::RadioInputConfig { stations: vec![station_config(192)] }),
            ..ConfigInput::default()
        };
        let channel = |title: &str, url: &str| StreamChannel {
            target_id: 1,
            virtual_id: 42,
            provider_id: 0,
            input_name: Arc::from("test-radio"),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: Arc::from("test-radio"),
            title: Arc::from(title),
            url: Arc::from(url),
            ..StreamChannel::default()
        };

        let first_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55221".parse().unwrap());
        let first_token = create_session_fingerprint(&first_fp, &user.username, 42, false);
        let first = radio_stream_response_guarded(
            &first_fp,
            &state,
            channel("Jazz", "radio://test-radio::Jazz"),
            "test-radio::Jazz",
            &axum::http::HeaderMap::default(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(first_token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(first.status(), axum::http::StatusCode::OK);
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        let second_fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:55222".parse().unwrap());
        let second_token = create_session_fingerprint(&second_fp, &user.username, 43, false);
        let mut blues_channel = channel("Blues", "radio://test-radio::Blues");
        blues_channel.virtual_id = 43;
        let _second = radio_stream_response_guarded(
            &second_fp,
            &state,
            blues_channel,
            "test-radio::Blues",
            &axum::http::HeaderMap::default(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some(second_token.as_str()),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(blues_instances.count(), 0, "the refused listener must not build or start the Blues pipeline");
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    }

    fn gated_builder(
        instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>>,
        stop_gate: Arc<tokio::sync::Notify>,
    ) -> RuntimeBuilder {
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
            let index = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
            let runtime = Arc::new(GatedRuntime {
                events: Arc::new(std::sync::Mutex::new(Vec::new())),
                fanout,
                running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                stop_gate: if index == 0 { Some(Arc::clone(&stop_gate)) } else { None },
                subscribe_gate: None,
                start_event: None,
                subscribe_event: None,
            });
            instances.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&runtime));
            runtime as Arc<dyn StationRuntime>
        })
    }

    #[tokio::test]
    async fn listener_release_during_handoff_unsubscribes_the_fresh_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let stop_gate = Arc::new(tokio::sync::Notify::new());
        let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        station.inner.lock().await.builder = Some(gated_builder(Arc::clone(&instances), Arc::clone(&stop_gate)));

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.lock().unwrap()[0].subscribers.load(Ordering::SeqCst), 1);
        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;

        let boundary_station = Arc::clone(&station);
        let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
        for _ in 0..200 {
            if instances.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");
        assert_eq!(
            instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
            1,
            "the fresh runtime inherits the connected listener"
        );

        drop(listener);
        for _ in 0..200 {
            if instances.lock().unwrap()[0].subscribers.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop_gate.notify_one();
        boundary.await.unwrap().unwrap();

        assert_eq!(
            instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
            0,
            "a listener leaving during the handoff must leave the fresh runtime too"
        );
    }

    #[tokio::test]
    async fn handoff_predecessors_pruned_after_last_joined_listener_leaves() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let builder: RuntimeBuilder = {
            let instances = Arc::clone(&instances);
            Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
                let _ = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
                let runtime = Arc::new(GatedRuntime {
                    events: Arc::new(std::sync::Mutex::new(Vec::new())),
                    fanout,
                    running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    stop_gate: None,
                    subscribe_gate: None,
                    start_event: None,
                    subscribe_event: None,
                });
                instances.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&runtime));
                runtime as Arc<dyn StationRuntime>
            })
        };
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        station.inner.lock().await.builder = Some(builder);

        let first = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.lock().unwrap()[0].subscribers.load(Ordering::SeqCst), 1);
        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
        station.on_item_boundary("track-1", 0).await.unwrap();
        assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");
        assert_eq!(
            instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
            1,
            "the fresh runtime inherits the connected listener"
        );
        assert_eq!(
            station.inner.lock().await.runtime_predecessors.len(),
            1,
            "the retired runtime stays reachable while its listener lives"
        );

        drop(first);
        for _ in 0..200 {
            if station.inner.lock().await.runtime_predecessors.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            station.inner.lock().await.runtime_predecessors.len(),
            0,
            "predecessors no joined listener references are pruned on release"
        );
        assert_eq!(
            instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
            0,
            "the seeded subscription leaves with its listener"
        );

        // A second handoff keeps only the runtime the live listener joined.
        let second = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let joined_runtime = station.current_runtime().await.expect("current runtime");
        station.apply_config(station_config_on_demand(192, RadioFormat::Mp3)).await;
        station.on_item_boundary("track-1", 0).await.unwrap();
        let predecessors = station.inner.lock().await.runtime_predecessors.clone();
        assert_eq!(predecessors.len(), 1, "only the joined runtime stays in the chain");
        assert!(
            Arc::ptr_eq(&predecessors[0], &joined_runtime),
            "the retained predecessor is the runtime the live listener joined"
        );
        drop(second);
        for _ in 0..200 {
            if station.inner.lock().await.runtime_predecessors.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            station.inner.lock().await.runtime_predecessors.len(),
            0,
            "repeated handoffs do not grow the predecessor chain"
        );
    }

    #[tokio::test]
    async fn mid_handoff_reload_installs_fresh_and_keeps_the_pending_rebuild() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let stop_gate = Arc::new(tokio::sync::Notify::new());
        let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        station.inner.lock().await.builder = Some(gated_builder(Arc::clone(&instances), Arc::clone(&stop_gate)));

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
        let boundary_station = Arc::clone(&station);
        let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
        for _ in 0..200 {
            if instances.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");

        station.apply_config(station_config_on_demand(384, RadioFormat::Mp3)).await;
        stop_gate.notify_one();
        boundary.await.unwrap().unwrap();

        let fresh_dyn: Arc<dyn StationRuntime> = instances.lock().unwrap()[1].clone();
        let current = station.current_runtime().await.expect("a runtime stays installed");
        assert!(
            Arc::ptr_eq(&current, &fresh_dyn),
            "a mid-handoff reload must not strand listeners on the stopped old runtime"
        );
        assert!(
            instances.lock().unwrap()[1].running.load(Ordering::SeqCst),
            "the installed fresh runtime keeps playing for connected listeners"
        );
        assert!(
            station.inner.lock().await.pending_rebuild,
            "the newer config still waits for the next boundary rebuild"
        );
        assert!(!instances.lock().unwrap()[0].fanout.is_closed(), "the shared fan-out stays open");
        drop(listener);
    }

    #[tokio::test]
    async fn station_stop_waits_for_the_in_flight_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let stop_gate = Arc::new(tokio::sync::Notify::new());
        let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        station.inner.lock().await.builder = Some(gated_builder(Arc::clone(&instances), Arc::clone(&stop_gate)));

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
        let boundary_station = Arc::clone(&station);
        let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
        for _ in 0..200 {
            if instances.lock().unwrap().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");

        let stopping_station = Arc::clone(&station);
        let stopping = tokio::spawn(async move { stopping_station.stop().await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !instances.lock().unwrap()[0].fanout.is_closed(),
            "stop must not close the fan-out while the handoff still owns the runtimes"
        );
        assert!(!stopping.is_finished(), "stop waits for the handoff to finish");

        let stop_gate_releaser = Arc::clone(&stop_gate);
        let releaser = tokio::spawn(async move {
            loop {
                stop_gate_releaser.notify_one();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        assert!(
            matches!(boundary.await.unwrap(), Err(SupervisorError::Stopped)),
            "the handoff reports the stop that landed during it"
        );
        stopping.await.unwrap();
        releaser.abort();
        assert!(
            instances.lock().unwrap()[1].stopped.load(Ordering::SeqCst),
            "the fresh runtime is stopped before stop returns"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn boundary_with_an_empty_filtered_collection_ends_listeners_without_playing_old_tracks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);

        let sources_with_filter = |filter: &str| {
            Arc::new(tuliprox_core::model::SourcesConfig {
                inputs: vec![Arc::new(ConfigInput {
                    name: Arc::from("test-radio"),
                    input_type: shared::model::InputType::MusicRadio,
                    enabled: true,
                    radio: Some(tuliprox_core::model::RadioInputConfig {
                        stations: vec![RadioStationConfig { filter: Some(filter.to_string()), ..station_config(192) }],
                    }),
                    ..ConfigInput::default()
                })],
                ..tuliprox_core::model::SourcesConfig::default()
            })
        };
        state.app_config.sources.store(sources_with_filter("Genre = \"Rock\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let instances = FakeInstances::new();
        station.inner.lock().await.builder = Some(instances.builder());
        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
        assert_eq!(instances.pipeline(0).starts(), 1);

        state.app_config.sources.store(sources_with_filter("Genre = \"Nope\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;
        station.on_item_boundary("track-1", 0).await.unwrap();

        {
            let inner = station.inner.lock().await;
            assert_eq!(inner.tracks.len(), 0, "the empty filter clears the track map");
            assert_eq!(
                inner.shared_tracks.read().unwrap().len(),
                0,
                "the empty filter publishes no tracks to the pipeline"
            );
            assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "the empty filter clears the candidates");
        }
        assert_eq!(instances.count(), 1, "no fresh runtime is built for an empty collection");
        assert_eq!(instances.pipeline(0).starts(), 1, "the old pipeline never restarts on old-filter tracks");
        assert!(instances.pipeline(0).fanout().is_closed(), "connected listeners end at the boundary");
        drop(listener);

        let refused = state.radio.listen(&state, "test-radio::Jazz").await;
        assert!(
            matches!(refused, Err(RadioListenError::EmptyCollection)),
            "a later listen reports the empty collection"
        );
    }

    /// Test runtime that records the exact boundary starts it
    /// receives, so a test can assert which track a rebuild plays.
    /// One-shot gate on `subscribe_at`: the first caller announces
    /// itself and waits until the test opens the gate.
    #[derive(Default)]
    struct RunningGate {
        armed: std::sync::atomic::AtomicBool,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl RunningGate {
        fn arm(&self) { self.armed.store(true, Ordering::SeqCst); }
        fn open(&self) { self.release.notify_waiters(); }
        async fn entered(&self) {
            tokio::time::timeout(Duration::from_secs(10), self.entered.notified())
                .await
                .expect("gated subscribe_at must be entered");
        }
        async fn wait_if_armed(&self) {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_waiters();
                self.release.notified().await;
            }
        }
    }

    type RecordedPositions = Arc<std::sync::Mutex<Vec<(String, u64, Option<u64>)>>>;
    type RecordedPosition = Arc<std::sync::Mutex<Option<(String, u64, Option<u64>)>>>;

    struct RecordingRuntime {
        fanout: RingFanout<Vec<u8>>,
        starting: bool,
        running: std::sync::atomic::AtomicBool,
        subscribers: std::sync::atomic::AtomicUsize,
        boundary_starts: Arc<std::sync::Mutex<Vec<(String, u64)>>>,
        subscribes: Arc<std::sync::atomic::AtomicUsize>,
        subscribed: RecordedPositions,
        seeded: RecordedPositions,
        live_position: RecordedPosition,
        paused: RecordedPosition,
        running_gate: Arc<RunningGate>,
    }

    impl RecordingRuntime {
        fn new(fanout: RingFanout<Vec<u8>>, starting: bool) -> Arc<Self> {
            Self::with_gate(fanout, starting, Arc::new(RunningGate::default()))
        }

        fn with_gate(fanout: RingFanout<Vec<u8>>, starting: bool, running_gate: Arc<RunningGate>) -> Arc<Self> {
            Arc::new(Self {
                fanout,
                starting,
                running: std::sync::atomic::AtomicBool::new(false),
                subscribers: std::sync::atomic::AtomicUsize::new(0),
                boundary_starts: Arc::new(std::sync::Mutex::new(Vec::new())),
                subscribes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                subscribed: Arc::new(std::sync::Mutex::new(Vec::new())),
                seeded: Arc::new(std::sync::Mutex::new(Vec::new())),
                live_position: Arc::new(std::sync::Mutex::new(None)),
                paused: Arc::new(std::sync::Mutex::new(None)),
                running_gate,
            })
        }
    }

    impl StationRuntime for RecordingRuntime {
        fn subscribe<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.subscribes.fetch_add(1, Ordering::SeqCst);
                self.subscribers.fetch_add(1, Ordering::SeqCst);
                self.running.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
        fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                self.subscribers.fetch_sub(1, Ordering::SeqCst);
            })
        }
        fn subscribe_at<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
            start_utc_ms: Option<u64>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.running_gate.wait_if_armed().await;
                self.subscribed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((
                    candidate_id.to_string(),
                    offset_ms,
                    start_utc_ms,
                ));
                *self.live_position.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((candidate_id.to_string(), offset_ms, start_utc_ms));
                self.subscribes.fetch_add(1, Ordering::SeqCst);
                self.subscribers.fetch_add(1, Ordering::SeqCst);
                self.running.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
        fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(std::future::ready(self.running.load(Ordering::SeqCst)))
        }
        fn current_position(&self) -> StationPositionFuture<'_> {
            Box::pin(std::future::ready(
                self.live_position.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            ))
        }
        fn paused_position(&self) -> StationPositionFuture<'_> {
            Box::pin(std::future::ready(self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()))
        }
        fn seed_paused_position<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
            start_utc_ms: Option<u64>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
            Box::pin(async move {
                let position = (candidate_id.to_string(), offset_ms, start_utc_ms);
                self.seeded.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(position.clone());
                *self.paused.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(position);
            })
        }
        fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(std::future::ready(self.starting))
        }
        fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
            Box::pin(std::future::ready(self.subscribers.load(Ordering::SeqCst)))
        }
        fn seed_subscribers(
            &self,
            count: usize,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin({
                self.subscribers.store(count, Ordering::SeqCst);
                std::future::ready(())
            })
        }
        fn start_boundary<'a>(
            &'a self,
            candidate_id: &'a str,
            offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.boundary_starts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((candidate_id.to_string(), offset_ms));
                self.running.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
        fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin({
                self.running.store(false, Ordering::SeqCst);
                std::future::ready(())
            })
        }
        fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin({
                self.running.store(false, Ordering::SeqCst);
                std::future::ready(())
            })
        }
        fn on_item_boundary<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(std::future::ready(Ok(())))
        }
        fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }
        fn codec(&self) -> CodecKind { CodecKind::Mp3 }
    }

    struct RecordedBuild {
        config: RadioStationConfig,
        snapshot_ids: Option<Vec<String>>,
        boundary_starts: Arc<std::sync::Mutex<Vec<(String, u64)>>>,
        subscribed: RecordedPositions,
        live_position: RecordedPosition,
        fanout: RingFanout<Vec<u8>>,
    }

    fn recording_builder(builds: Arc<std::sync::Mutex<Vec<RecordedBuild>>>) -> RuntimeBuilder {
        recording_builder_with_gate(builds, Arc::new(RunningGate::default()))
    }

    fn recording_builder_with_gate(
        builds: Arc<std::sync::Mutex<Vec<RecordedBuild>>>,
        gate: Arc<RunningGate>,
    ) -> RuntimeBuilder {
        Arc::new(move |cfg, _tracks, playout, _limiter, shared_fanout| {
            let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
            let runtime = RecordingRuntime::with_gate(fanout.clone(), false, Arc::clone(&gate));
            builds.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(RecordedBuild {
                config: cfg.clone(),
                snapshot_ids: playout.map(|p| p.items().iter().map(|item| item.candidate_id.clone()).collect()),
                boundary_starts: Arc::clone(&runtime.boundary_starts),
                subscribed: Arc::clone(&runtime.subscribed),
                live_position: Arc::clone(&runtime.live_position),
                fanout,
            });
            runtime
        })
    }

    fn jazz_and_rock_tracks(rock_duration_ms: u64) -> (RadioTrack, RadioTrack) {
        let mut jazz = fake_track();
        jazz.candidate_id = "track-2".to_string();
        jazz.genre = "Jazz".to_string();
        jazz.title = "Blue".to_string();
        let mut rock = fake_track();
        rock.duration_ms = rock_duration_ms;
        (jazz, rock)
    }

    fn sources_with_station_filter(filter: &str) -> Arc<tuliprox_core::model::SourcesConfig> {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("test-radio"),
                input_type: shared::model::InputType::MusicRadio,
                enabled: true,
                radio: Some(tuliprox_core::model::RadioInputConfig {
                    stations: vec![RadioStationConfig { filter: Some(filter.to_string()), ..station_config(192) }],
                }),
                ..ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    }

    async fn jazz_station_listening(
        rock_duration_ms: u64,
    ) -> (tempfile::TempDir, Arc<AppState>, Arc<RadioStation>, Arc<std::sync::Mutex<Vec<RecordedBuild>>>, RadioListener)
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (jazz, rock) = jazz_and_rock_tracks(rock_duration_ms);
        state.app_config.sources.store(sources_with_station_filter("Genre = \"Jazz\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![rock, jazz]).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        station.inner.lock().await.builder = Some(recording_builder(Arc::clone(&builds)));
        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();
        (temp, state, station, builds, listener)
    }

    #[tokio::test]
    async fn boundary_rebuild_starts_fresh_on_a_current_collection_track() {
        let (_temp, _state, station, builds, listener) = jazz_station_listening(3_600_000).await;
        station
            .apply_config(RadioStationConfig { filter: Some("Genre = \"Rock\"".to_string()), ..station_config(192) })
            .await;
        station.on_item_boundary("track-2", 0).await.unwrap();

        let starts = builds.lock().unwrap()[1].boundary_starts.lock().unwrap().clone();
        assert_eq!(starts, vec![("track-1".to_string(), 0)], "fresh runtime plays the new filter current track");
        let inner = station.inner.lock().await;
        let mut shared_ids: Vec<String> = inner.shared_tracks.read().unwrap().keys().cloned().collect();
        shared_ids.sort();
        assert_eq!(shared_ids, vec!["track-1".to_string()]);
        drop(listener);
    }

    #[tokio::test]
    async fn boundary_with_only_zero_duration_tracks_ends_without_a_fresh_runtime() {
        let (_temp, _state, station, builds, listener) = jazz_station_listening(0).await;
        station
            .apply_config(RadioStationConfig { filter: Some("Genre = \"Rock\"".to_string()), ..station_config(192) })
            .await;
        station.on_item_boundary("track-2", 0).await.unwrap();

        assert_eq!(builds.lock().unwrap().len(), 1, "no fresh runtime starts on an unplayable collection");
        assert!(station.current_runtime().await.is_none(), "the old runtime is retired");
        assert!(builds.lock().unwrap()[0].fanout.is_closed(), "connected listeners end");
        {
            let inner = station.inner.lock().await;
            assert_eq!(
                inner.shared_tracks.read().unwrap().len(),
                0,
                "an unplayable refresh must not leave published tracks behind"
            );
            assert_eq!(
                inner.shared_candidates.read().unwrap().len(),
                0,
                "an unplayable refresh must not leave published candidates behind"
            );
        }
        drop(listener);
    }

    #[tokio::test]
    async fn listen_with_only_zero_duration_tracks_leaves_no_shared_maps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, _supervisor) = fake_station(FakePipeline::new(), 192).await;
        {
            let mut inner = station.inner.lock().await;
            inner.runtime = None;
        }
        let mut silent = fake_track();
        silent.duration_ms = 0;
        let refused = station.listen_on_tracks(vec![silent], TranscodeLimiter::new(4), &storage).await;
        assert!(
            matches!(&refused, Err(RadioListenError::Unavailable(message)) if message.contains("no probed duration")),
            "zero-duration tracks name the missing duration"
        );
        let inner = station.inner.lock().await;
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "refused listen leaves no published tracks");
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "refused listen leaves no candidates");
    }

    #[tokio::test]
    async fn boundary_rebuild_starts_at_the_playout_current_not_a_stale_hook_track() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (jazz, _rock) = jazz_and_rock_tracks(3_600_000);
        let mut jazz_two = jazz.clone();
        jazz_two.candidate_id = "track-3".to_string();
        jazz_two.title = "Other".to_string();
        state.app_config.sources.store(sources_with_station_filter("Genre = \"Jazz\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![jazz, jazz_two]).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        station.inner.lock().await.builder = Some(recording_builder(Arc::clone(&builds)));
        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();

        let current_id = {
            let inner = station.inner.lock().await;
            let playout = inner.playout.as_ref().expect("playout after listen");
            let guard = playout.lock().unwrap();
            guard.item_at(now_ms()).expect("current item").0.candidate_id.clone()
        };
        let stale_id = if current_id == "track-2" { "track-3" } else { "track-2" };
        station
            .apply_config(RadioStationConfig {
                filter: Some("Genre = \"Jazz\"".to_string()),
                bitrate_kbps: 320,
                ..station_config(192)
            })
            .await;
        station.on_item_boundary(stale_id, 777_000).await.unwrap();

        let starts = builds.lock().unwrap()[1].boundary_starts.lock().unwrap().clone();
        assert_eq!(starts.len(), 1, "fresh runtime starts once at the boundary");
        assert_eq!(starts[0].0, current_id, "fresh runtime starts at the playout current track");
        assert_ne!(starts[0].1, 777_000, "fresh runtime must not replay the stale hook offset");
        drop(listener);
    }

    #[tokio::test]
    async fn second_reload_during_boundary_refresh_builds_fresh_under_the_latest_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let config = Config { storage_dir: storage, backup_dir: Some(backup), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (jazz, rock) = jazz_and_rock_tracks(3_600_000);
        state.app_config.sources.store(sources_with_station_filter("Genre = \"Rock\""));
        state.radio.sync(&state).await;
        state.radio.bind_app_state(&state).await;
        state.radio.seed_catalog_for_test(vec![rock, jazz]).await;
        let station = state.radio.station("test-radio::Jazz").await.unwrap();
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        station.inner.lock().await.builder = Some(recording_builder(Arc::clone(&builds)));
        let listener = state.radio.listen(&state, "test-radio::Jazz").await.unwrap();

        station
            .apply_config(RadioStationConfig {
                filter: Some("Genre = \"Rock\"".to_string()),
                bitrate_kbps: 320,
                ..station_config(192)
            })
            .await;
        // Hold the catalog lock so the boundary refresh blocks
        // mid-fetch while the second reload lands.
        let catalog_guard = state.radio.catalog.lock().await;
        let boundary_station = Arc::clone(&station);
        let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        station
            .apply_config(RadioStationConfig {
                filter: Some("Genre = \"Jazz\"".to_string()),
                order: RadioOrder::Sequential,
                bitrate_kbps: 384,
                ..station_config(192)
            })
            .await;
        drop(catalog_guard);
        boundary.await.unwrap().unwrap();

        {
            let builds = builds.lock().unwrap();
            assert_eq!(builds.len(), 2, "one fresh runtime for the boundary");
            assert_eq!(builds[1].config.bitrate_kbps, 384);
            assert_eq!(builds[1].config.order, RadioOrder::Sequential);
            let snapshot_ids = builds[1].snapshot_ids.as_ref().expect("fresh runtime carries the rebuilt playout");
            assert!(!snapshot_ids.is_empty(), "rebuilt playout schedules tracks");
            assert!(
                snapshot_ids.iter().all(|id| id == "track-2"),
                "rebuilt playout only schedules the latest filter: {snapshot_ids:?}"
            );
            let starts = builds[1].boundary_starts.lock().unwrap().clone();
            assert_eq!(starts, vec![("track-2".to_string(), 0)]);
        }
        let inner = station.inner.lock().await;
        let mut shared_ids: Vec<String> = inner.shared_tracks.read().unwrap().keys().cloned().collect();
        shared_ids.sort();
        assert_eq!(shared_ids, vec!["track-2".to_string()], "shared tracks follow the latest filter");
        drop(listener);
    }

    #[tokio::test]
    async fn listener_joins_the_running_pipeline_while_a_rebuild_is_pending() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        let first = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        station.apply_config(station_config(320)).await;

        let joined_empty = station.listen_on_tracks(Vec::new(), TranscodeLimiter::new(4), &storage).await.unwrap();
        let mut other = fake_track();
        other.candidate_id = "track-9".to_string();
        let joined_other = station.listen_on_tracks(vec![other], TranscodeLimiter::new(4), &storage).await.unwrap();

        assert_eq!(pipeline.starts(), 1, "pending rebuild does not restart the running pipeline");
        {
            let inner = station.inner.lock().await;
            assert!(inner.pending_rebuild, "rebuild still waits for the next boundary");
            let shared = inner.shared_tracks.read().unwrap();
            assert_eq!(shared.len(), 1, "pending filter must not overwrite shared tracks mid-item");
            assert!(shared.contains_key("track-1"), "running pipeline keeps its track map: {shared:?}");
        }
        drop(joined_empty);
        drop(joined_other);
        drop(first);
    }

    #[tokio::test]
    async fn order_only_reload_lets_new_listeners_join_the_running_pipeline() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline.clone(), 192).await;
        let first = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        station.apply_config(RadioStationConfig { order: RadioOrder::Sequential, ..station_config(192) }).await;

        let joined = station.listen_on_tracks(Vec::new(), TranscodeLimiter::new(4), &storage).await.unwrap();

        assert_eq!(pipeline.starts(), 1, "order-only reload does not restart the running pipeline");
        drop(joined);
        drop(first);
    }

    #[tokio::test]
    async fn listener_guard_drop_outside_a_runtime_still_unsubscribes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        let runtime = RecordingRuntime::new(RingFanout::new(16), false);
        let probe = Arc::clone(&runtime);
        let runtime_dyn: Arc<dyn StationRuntime> = runtime;
        station.inner.lock().await.runtime = Some(runtime_dyn);

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(probe.subscribers.load(Ordering::SeqCst), 1, "listen subscribes once");
        let guard = listener.guard;
        std::thread::spawn(move || drop(guard)).join().expect("drop thread joins");

        for _ in 0..200 {
            if probe.subscribers.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(probe.subscribers.load(Ordering::SeqCst), 0, "guard dropped off-runtime still unsubscribes");
    }

    #[tokio::test]
    async fn a_starting_runtime_is_not_rejected_as_saturated() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        let runtime = RecordingRuntime::new(RingFanout::new(16), true);
        let subscribes = Arc::clone(&runtime.subscribes);
        let runtime_dyn: Arc<dyn StationRuntime> = runtime;
        station.inner.lock().await.runtime = Some(runtime_dyn);

        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(0), &storage).await.unwrap();
        assert_eq!(subscribes.load(Ordering::SeqCst), 1, "joining the starting pipeline subscribes once");
        drop(listener);
    }

    #[test]
    fn listener_guard_drop_outside_a_runtime_does_not_panic() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
        let recording = RecordingRuntime::new(RingFanout::new(16), false);
        recording.subscribers.store(1, Ordering::SeqCst);
        let runtime_dyn: Arc<dyn StationRuntime> = recording.clone();
        let guard =
            ListenerGuard { station: Arc::downgrade(&station), runtime: runtime_dyn, handle: runtime.handle().clone() };
        let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(guard)));
        assert!(dropped.is_ok(), "guard drop outside a Tokio runtime must not panic");
        runtime.block_on(async {
            for _ in 0..200 {
                if recording.subscribers.load(Ordering::SeqCst) == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        assert_eq!(recording.subscribers.load(Ordering::SeqCst), 0, "off-runtime drop still unsubscribes");

        let late_recording = RecordingRuntime::new(RingFanout::new(16), false);
        late_recording.subscribers.store(1, Ordering::SeqCst);
        let late_runtime: Arc<dyn StationRuntime> = late_recording.clone();
        let late_handle = runtime.handle().clone();
        let late_guard =
            ListenerGuard { station: Arc::downgrade(&station), runtime: late_runtime, handle: late_handle };
        drop(runtime);
        let dropped_late = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(late_guard)));
        assert!(dropped_late.is_ok(), "guard drop after runtime shutdown must not panic");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_stop_releases_the_shared_track_maps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
        drop(listener);
        for _ in 0..60 {
            tokio::time::advance(Duration::from_secs(1)).await;
            if instances.supervisor(0).subscriber_count().await == 0
                && station.inner.lock().await.shared_tracks.read().unwrap().is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        let inner = station.inner.lock().await;
        assert_eq!(
            inner.shared_tracks.read().unwrap().len(),
            0,
            "idle stop releases shared tracks for the process lifetime"
        );
        assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "idle stop releases shared candidates");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_release_keeps_the_runtime_until_the_encoder_has_stopped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        instances.pipeline(0).stop_delay_ms.store(5_000, Ordering::SeqCst);
        drop(listener);
        for _ in 0..120 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if station.inner.lock().await.runtime.is_none() {
                break;
            }
        }
        assert!(station.inner.lock().await.runtime.is_none(), "the idle release drops the runtime");
        assert_eq!(instances.pipeline(0).stops(), 1, "the runtime goes only after its encoder stopped");
    }

    fn second_fake_track() -> RadioTrack {
        let mut track = fake_track();
        track.candidate_id = "track-2".to_string();
        track.title = "Money".to_string();
        track
    }

    #[tokio::test(start_paused = true)]
    async fn idle_stop_drops_playout_and_runtime_and_next_listen_reloads_the_same_item() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
        let listener = station
            .listen_on_tracks(vec![fake_track(), second_fake_track()], TranscodeLimiter::new(4), &storage)
            .await
            .unwrap();
        let before = {
            let inner = station.inner.lock().await;
            let playout = inner.playout.as_ref().expect("playout installed");
            let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.item_at(now_ms()).expect("current item").0.candidate_id.clone()
        };
        drop(listener);
        for _ in 0..120 {
            tokio::time::advance(Duration::from_secs(1)).await;
            {
                let inner = station.inner.lock().await;
                if inner.runtime.is_none() && inner.playout.is_none() {
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
        {
            let inner = station.inner.lock().await;
            assert!(inner.runtime.is_none(), "idle stop drops the runtime handle");
            assert!(inner.playout.is_none(), "idle stop drops the playout object");
            assert_eq!(inner.shared_tracks.read().unwrap().len(), 0, "idle stop releases shared tracks");
            assert_eq!(inner.shared_candidates.read().unwrap().len(), 0, "idle stop releases shared candidates");
        }
        assert_eq!(instances.count(), 1);
        let listener = station
            .listen_on_tracks(vec![fake_track(), second_fake_track()], TranscodeLimiter::new(4), &storage)
            .await
            .unwrap();
        assert_eq!(instances.count(), 2, "the next listen builds a fresh runtime after the idle drop");
        let after = {
            let inner = station.inner.lock().await;
            let playout = inner.playout.as_ref().expect("playout reloaded");
            let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.item_at(now_ms()).expect("current item").0.candidate_id.clone()
        };
        assert_eq!(after, before, "the reloaded persisted playout resolves the same current item");
        drop(listener);
    }

    #[tokio::test(start_paused = true)]
    async fn keep_running_station_keeps_playout_and_runtime_after_last_listener() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let pipeline = FakePipeline::new();
        let (station, _supervisor) = fake_station(pipeline, 192).await;
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        let runtime_before = station.inner.lock().await.runtime.clone().expect("runtime installed");
        drop(listener);
        for _ in 0..90 {
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        flush_tasks().await;
        let inner = station.inner.lock().await;
        assert!(inner.playout.is_some(), "KeepRunning keeps its playout object");
        assert!(
            inner.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &runtime_before)),
            "KeepRunning keeps its runtime handle"
        );
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "KeepRunning keeps the published track map");
    }

    #[tokio::test(start_paused = true)]
    async fn pause_on_idle_resumes_the_paused_occurrence_after_the_idle_drop() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let instances = FakeInstances::new();
        let station = RadioStation::new(
            "test-radio::Jazz".to_string(),
            RadioStationConfig { idle: RadioIdle::PauseOnIdle, ..station_config_on_demand(192, RadioFormat::Mp3) },
        );
        station.inner.lock().await.builder = Some(instances.builder());
        let station = Arc::new(station);
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        drop(listener);
        let mut paused = None;
        for _ in 0..120 {
            tokio::time::advance(Duration::from_secs(1)).await;
            paused = instances.supervisor(0).paused_position().await;
            if paused.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        let paused = paused.expect("paused cursor recorded at the idle stop");
        for _ in 0..120 {
            tokio::time::advance(Duration::from_secs(1)).await;
            if station.inner.lock().await.runtime.is_none() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(station.inner.lock().await.runtime.is_none(), "idle stop drops the runtime handle");
        let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.count(), 2, "the next listen builds a fresh runtime after the idle drop");
        assert_eq!(
            instances.pipeline(1).last_start(),
            Some(paused),
            "the fresh runtime starts at the paused occurrence carried across the drop"
        );
        drop(listener);
    }

    /// Test runtime with atomic idle state and a one-shot gate on
    /// the first `is_starting` read. The gate holds the idle
    /// release inside its pre-check while the test lands the
    /// subscribe its later reads must observe.
    struct IdleGateRuntime {
        subscribers: std::sync::atomic::AtomicUsize,
        running: std::sync::atomic::AtomicBool,
        gate_armed: std::sync::atomic::AtomicBool,
        gate_entered: std::sync::atomic::AtomicBool,
        gate_open: std::sync::atomic::AtomicBool,
        subscribe_held: std::sync::atomic::AtomicBool,
        subscribe_entered: std::sync::atomic::AtomicBool,
        fanout: RingFanout<Vec<u8>>,
    }

    impl IdleGateRuntime {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                subscribers: std::sync::atomic::AtomicUsize::new(0),
                running: std::sync::atomic::AtomicBool::new(false),
                gate_armed: std::sync::atomic::AtomicBool::new(true),
                gate_entered: std::sync::atomic::AtomicBool::new(false),
                gate_open: std::sync::atomic::AtomicBool::new(false),
                subscribe_held: std::sync::atomic::AtomicBool::new(false),
                subscribe_entered: std::sync::atomic::AtomicBool::new(false),
                fanout: RingFanout::new(16),
            })
        }
    }

    impl StationRuntime for IdleGateRuntime {
        fn subscribe<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.subscribe_entered.store(true, Ordering::SeqCst);
                // A sleep lets the paused test clock advance; a yield loop would hold it.
                while self.subscribe_held.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                self.subscribers.fetch_add(1, Ordering::SeqCst);
                self.running.store(true, Ordering::SeqCst);
                Ok(())
            })
        }

        fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                let _ = self
                    .subscribers
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| Some(count.saturating_sub(1)));
            })
        }

        fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(std::future::ready(self.running.load(Ordering::SeqCst)))
        }

        fn is_starting(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
            Box::pin(async move {
                if self.gate_armed.swap(false, Ordering::SeqCst) {
                    self.gate_entered.store(true, Ordering::SeqCst);
                    while !self.gate_open.load(Ordering::SeqCst) {
                        tokio::task::yield_now().await;
                    }
                }
                false
            })
        }

        fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
            Box::pin(std::future::ready(self.subscribers.load(Ordering::SeqCst)))
        }

        fn seed_subscribers(
            &self,
            count: usize,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move { self.subscribers.store(count, Ordering::SeqCst) })
        }

        fn start_boundary<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(async move {
                self.running.store(true, Ordering::SeqCst);
                Ok(())
            })
        }

        fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move { self.running.store(false, Ordering::SeqCst) })
        }

        fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move { self.running.store(false, Ordering::SeqCst) })
        }

        fn on_item_boundary<'a>(
            &'a self,
            _candidate_id: &'a str,
            _offset_ms: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }

        fn codec(&self) -> CodecKind { CodecKind::Mp3 }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_release_keeps_runtime_and_playout_when_a_listener_subscribes_after_the_pre_check() {
        let gate_runtime = IdleGateRuntime::new();
        let runtime_dyn: Arc<dyn StationRuntime> = gate_runtime.clone();
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        let candidates = vec![PlayoutCandidate::new("track-1".to_string(), 3_600_000, "Time".to_string())];
        let shared_playout: SharedPlayout = Arc::new(std::sync::Mutex::new(Playout::build(
            &StaticResolver::new(candidates),
            tuliprox_channels::AnyEnumerator::chronological(),
            now_ms(),
        )));
        let publish_generation = {
            let mut inner = station.inner.lock().await;
            inner.runtime = Some(runtime_dyn.clone());
            inner.playout = Some(shared_playout.clone());
            inner.shared_tracks.write().unwrap_or_else(std::sync::PoisonError::into_inner).insert(
                "track-1".to_string(),
                TrackInfo::new(PathBuf::from("/music/song.mp3"), "Time".to_string(), 3_600_000),
            );
            inner.publish_generation
        };
        let release = {
            let station_ref = Arc::downgrade(&station);
            let runtime = runtime_dyn.clone();
            tokio::spawn(async move {
                RadioStation::release_shared_maps_after_idle(station_ref, runtime, publish_generation).await;
            })
        };
        for _ in 0..120 {
            if gate_runtime.gate_entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        assert!(gate_runtime.gate_entered.load(Ordering::SeqCst), "the release pre-check reaches the gated read");
        // The listener completes its subscribe between the
        // pre-check reads and the station lock.
        gate_runtime.subscribers.store(1, Ordering::SeqCst);
        gate_runtime.running.store(true, Ordering::SeqCst);
        gate_runtime.gate_open.store(true, Ordering::SeqCst);
        for _ in 0..120 {
            if release.is_finished() {
                break;
            }
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
        }
        assert!(release.is_finished(), "the release loop ends after its retries");
        let inner = station.inner.lock().await;
        assert!(
            inner.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &runtime_dyn)),
            "the subscribed runtime stays installed"
        );
        assert!(
            inner.playout.as_ref().is_some_and(|playout| Arc::ptr_eq(playout, &shared_playout)),
            "the playout stays installed"
        );
        assert_eq!(inner.shared_tracks.read().unwrap().len(), 1, "the published tracks stay");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_release_keeps_the_runtime_while_a_warm_listen_waits_to_subscribe() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let gate_runtime = IdleGateRuntime::new();
        gate_runtime.gate_armed.store(false, Ordering::SeqCst);
        gate_runtime.running.store(true, Ordering::SeqCst);
        gate_runtime.subscribe_held.store(true, Ordering::SeqCst);
        let runtime_dyn: Arc<dyn StationRuntime> = gate_runtime.clone();
        let station = Arc::new(RadioStation::new(
            "test-radio::Jazz".to_string(),
            station_config_on_demand(192, RadioFormat::Mp3),
        ));
        let publish_generation = {
            let mut inner = station.inner.lock().await;
            inner.runtime = Some(runtime_dyn.clone());
            inner.playout = Some(Arc::new(std::sync::Mutex::new(Playout::build(
                &StaticResolver::new(vec![PlayoutCandidate::new("track-1".to_string(), 3_600_000, "Time".to_string())]),
                tuliprox_channels::AnyEnumerator::chronological(),
                now_ms(),
            ))));
            inner.publish_generation
        };
        let listen = {
            let station = Arc::clone(&station);
            tokio::spawn(async move {
                station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await
            })
        };
        for _ in 0..120 {
            if gate_runtime.subscribe_entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(gate_runtime.subscribe_entered.load(Ordering::SeqCst), "the warm listen reaches its subscribe");
        // The idle timer stops the pipeline while the listen waits.
        gate_runtime.running.store(false, Ordering::SeqCst);
        RadioStation::release_shared_maps_after_idle(Arc::downgrade(&station), runtime_dyn.clone(), publish_generation)
            .await;
        assert!(
            station.inner.lock().await.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &runtime_dyn)),
            "the runtime stays installed for the waiting listen"
        );
        gate_runtime.subscribe_held.store(false, Ordering::SeqCst);
        let listener = listen.await.expect("listen task").expect("listener");
        let inner = station.inner.lock().await;
        assert_eq!(inner.pending_starts, 0, "the listen hands its pin back");
        assert!(inner.runtime.as_ref().is_some_and(|runtime| Arc::ptr_eq(runtime, &listener.guard.runtime)));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_release_saves_a_dirty_playout_before_dropping_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let config = Config { storage_dir: storage.clone(), ..Config::default() };
        let state = super::super::super::test_support::create_test_app_state(config);
        let (station, instances) = fake_on_demand_station_with_instances(192, RadioFormat::Mp3).await;
        station.set_app_state(Arc::downgrade(&state));
        let tracks = vec![fake_track(), second_fake_track()];
        let listener = station.listen_on_tracks(tracks.clone(), TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.count(), 1);
        let (saved_generation, saved_horizon_end) = {
            let inner = station.inner.lock().await;
            let playout = inner.playout.as_ref().expect("playout installed");
            let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!guard.is_dirty(), "the listen persists its playout");
            (guard.mutation_generation(), guard.horizon_end_ms().expect("saved horizon end"))
        };
        let (mutated_items, mutated_anchor, mutated_horizon_end, current_id) = {
            let inner = station.inner.lock().await;
            let playout = inner.playout.as_ref().expect("playout installed");
            let mut guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let candidates: Vec<PlayoutCandidate> = tracks
                .iter()
                .map(|track| {
                    PlayoutCandidate::new(track.candidate_id.clone(), track.duration_ms, track.title.clone())
                        .with_group(track.album_artist.clone())
                })
                .collect();
            assert!(
                guard.ensure_horizon_from(&candidates, 0, now_ms().saturating_add(30 * 24 * 60 * 60 * 1000)),
                "the extension mutates the schedule"
            );
            assert!(guard.is_dirty(), "the extension leaves unsaved mutations");
            assert_eq!(guard.mutation_generation(), saved_generation.saturating_add(1));
            (
                guard.data().items,
                guard.anchor_utc_ms(),
                guard.horizon_end_ms().expect("mutated horizon end"),
                guard.item_at(now_ms()).expect("current item").0.candidate_id.clone(),
            )
        };
        assert!(mutated_horizon_end > saved_horizon_end, "the mutation extends the saved horizon");
        drop(listener);
        for _ in 0..120 {
            tokio::time::advance(Duration::from_secs(1)).await;
            {
                let inner = station.inner.lock().await;
                if inner.runtime.is_none() && inner.playout.is_none() {
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
        {
            let inner = station.inner.lock().await;
            assert!(inner.runtime.is_none(), "idle stop drops the runtime handle");
            assert!(inner.playout.is_none(), "idle stop drops the saved playout object");
        }
        let listener = station.listen_on_tracks(tracks, TranscodeLimiter::new(4), &storage).await.unwrap();
        assert_eq!(instances.count(), 2, "the next listen builds a fresh runtime after the idle drop");
        let inner = station.inner.lock().await;
        let playout = inner.playout.as_ref().expect("playout reloaded");
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(guard.data().items, mutated_items, "the next listen resolves the mutated schedule");
        assert_eq!(guard.anchor_utc_ms(), mutated_anchor);
        assert_eq!(guard.horizon_end_ms(), Some(mutated_horizon_end));
        assert_eq!(guard.item_at(now_ms()).expect("current item").0.candidate_id.as_str(), current_id.as_str());
        drop(guard);
        drop(inner);
        drop(listener);
    }

    #[test]
    fn filter_tracks_does_not_intern_catalog_strings() {
        let unique = format!(
            "filter-unique-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos()
        );
        let mut track = fake_track();
        track.candidate_id = format!("{unique}-id");
        track.title = unique.clone();
        track.album = format!("{unique}-album");
        track.album_artist = format!("{unique}-artist");
        track.genre = format!("{unique}-genre");
        let filter =
            shared::foundation::get_filter(&format!("Genre = \"{unique}-genre\""), None).expect("filter parses");
        let before = shared::utils::interner_len();
        let matched = filter_tracks(&[track], Some(&filter), "Unique Station");
        assert_eq!(matched.len(), 1);
        assert_eq!(shared::utils::interner_len(), before, "filtering must not pin catalog strings in the interner");
    }

    #[tokio::test]
    async fn expired_catalog_snapshot_is_released() {
        let registry = RadioRegistry::new(4);
        *registry.catalog.lock().await =
            Some((tokio::time::Instant::now() - CATALOG_TTL - Duration::from_secs(1), Arc::new(vec![fake_track()])));
        assert!(registry.expire_catalog_if_stale().await, "expired snapshot reports released");
        assert!(registry.catalog.lock().await.is_none(), "expired snapshot leaves the cache");

        registry.seed_catalog_for_test(vec![fake_track()]).await;
        assert!(!registry.expire_catalog_if_stale().await, "fresh snapshot stays cached");
        assert_eq!(registry.catalog.lock().await.as_ref().unwrap().1.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn catalog_snapshot_expires_after_ttl_without_a_new_request() {
        let registry = RadioRegistry::new(4);
        let generation = *registry.catalog_generation.lock().await;
        assert!(registry.store_catalog_if_current(generation, Arc::new(vec![fake_track()])).await);
        assert!(registry.catalog.lock().await.is_some(), "stored snapshot is cached");
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(CATALOG_TTL + Duration::from_secs(1)).await;
        for _ in 0..100 {
            if registry.catalog.lock().await.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            registry.catalog.lock().await.is_none(),
            "the expiry timer armed at store time releases the snapshot at TTL with no further request"
        );
    }

    #[tokio::test]
    async fn concurrent_catalog_misses_share_one_scan() {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage = temp.path().to_string_lossy().into_owned();
        let backup = temp.path().join("backup").to_string_lossy().into_owned();
        let music_dir = temp.path().join("music");
        std::fs::create_dir(&music_dir).expect("music dir");
        let config = Config {
            storage_dir: storage,
            backup_dir: Some(backup),
            library: Some(crate::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![crate::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_dir.to_string_lossy().into_owned(),
                    name: "music".to_string(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    follow_symlinks: false,
                    name_pattern: String::new(),
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: crate::model::LibraryMetadataConfig {
                    read_existing: crate::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: true,
                    formats: Vec::new(),
                },
                playlist: crate::model::LibraryPlaylistConfig {
                    movie_category: Arc::from("Local Movies"),
                    series_category: Arc::from("Local Series"),
                    music_category: Arc::from("Music"),
                },
                thumbnails: crate::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 0,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let registry = Arc::new(RadioRegistry::new(4));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let registry = Arc::clone(&registry);
            let app_config = Arc::clone(&state.app_config);
            handles.push(tokio::spawn(async move { registry.catalog(&app_config).await }));
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
        }
        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await.expect("catalog task joins"));
        }
        assert_eq!(results.len(), 8);
        for other in &results[1..] {
            assert!(
                Arc::ptr_eq(&results[0], other),
                "concurrent misses on one generation share the single scanned snapshot"
            );
        }
    }

    #[tokio::test]
    async fn prepared_templated_station_filter_matches_catalog_tracks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let mut templates = vec![shared::model::PatternTemplate {
            name: "JAZZ".to_string(),
            value: shared::model::TemplateValue::Single(r#"Genre = "Jazz""#.to_string()),
            placeholder: String::new(),
        }];
        let prepared = shared::foundation::prepare_templates(&mut templates).expect("templates prepare");
        let mut input_dto: shared::model::ConfigInputDto = serde_saphyr::from_str(
            "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      filter: \"!JAZZ!\"\n",
        )
        .expect("yaml parses");
        input_dto
            .prepare(0, false, &std::collections::HashSet::new(), Some(&prepared))
            .expect("templated input prepares");
        let station_cfg = RadioStationConfig::from(&input_dto.radio.expect("radio").stations[0]);
        let station = RadioStation::new("radio::Jazz".to_string(), station_cfg.clone());
        let mut jazz = fake_track();
        jazz.genre = "Jazz".to_string();
        let mut rock = fake_track();
        rock.candidate_id = "track-2".to_string();
        rock.genre = "Rock".to_string();
        state.radio.seed_catalog_for_test(vec![jazz, rock]).await;
        let matched = station.filtered_tracks(&state.radio, &state, &station_cfg).await;
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].genre, "Jazz");
    }

    #[tokio::test]
    async fn filterless_station_reuses_the_cached_catalog_snapshot() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let station_cfg = RadioStationConfig { name: Arc::from("All"), ..RadioStationConfig::default() };
        let station = RadioStation::new("radio::All".to_string(), station_cfg.clone());
        state.radio.seed_catalog_for_test(vec![fake_track()]).await;
        let cached = state.radio.catalog.lock().await.clone().expect("seeded snapshot").1;
        let filtered = station.filtered_tracks(&state.radio, &state, &station_cfg).await;
        assert!(
            Arc::ptr_eq(&filtered, &cached),
            "a filter-less station must reuse the catalog snapshot instead of cloning every track"
        );
        assert_eq!(filtered.len(), 1);
    }
}
