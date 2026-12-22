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

use super::AppState;
use crate::{
    model::{Config, ProxyUserCredentials, TvChannel as TvChannelConfig},
    processing::parser::hls::{build_hls_resource_uri, create_hls_resource_token, HlsResourceKind},
};
use bytes::Bytes;
use log::warn;
use shared::model::{
    default_max_channel_transcodes, TvChannelGuidePageDto, TvChannelRuntimeState, TvChannelStatusDto, TvGuideItemDto,
    TvIdle, TvNowPlayingDto, TvPlayoutItemKindDto,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Mutex;
use tuliprox_channels::{
    clean_tv_channel_dirs, remove_channel_dir,
    supervisor::{IdlePolicy, SupervisorError, SupervisorRuntimeState, SupervisorStatus},
    tv_channel_dir, tv_playout_dir, tv_playout_file_name, ChannelSupervisor, FanoutReader, HlsOrigin, RingFanout,
    TranscodeLimiter, TvCandidate, TvHlsPipeline, TvHlsSettings, TvHwaccel as ChannelHwaccel, TvItemKind, TvPlayout,
    TvPlayoutData, TvPlayoutItemPlan, TvPlayoutSource, TvProfileSettings, TvScheduleSpec, TvTsPipeline, TvTsSettings,
    TvVideoInfo, TvVideoSource, DEFAULT_HORIZON_MS, HORIZON_REBUILD_THRESHOLD_MS, SLATE_TITLE,
};
use tuliprox_processing::processor::library::{
    enumerator_state_matches, load_tv_catalog, tv_restore_enumerators, tv_schedule_specs, tv_time_zone, TvCatalogEntry,
    TvFilterCache,
};

/// Retry hint carried by every unavailable TV answer.
pub const TV_RETRY_AFTER_SECS: u64 = 5;

/// How long the playlist handler waits for the first segments.
pub const TV_PLAYLIST_WAIT: Duration = Duration::from_secs(15);

/// Segments a viewer needs before the playlist answers.
pub const TV_MIN_SEGMENTS: usize = 2;

/// How long one catalog snapshot serves channel resolutions.
const CATALOG_TTL: Duration = Duration::from_secs(60);

fn now_ms() -> u64 {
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

fn watch_error(error: SupervisorError) -> TvWatchError {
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
fn video_infos(entries: &[TvCatalogEntry]) -> HashMap<String, TvVideoInfo> {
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

/// The pipeline operations a channel viewer needs. The production
/// runtime wraps the TV HLS supervisor; tests substitute a fake
/// pipeline through the same trait. Futures are boxed so the trait
/// stays dyn compatible.
pub(crate) trait TvRuntime: Send + Sync {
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
    fn status(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = SupervisorStatus> + Send + '_>>;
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
    fn origin(&self) -> Arc<HlsOrigin>;
    fn ts_subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>;
    fn ts_unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn ts_fanout(&self) -> RingFanout<Bytes>;
    /// Refuses later subscribes on the encoder supervisor, so a
    /// boundary handoff samples a stable viewer count.
    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>>;
    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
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
}

struct ProdRuntime {
    supervisor: Arc<ChannelSupervisor<TvHlsPipeline>>,
    pipeline: Arc<TvHlsPipeline>,
    ts_supervisor: Arc<ChannelSupervisor<TvTsPipeline>>,
    ts_pipeline: Arc<TvTsPipeline>,
}

impl TvRuntime for ProdRuntime {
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

    fn status(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = SupervisorStatus> + Send + '_>> {
        Box::pin(self.supervisor.status())
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let ts_supervisor = Arc::clone(&self.ts_supervisor);
        let supervisor = Arc::clone(&self.supervisor);
        Box::pin(async move {
            // Stop the remuxer before the encoder removes the
            // segment directory it reads from.
            ts_supervisor.stop().await;
            supervisor.stop().await;
        })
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

    fn origin(&self) -> Arc<HlsOrigin> { Arc::clone(self.pipeline.origin()) }

    fn ts_subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(self.ts_supervisor.subscribe(candidate_id, offset_ms))
    }

    fn ts_unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.ts_supervisor);
        Box::pin(async move { supervisor.unsubscribe().await })
    }

    fn ts_fanout(&self) -> RingFanout<Bytes> { self.ts_pipeline.fanout() }

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.mark_stopped())
    }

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
}

/// Builds one channel runtime from the current channel facts. The
/// production builder wraps the TV HLS pipeline; tests substitute
/// a fake pipeline through the same signature.
type TvRuntimeBuilder =
    Arc<dyn Fn(&TvChannelConfig, Option<&TvPlayout>, TranscodeLimiter) -> Arc<dyn TvRuntime> + Send + Sync>;

/// Releases one TS stream on drop: the remuxer subscription ends
/// at once, and the shared encoder viewer leaves when the last TS
/// holder of an inserted session closes.
pub struct TvTsGuard {
    channel: std::sync::Weak<TvChannel>,
    runtime: Arc<dyn TvRuntime>,
    session_token: String,
    session_owner: Option<(Arc<AppState>, String, std::net::SocketAddr, Option<tuliprox_session::SessionIdentity>)>,
    /// Runtime captured at creation, so the release still runs when the
    /// listener drops on a plain thread outside any runtime.
    handle: Option<tokio::runtime::Handle>,
}

impl Drop for TvTsGuard {
    fn drop(&mut self) {
        let channel = self.channel.clone();
        let runtime = Arc::clone(&self.runtime);
        let session_token = self.session_token.clone();
        let session_owner = self.session_owner.take();
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                runtime.ts_unsubscribe().await;
                let should_terminate = match channel.upgrade() {
                    Some(channel) => channel.release_ts_holder(&session_token, false).await,
                    None => true,
                };
                if should_terminate {
                    if let Some((state, username, _addr, Some(identity))) = session_owner {
                        state.active_users.terminate_session_if_identity(&username, &session_token, identity).await;
                    }
                }
            });
        }
    }
}

/// Releases a viewer subscription that was counted but whose join
/// future was cancelled before the viewer entry landed. Disarmed
/// under the inner lock the moment the entry is inserted.
struct JoinGuard {
    channel: std::sync::Weak<TvChannel>,
    runtime: Arc<dyn TvRuntime>,
    armed: bool,
    handle: Option<tokio::runtime::Handle>,
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let channel = self.channel.clone();
        let runtime = Arc::clone(&self.runtime);
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                if let Some(channel) = channel.upgrade() {
                    let inner = channel.inner.lock().await;
                    let target = inner.runtime.clone().unwrap_or(runtime);
                    target.unsubscribe().await;
                }
            });
        }
    }
}

/// Releases a viewer this request inserted when the request is
/// cancelled before its playlist answers. The explicit timeout
/// branches leave the viewer themselves and disarm the guard, so
/// the release stays exactly once. A viewer that already stood
/// is never armed.
struct FreshViewerGuard {
    channel: std::sync::Weak<TvChannel>,
    session_token: String,
    armed: bool,
    handle: Option<tokio::runtime::Handle>,
}

impl Drop for FreshViewerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let channel = self.channel.clone();
        let session_token = self.session_token.clone();
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                if let Some(channel) = channel.upgrade() {
                    channel.leave_viewer(&session_token).await;
                }
            });
        }
    }
}

/// Releases the TS holder placeholder when a TS watch future is
/// cancelled before its listener exists. `subscribed` flips in the
/// same synchronous step that observes the successful subscribe,
/// before the next await, so a cancel after that point also drops
/// the remuxer subscription the subscribe counted.
struct TsJoinGuard {
    channel: std::sync::Weak<TvChannel>,
    runtime: Option<Arc<dyn TvRuntime>>,
    session_token: String,
    subscribed: bool,
    armed: bool,
    handle: Option<tokio::runtime::Handle>,
}

impl Drop for TsJoinGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let channel = self.channel.clone();
        let runtime = self.runtime.clone();
        let session_token = self.session_token.clone();
        let subscribed = self.subscribed;
        let handle = self.handle.clone().or_else(|| tokio::runtime::Handle::try_current().ok());
        if let Some(handle) = handle {
            handle.spawn(async move {
                if subscribed {
                    if let Some(runtime) = runtime {
                        runtime.ts_unsubscribe().await;
                    }
                }
                if let Some(channel) = channel.upgrade() {
                    channel.release_ts_holder(&session_token, true).await;
                }
            });
        }
    }
}

/// One opened TS stream: the fan-out reader and its release guard.
pub struct TvTsListener {
    pub reader: FanoutReader<Bytes>,
    guard: TvTsGuard,
    last_session_touch: tokio::time::Instant,
}

impl TvTsListener {
    /// Binds the counted user session (with its incarnation identity)
    /// so long TS playback keeps it alive, an evicted session ends
    /// the stream, and disconnect releases only that incarnation.
    pub async fn set_session_owner(&mut self, state: Arc<AppState>, username: String, addr: std::net::SocketAddr) {
        let identity = state.active_users.session_identity(&username, &self.guard.session_token).await;
        self.guard.session_owner = Some((state, username, addr, identity));
    }

    /// Refreshes the viewer last-seen time and reports whether the
    /// bound user session is still the live incarnation. The stream
    /// body calls this per chunk so a long TS play never reaches
    /// idle expiry, and stops at once when the session was evicted,
    /// kicked, or replaced under the same token.
    pub async fn touch(&mut self) -> bool {
        if let Some(channel) = self.guard.channel.upgrade() {
            channel.touch_viewer(&self.guard.session_token).await;
        }
        let owner = self.guard.session_owner.clone();
        if let Some((state, username, addr, identity)) = owner {
            let Some(expected) = identity else {
                return false;
            };
            if !state.active_users.playback_session_is_current(&username, &self.guard.session_token, expected).await {
                return false;
            }
            if self.last_session_touch.elapsed() >= Duration::from_secs(2) {
                let alive = state
                    .active_users
                    .get_and_update_user_session(&username, &self.guard.session_token)
                    .await
                    .is_some_and(|session| session.permission != shared::model::UserConnectionPermission::Exhausted);
                if !alive {
                    return false;
                }
                state.connection_manager.touch_http_activity(&username, &self.guard.session_token, &addr).await;
                self.last_session_touch = tokio::time::Instant::now();
            }
        }
        true
    }
}

/// Builds the next playout from the previous one's data. Without
/// a forced rebuild, a previous playout that still covers `now`
/// resumes as-is (extended when its horizon runs short) instead of
/// rebuilding past its items from end-of-horizon enumerator states.
/// Resume also requires the saved fingerprint to match the current
/// specs, collections, filler and time zone, and every saved
/// enumerator state to belong to its block order; an edited
/// schedule or catalog rebuilds instead of keeping stale items.
fn build_playout(
    channel: &TvChannelConfig,
    facts: &TvScheduleFacts,
    previous: Option<&TvPlayoutData>,
    now: u64,
    force: bool,
    channel_id: &str,
) -> TvPlayout {
    let orders: Vec<shared::model::TvOrder> = channel.schedule.iter().map(|item| item.order).collect();
    let resumed = if force {
        None
    } else {
        let current_fingerprint = tuliprox_channels::tv_playout_fingerprint(
            &facts.specs,
            &facts.collections,
            &facts.filler_collection,
            facts.tz,
        );
        previous.and_then(|data| {
            let fingerprint_matches = !data.fingerprint.is_empty() && data.fingerprint == current_fingerprint;
            let orders_match = data.enumerator_states.len() == orders.len()
                && data
                    .enumerator_states
                    .iter()
                    .zip(&orders)
                    .all(|(state, order)| enumerator_state_matches(state, *order));
            let playout = TvPlayout::from_data(data.clone());
            (fingerprint_matches && orders_match && playout.item_at(now).is_some()).then_some(playout)
        })
    };
    if let Some(mut resumed) = resumed {
        resumed.extend_to(
            &facts.specs,
            &facts.collections,
            &facts.filler_collection,
            facts.tz,
            now,
            now,
            DEFAULT_HORIZON_MS,
            HORIZON_REBUILD_THRESHOLD_MS,
        );
        return resumed;
    }
    let (mut enumerators, mut filler_enumerator) =
        tv_restore_enumerators(previous, &orders, &facts.collections, &facts.filler_collection, channel_id);
    TvPlayout::rebuild_keep_current(
        previous,
        &facts.specs,
        &facts.collections,
        &facts.filler_collection,
        &mut enumerators,
        &mut filler_enumerator,
        facts.tz,
        now,
        DEFAULT_HORIZON_MS,
    )
}

/// Outcome of one boundary handoff attempt under the gate: the
/// fresh runtime to start after the old one stopped, or delegation
/// to the runtime that replaced the caller's meanwhile.
enum BoundarySwapOutcome {
    Swap(Arc<dyn TvRuntime>, bool),
    Delegate(Option<Arc<dyn TvRuntime>>),
}

/// Applies a pending schedule edit at an item boundary: rebuilds
/// the playout around the item on air from the live schedule
/// facts and clears the pending flag.
fn apply_pending_playout_edit(inner: &mut TvInner, channel_id: &str) {
    if let Some(shared) = &inner.playout {
        let facts = inner.shared_schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        // The shared facts describe the channel as of the last
        // catalog-aware build. Rebuilding from facts of an older
        // channel config would play the old schedule and clear the
        // pending edit, so leave it pending for the next build
        // that carries fresh facts.
        let expected_filters: Vec<Option<String>> =
            inner.channel.schedule.iter().map(|item| item.filter.clone()).collect();
        let expected_filler = inner.channel.filler.as_ref().and_then(|filler| filler.filter.clone());
        let facts_current = facts.specs == tv_schedule_specs(&inner.channel)
            && facts.filters == expected_filters
            && facts.filler_present == inner.channel.filler.is_some()
            && facts.filler_filter == expected_filler
            && facts.collections.len() == inner.channel.schedule.len()
            && facts.tz == tv_time_zone(&inner.channel);
        if !facts_current {
            return;
        }
        if !facts.specs.is_empty() {
            let previous = { shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).data().clone() };
            let orders: Vec<shared::model::TvOrder> = inner.channel.schedule.iter().map(|item| item.order).collect();
            let (mut enumerators, mut filler_enumerator) = tv_restore_enumerators(
                Some(&previous),
                &orders,
                &facts.collections,
                &facts.filler_collection,
                channel_id,
            );
            let built = TvPlayout::rebuild_keep_current(
                Some(&previous),
                &facts.specs,
                &facts.collections,
                &facts.filler_collection,
                &mut enumerators,
                &mut filler_enumerator,
                facts.tz,
                now_ms(),
                DEFAULT_HORIZON_MS,
            );
            *shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = built;
        }
    }
    inner.pending_playout = false;
}

/// The item on air in an installed playout, if it covers now.
fn playout_position(playout: Option<&SharedTvPlayout>) -> Option<(String, u64, Option<u64>)> {
    let guard = playout?.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.item_at(now_ms()).map(|(item, offset)| (item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
}

/// Extends the horizon when it runs short and returns the dirty
/// playout snapshot to persist, if any.
fn playout_save_info(inner: &TvInner) -> Option<(SharedTvPlayout, String, u64, TvPlayoutData)> {
    let shared = inner.playout.as_ref()?;
    let now = now_ms();
    let needs_extend = {
        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.needs_extension(now, HORIZON_REBUILD_THRESHOLD_MS)
    };
    if needs_extend {
        let facts = inner.shared_schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if !facts.specs.is_empty() {
            let mut guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.extend_to(
                &facts.specs,
                &facts.collections,
                &facts.filler_collection,
                facts.tz,
                now,
                now,
                DEFAULT_HORIZON_MS,
                HORIZON_REBUILD_THRESHOLD_MS,
            );
        }
    }
    let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_dirty() && !inner.storage_dir.is_empty() {
        Some((Arc::clone(shared), inner.storage_dir.clone(), guard.mutation_generation(), guard.data().clone()))
    } else {
        None
    }
}

/// Facts a rewritten playlist needs: the segment route shape and
/// the viewer session the sealed segment tokens bind to.
pub struct TvPlaylistTarget<'a> {
    pub base_url: &'a str,
    pub user: &'a ProxyUserCredentials,
    pub target_id: u16,
    pub input_id: u16,
    pub virtual_id: u32,
    pub session_token: &'a str,
}

/// Rewrites the origin playlist segment names to sealed local
/// segment URIs of the HLS token route. The sealed payload carries
/// the channel id and segment name; the session token binds the
/// segment to the viewer session that fetched the playlist.
fn rewrite_playlist_with<F>(text: &str, mut rewrite_segment: F) -> String
where
    F: FnMut(&str) -> String,
{
    text.lines()
        .map(
            |line| {
                if tuliprox_channels::is_valid_segment_name(line) {
                    rewrite_segment(line)
                } else {
                    line.to_string()
                }
            },
        )
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn rewrite_playlist(
    text: &str,
    run_id: u64,
    app_state: &AppState,
    target: &TvPlaylistTarget<'_>,
    channel_id: &str,
) -> String {
    let secret = app_state.get_encrypt_secret();
    rewrite_playlist_with(text, |line| {
        let bound = tuliprox_channels::bound_segment_name(run_id, line).unwrap_or_else(|| line.to_string());
        let sealed_url = format!("tvchannel://{channel_id}/{bound}");
        let token = create_hls_resource_token(
            &secret,
            Some(target.session_token),
            &sealed_url,
            Some(HlsResourceKind::Media),
            None,
            None,
        );
        build_hls_resource_uri(
            target.base_url,
            target.user,
            target.target_id,
            target.input_id,
            target.virtual_id,
            &token,
        )
    })
}

fn rewrite_preview_playlist(text: &str, run_id: u64, segment_base_url: &str, preview_token: &str) -> String {
    rewrite_playlist_with(text, |line| {
        let bound = tuliprox_channels::bound_segment_name(run_id, line).unwrap_or_else(|| line.to_string());
        format!("{segment_base_url}/{bound}?token={preview_token}")
    })
}

fn map_item_kind(kind: TvItemKind) -> TvPlayoutItemKindDto {
    match kind {
        TvItemKind::Scheduled => TvPlayoutItemKindDto::Scheduled,
        TvItemKind::Filler => TvPlayoutItemKindDto::Filler,
        TvItemKind::Slate => TvPlayoutItemKindDto::Slate,
    }
}

fn resolve_item_title(item: &tuliprox_channels::TvPlayoutItem, videos: &HashMap<String, TvVideoInfo>) -> String {
    if item.kind == TvItemKind::Slate {
        return SLATE_TITLE.to_string();
    }
    videos.get(&item.candidate_id).map_or_else(|| item.candidate_id.clone(), |info| info.title.clone())
}

fn slice_guide_items(
    items: &[tuliprox_channels::TvPlayoutItem],
    videos: &HashMap<String, TvVideoInfo>,
    live_now: u64,
    anchor_utc_ms: Option<u64>,
    window_hours: u64,
) -> Vec<TvGuideItemDto> {
    let window_ms = window_hours.saturating_mul(3_600_000);
    let window_start = anchor_utc_ms.unwrap_or(live_now);
    let window_end = window_start.saturating_add(window_ms);
    items
        .iter()
        .filter(|item| item.end_utc_ms() > window_start && item.start_utc_ms < window_end)
        .map(|item| TvGuideItemDto {
            title: resolve_item_title(item, videos),
            kind: map_item_kind(item.kind),
            start_utc_ms: item.start_utc_ms,
            stop_utc_ms: item.end_utc_ms(),
            duration_ms: item.duration_ms,
            is_current: item.start_utc_ms <= live_now && live_now < item.end_utc_ms(),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn paginate_guide_items(
    channel_id: &str,
    channel_name: String,
    time_zone: Option<&str>,
    live_now: u64,
    window_hours: u64,
    offset: usize,
    limit: usize,
    since_utc_ms: Option<u64>,
    all_items: &[TvGuideItemDto],
) -> TvChannelGuidePageDto {
    let total = all_items.len();
    let start = match since_utc_ms {
        Some(since) => all_items.partition_point(|item| item.start_utc_ms < since),
        None => offset.min(total),
    };
    let end = start.saturating_add(limit).min(total);
    TvChannelGuidePageDto {
        channel_id: channel_id.to_string(),
        channel_name,
        time_zone: time_zone.map(str::to_string),
        now_utc_ms: live_now,
        window_hours,
        offset: start,
        limit,
        total,
        items: all_items[start..end].to_vec(),
    }
}

type SharedTvPlayout = Arc<std::sync::Mutex<TvPlayout>>;

struct LiveTvVideoSource {
    videos: Arc<std::sync::RwLock<Arc<HashMap<String, TvVideoInfo>>>>,
}

impl TvVideoSource for LiveTvVideoSource {
    fn video(&self, candidate_id: &str) -> Option<TvVideoInfo> {
        let guard = self.videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(candidate_id).cloned()
    }
}

/// The resolved collections of one channel schedule. Collections
/// are shared: identical filter texts (across blocks and the filler)
/// reference one materialized collection, so cloning the facts only
/// bumps reference counts instead of copying candidate strings.
#[derive(Clone, Default)]
struct TvScheduleFacts {
    specs: Vec<TvScheduleSpec>,
    collections: Vec<Arc<[Arc<TvCandidate>]>>,
    filler_collection: Arc<[Arc<TvCandidate>]>,
    /// Schedule item filters the collections were resolved with,
    /// one per schedule item.
    filters: Vec<Option<String>>,
    /// Whether a filler was configured, and its filter if any.
    filler_present: bool,
    filler_filter: Option<String>,
    tz: chrono_tz::Tz,
}

struct LiveTvPlayoutSource {
    playout: SharedTvPlayout,
    schedule: Arc<std::sync::RwLock<TvScheduleFacts>>,
}

impl TvPlayoutSource for LiveTvPlayoutSource {
    fn initial_item(
        &self,
        start_id: &str,
        start_offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Option<TvPlayoutItemPlan> {
        let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.initial_item(start_id, start_offset_ms, start_utc_ms)
    }

    fn item_after(&self, cursor_ms: u64) -> Option<TvPlayoutItemPlan> {
        let needs_extend = {
            let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.needs_extension(cursor_ms, HORIZON_REBUILD_THRESHOLD_MS)
                || guard.horizon_end_ms().is_none_or(|end| end <= cursor_ms)
        };
        if needs_extend {
            let facts = self.schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            if !facts.specs.is_empty() {
                let prune_before = cursor_ms.min(now_ms());
                let mut guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.extend_to(
                    &facts.specs,
                    &facts.collections,
                    &facts.filler_collection,
                    facts.tz,
                    prune_before,
                    cursor_ms,
                    DEFAULT_HORIZON_MS,
                    HORIZON_REBUILD_THRESHOLD_MS,
                );
            }
        }
        let guard = self.playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.item_after(cursor_ms)
    }
}

/// One joined viewer session. `hls_joined` records on the entry
/// itself that a non-TS join used it, so a TS holder registering
/// after an HLS join cannot claim ownership of the entry and
/// evict the live HLS viewer when its stream closes.
struct TvViewer {
    last_seen: tokio::time::Instant,
    hls_joined: bool,
    /// TS joins of this session still in startup. While one runs,
    /// the pending join owns the encoder subscription, so neither
    /// the idle timer nor a prune expires the viewer under it.
    pending_ts: u32,
}

/// How long the schedule of a channel stays loaded without a request.
const IDLE_RELEASE_AFTER: Duration = Duration::from_mins(5);
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_mins(1);

struct TvInner {
    channel: TvChannelConfig,
    runtime: Option<Arc<dyn TvRuntime>>,
    builder: Option<TvRuntimeBuilder>,
    limiter: Option<TranscodeLimiter>,
    playout: Option<SharedTvPlayout>,
    /// Last watch, status or guide request that read the schedule.
    last_used: tokio::time::Instant,
    shared_videos: Arc<std::sync::RwLock<Arc<HashMap<String, TvVideoInfo>>>>,
    shared_schedule: Arc<std::sync::RwLock<TvScheduleFacts>>,
    pending_rebuild: bool,
    /// A schedule edit not yet folded into the playout.
    pending_playout: bool,
    /// Bumped by every applied config change. A playout build that
    /// snapshotted an older generation must not install over it.
    config_generation: u64,
    /// Bumped by every runtime install. A boundary task spawned by
    /// a retired runtime carries its generation and must not act
    /// on the runtime that replaced it.
    runtime_generation: u64,
    /// Test gate parked inside the playout build so a test can
    /// land a config change while one build is in flight.
    #[cfg(test)]
    playout_gate: Option<Arc<TestGate>>,
    /// Test gate parked after a TS join, before its holder registers.
    #[cfg(test)]
    ts_join_gate: Option<Arc<TestGate>>,
    /// Test gate parked inside a TS holder release, between the
    /// holder decision and the viewer removal.
    #[cfg(test)]
    ts_release_gate: Option<Arc<TestGate>>,
    /// Test gate parked after a successful TS subscribe, before
    /// the pending count transfers to the listener.
    #[cfg(test)]
    ts_transfer_gate: Option<Arc<TestGate>>,
    /// Test gate parked after a successful TS subscribe, before
    /// the handoff-gate validation of the subscribed runtime.
    #[cfg(test)]
    ts_validation_gate: Option<Arc<TestGate>>,
    stopped: bool,
    storage_dir: String,
    /// Directory selection of the channel's input as of the last
    /// sync. A change rebuilds the playout over the new catalog
    /// even when the child channel config is unchanged.
    directories: Vec<String>,
    viewers: HashMap<String, TvViewer>,
    /// Open TS streams per viewer session token, with whether the
    /// first holder inserted the viewer entry. The entry is stored
    /// with the count, not on the dropping guard, so the last
    /// holder to close releases the viewer whichever stream
    /// inserted it. The viewer entry leaves only when the last TS
    /// stream of a session that inserted it closes.
    ts_holders: HashMap<String, (usize, bool)>,
}

/// One configured TV channel and its lazy pipeline runtime.
pub struct TvChannel {
    id: String,
    input_name: Arc<str>,
    inner: Mutex<TvInner>,
    /// Weak owner reference so a boundary rebuild can re-resolve
    /// the schedule facts from the live catalog, like radio does.
    app_state_ref: std::sync::Mutex<Option<std::sync::Weak<AppState>>>,
    /// Serializes runtime handoffs: a replacement runtime is exposed
    /// and started only after its predecessor stopped, and a viewer
    /// subscribe never lands in the middle of the swap. Held as an
    /// owned guard inside a detached handoff task, so cancelling
    /// the caller cannot release it early.
    handoff_gate: Arc<Mutex<()>>,
    /// Serializes playout file writes against removal, so a save in
    /// flight at channel removal cannot recreate the deleted file.
    playout_file_gate: Mutex<()>,
}

impl TvChannel {
    fn new(id: String, input_name: Arc<str>, channel: TvChannelConfig, directories: Vec<String>) -> Self {
        Self {
            id,
            input_name,
            app_state_ref: std::sync::Mutex::new(None),
            handoff_gate: Arc::new(Mutex::new(())),
            playout_file_gate: Mutex::new(()),
            inner: Mutex::new(TvInner {
                channel,
                runtime: None,
                builder: None,
                limiter: None,
                playout: None,
                last_used: tokio::time::Instant::now(),
                shared_videos: Arc::new(std::sync::RwLock::new(Arc::new(HashMap::new()))),
                shared_schedule: Arc::new(std::sync::RwLock::new(TvScheduleFacts {
                    specs: Vec::new(),
                    collections: Vec::new(),
                    filler_collection: Arc::from(Vec::new()),
                    filters: Vec::new(),
                    filler_present: false,
                    filler_filter: None,
                    tz: chrono_tz::UTC,
                })),
                pending_rebuild: false,
                pending_playout: false,
                config_generation: 0,
                runtime_generation: 0,
                #[cfg(test)]
                playout_gate: None,
                #[cfg(test)]
                ts_join_gate: None,
                #[cfg(test)]
                ts_release_gate: None,
                #[cfg(test)]
                ts_transfer_gate: None,
                #[cfg(test)]
                ts_validation_gate: None,
                stopped: false,
                storage_dir: String::new(),
                directories,
                viewers: HashMap::new(),
                ts_holders: HashMap::new(),
            }),
        }
    }

    pub fn id(&self) -> &str { &self.id }

    pub fn input_name(&self) -> &Arc<str> { &self.input_name }

    fn set_app_state(&self, app_state: std::sync::Weak<AppState>) {
        *self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(app_state);
    }

    fn app_state(&self) -> Option<Arc<AppState>> {
        let slot = self.app_state_ref.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().and_then(std::sync::Weak::upgrade)
    }

    fn playout_directory(storage_dir: &str) -> PathBuf { tv_playout_dir(Path::new(storage_dir)) }

    fn playout_file_name(&self) -> String { tv_playout_file_name(&self.id) }

    fn supervisor_config(channel: &TvChannelConfig) -> tuliprox_channels::SupervisorConfig {
        tuliprox_channels::SupervisorConfig {
            idle_policy: match channel.idle {
                TvIdle::OnDemand => IdlePolicy::OnDemand,
                TvIdle::KeepRunning => IdlePolicy::KeepRunning,
            },
            ..tuliprox_channels::SupervisorConfig::default()
        }
    }

    /// The TS remuxer always stops on idle, whatever the encoder
    /// idle policy is, and stops inside the encoder grace so it
    /// never reads a segment directory the encoder already removed.
    fn ts_supervisor_config() -> tuliprox_channels::SupervisorConfig {
        tuliprox_channels::SupervisorConfig {
            idle_policy: IdlePolicy::OnDemand,
            idle_grace: Duration::from_secs(5),
            ..tuliprox_channels::SupervisorConfig::default()
        }
    }

    fn hls_settings(channel: &TvChannelConfig, storage_dir: &str) -> TvHlsSettings {
        let profile = channel.profile.as_ref().map_or_else(TvProfileSettings::default, |profile| {
            let (width, height) = match profile.resolution {
                shared::model::TvResolution::H1080 => (1920, 1080),
                shared::model::TvResolution::H720 => (1280, 720),
            };
            TvProfileSettings::new(width, height, profile.video_bitrate_kbps, profile.audio_bitrate_kbps)
        });
        TvHlsSettings {
            storage_dir: PathBuf::from(storage_dir),
            profile,
            hwaccel: match channel.hwaccel {
                shared::model::TvHwaccel::None => ChannelHwaccel::None,
                shared::model::TvHwaccel::Vaapi => ChannelHwaccel::Vaapi,
                shared::model::TvHwaccel::Nvenc => ChannelHwaccel::Nvenc,
                shared::model::TvHwaccel::Qsv => ChannelHwaccel::Qsv,
                shared::model::TvHwaccel::Videotoolbox => ChannelHwaccel::Videotoolbox,
            },
            ..TvHlsSettings::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_runtime_prod(
        channel_ref: &std::sync::Weak<TvChannel>,
        channel_id: &str,
        channel: &TvChannelConfig,
        shared_videos: Arc<std::sync::RwLock<Arc<HashMap<String, TvVideoInfo>>>>,
        shared_schedule: Arc<std::sync::RwLock<TvScheduleFacts>>,
        playout: Option<&SharedTvPlayout>,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        runtime_generation: u64,
    ) -> Arc<dyn TvRuntime> {
        let playout = playout.cloned().unwrap_or_else(|| {
            let mut enumerators: [tuliprox_channels::AnyEnumerator; 0] = [];
            let mut filler = tuliprox_channels::AnyEnumerator::chronological();
            Arc::new(std::sync::Mutex::new(TvPlayout::build::<Vec<TvCandidate>>(
                &[],
                &[],
                &[],
                &mut enumerators,
                &mut filler,
                chrono_tz::UTC,
                now_ms(),
                DEFAULT_HORIZON_MS,
            )))
        });
        let settings = Self::hls_settings(channel, storage_dir);
        let pipeline = Arc::new(TvHlsPipeline::with_playout_source(
            settings,
            channel_id.to_string(),
            Arc::new(LiveTvVideoSource { videos: shared_videos }),
            Arc::new(LiveTvPlayoutSource { playout, schedule: shared_schedule }),
            Some(limiter),
        ));
        // Production boundary driver: the encoder reports every item
        // start, and the channel applies a pending rebuild or persists
        // an extended playout there.
        let hook_channel = channel_ref.clone();
        pipeline.set_transition_hook(Arc::new(
            move |candidate_id: String, offset_ms: u64, start_utc_ms: Option<u64>| {
                if let Some(channel) = hook_channel.upgrade() {
                    if tokio::runtime::Handle::try_current().is_ok() {
                        tokio::spawn(async move {
                            let _ = channel
                                .on_item_boundary_for_at(runtime_generation, &candidate_id, offset_ms, start_utc_ms)
                                .await;
                        });
                    }
                }
            },
        ));
        let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), Self::supervisor_config(channel));
        let hls_weak = Arc::downgrade(&supervisor);
        pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(supervisor) = hls_weak.upgrade() {
                if tokio::runtime::Handle::try_current().is_ok() {
                    tokio::spawn(async move { supervisor.report_failure_for(session_id).await });
                }
            }
        }));
        let ts_pipeline =
            Arc::new(TvTsPipeline::new(TvTsSettings::default(), channel_id, Arc::clone(pipeline.origin())));
        let ts_supervisor = ChannelSupervisor::new(Arc::clone(&ts_pipeline), Self::ts_supervisor_config());
        // A remuxer that ends on its own reports the failure to
        // its supervisor, which backs off before the next start.
        let ts_weak = Arc::downgrade(&ts_supervisor);
        ts_pipeline.set_failure_hook(Arc::new(move |session_id| {
            if let Some(supervisor) = ts_weak.upgrade() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move { supervisor.report_failure_for(session_id).await });
                }
            }
        }));
        Arc::new(ProdRuntime { supervisor, pipeline, ts_supervisor, ts_pipeline })
    }

    /// Builds the next runtime from the channel facts in `inner`:
    /// the test builder when one is installed, the TV HLS pipeline
    /// otherwise.
    fn build_runtime_for(
        channel_ref: &std::sync::Weak<TvChannel>,
        channel_id: &str,
        inner: &TvInner,
        limiter: TranscodeLimiter,
        storage_dir: &str,
        runtime_generation: u64,
    ) -> Arc<dyn TvRuntime> {
        match inner.builder.as_ref() {
            Some(builder) => {
                let snapshot = inner
                    .playout
                    .as_ref()
                    .map(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone());
                builder(&inner.channel, snapshot.as_ref(), limiter)
            }
            None => Self::build_runtime_prod(
                channel_ref,
                channel_id,
                &inner.channel,
                Arc::clone(&inner.shared_videos),
                Arc::clone(&inner.shared_schedule),
                inner.playout.as_ref(),
                limiter,
                storage_dir,
                runtime_generation,
            ),
        }
    }
}

/// Facts one watch resolves over: the catalog snapshot, the
/// transcode limiter, the storage directory, the viewer session,
/// its idle timeout, and the segment wait bound.
struct TvWatchFacts<'a> {
    entries: &'a [TvCatalogEntry],
    videos: Arc<HashMap<String, TvVideoInfo>>,
    /// Channel config generation snapshotted before the catalog
    /// fetch. A bump since then (restart or config change) fences
    /// this watch's catalog out of the shared state.
    config_generation: u64,
    /// Directory selection of the input the catalog came from. A
    /// commit whose selection differs from the recorded one is
    /// stale and installs nothing.
    directories: Vec<String>,
    limiter: TranscodeLimiter,
    storage_dir: &'a str,
    session_token: &'a str,
    viewer_ttl: Duration,
    wait: Duration,
}

impl TvChannel {
    /// Loads the persisted playout or rebuilds it over the current
    /// collections, keeping the item on air. Rebuilds run when no
    /// playout covers now, when the horizon runs short, or when a
    /// config change is pending; the snapshot replaces the stored
    /// video facts so playback follows the current catalog.
    fn resolve_schedule_facts(&self, channel: &TvChannelConfig, entries: &[TvCatalogEntry]) -> TvScheduleFacts {
        let mut filter_cache = TvFilterCache::new();
        let mut collections: Vec<Arc<[Arc<TvCandidate>]>> = Vec::with_capacity(channel.schedule.len());
        for item in &channel.schedule {
            match filter_cache.collection_with_compiled(entries, item.filter.as_deref(), item.t_filter.as_ref()) {
                Ok(collection) => collections.push(collection),
                Err(err) => {
                    warn!("tv channel {} filter does not parse: {err}", self.id);
                    collections.push(Arc::from(Vec::new()));
                }
            }
        }
        let filler_collection = match channel.filler.as_ref() {
            None => Arc::from(Vec::new()),
            Some(filler) => {
                match filter_cache.collection_with_compiled(entries, filler.filter.as_deref(), filler.t_filter.as_ref())
                {
                    Ok(collection) => collection,
                    Err(err) => {
                        warn!("tv channel {} filler filter does not parse: {err}", self.id);
                        Arc::from(Vec::new())
                    }
                }
            }
        };
        TvScheduleFacts {
            specs: tv_schedule_specs(channel),
            collections,
            filler_collection,
            filters: channel.schedule.iter().map(|item| item.filter.clone()).collect(),
            filler_present: channel.filler.is_some(),
            filler_filter: channel.filler.as_ref().and_then(|filler| filler.filter.clone()),
            tz: tv_time_zone(channel),
        }
    }

    /// Ensures the playout covers now and returns the item on air
    /// with its offset. Disk load and save run outside the inner
    /// lock; only short snapshots and the install take it. A loaded
    /// playout that still covers now resumes as-is (extended when
    /// its horizon runs short) instead of rebuilding past its items.
    async fn ensure_playout(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        force: bool,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> Option<(String, u64, Option<u64>)> {
        let (channel, shared_schedule, previous, generation) = {
            let mut inner = self.inner.lock().await;
            inner.last_used = tokio::time::Instant::now();
            if inner.stopped {
                return None;
            }
            // A restart or config change since the catalog fetch
            // fenced this snapshot out: it must not overwrite the
            // shared videos, publish facts, or consume a pending
            // edit. Serve the position of the installed playout.
            if inner.config_generation != expected_generation || inner.directories != expected_directories {
                return playout_position(inner.playout.as_ref());
            }
            {
                let mut slot = inner.shared_videos.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                *slot = Arc::clone(videos);
            }
            let now = now_ms();
            let needs_build = force
                || inner.pending_playout
                || inner.playout.is_none()
                || inner.playout.as_ref().is_some_and(|playout| {
                    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.item_at(now).is_none() || guard.needs_extension(now, HORIZON_REBUILD_THRESHOLD_MS)
                });
            if !needs_build {
                let shared = inner.playout.as_ref()?;
                let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let (item, offset) = guard.item_at(now)?;
                return Some((item.candidate_id.clone(), offset, Some(item.start_utc_ms)));
            }
            let previous = inner
                .playout
                .as_ref()
                .map(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).data().clone());
            (inner.channel.clone(), Arc::clone(&inner.shared_schedule), previous, expected_generation)
        };

        #[cfg(test)]
        {
            let gate = self.inner.lock().await.playout_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }
        let facts = self.resolve_schedule_facts(&channel, entries);
        {
            // Publish the facts under the inner lock with the
            // generation check, so a build that snapshotted an
            // older config never overwrites the facts a newer
            // build installed.
            let inner = self.inner.lock().await;
            if inner.stopped || inner.config_generation != generation || inner.directories != expected_directories {
                return playout_position(inner.playout.as_ref());
            }
            let mut slot = shared_schedule.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = facts.clone();
        }
        let directory = Self::playout_directory(storage_dir);
        let file_name = self.playout_file_name();
        let previous = match previous {
            Some(data) => Some(data),
            None if storage_dir.is_empty() => None,
            None => match TvPlayout::load(&directory, &file_name).await {
                Ok(previous) => previous,
                Err(err) => {
                    warn!("tv channel {} playout load failed: {err}", self.id);
                    None
                }
            },
        };
        let built = build_playout(&channel, &facts, previous.as_ref(), now_ms(), force, &self.id);
        let shared = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return None;
            }
            if inner.config_generation != generation || inner.directories != expected_directories {
                return playout_position(inner.playout.as_ref());
            }
            inner.pending_playout = false;
            if let Some(existing) = &inner.playout {
                *existing.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = built;
                Arc::clone(existing)
            } else {
                let shared = Arc::new(std::sync::Mutex::new(built));
                inner.playout = Some(Arc::clone(&shared));
                shared
            }
        };
        if !storage_dir.is_empty() {
            let (gen, data) = {
                let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (guard.mutation_generation(), guard.data().clone())
            };
            self.save_playout_file(&directory, &file_name, &shared, gen, &data).await;
        }
        let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (item, offset) = guard.item_at(now_ms())?;
        Some((item.candidate_id.clone(), offset, Some(item.start_utc_ms)))
    }

    /// Persists one playout snapshot under the file gate and marks
    /// it saved. A stopped channel writes nothing, so a save in
    /// flight at removal cannot recreate the deleted file. Returns
    /// whether the snapshot was saved.
    async fn save_playout_file(
        &self,
        directory: &Path,
        file_name: &str,
        shared: &SharedTvPlayout,
        generation: u64,
        data: &TvPlayoutData,
    ) -> bool {
        let _gate = self.playout_file_gate.lock().await;
        if self.inner.lock().await.stopped {
            return false;
        }
        // Reject a snapshot a newer save already superseded: writing
        // it would put the older data back on disk after the newer
        // one landed. Generation alone cannot tell snapshots apart
        // (a replacement restarts at generation 1), so compare data.
        {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.mutation_generation() != generation || guard.data() != data {
                return false;
            }
        }
        match TvPlayout::save_data(directory, file_name, data).await {
            Ok(()) => {
                // Mark saved only when the shared playout still is
                // the snapshot just written and this directory is
                // still the channel root: a root change landing
                // during the save dirties the snapshot for the new
                // root, and marking it clean here would lose the
                // checkpoint transfer. A replacement landing
                // during the save restarts at generation 1, so the
                // generation alone cannot tell the snapshots apart;
                // the data can. Marking the replacement clean would
                // lose its dirty state with the old snapshot on disk.
                let current_root = self.inner.lock().await.storage_dir.clone();
                let mut guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.mutation_generation() == generation
                    && guard.data() == data
                    && Self::playout_directory(&current_root) == directory
                {
                    guard.mark_saved(generation);
                }
                true
            }
            Err(err) => {
                warn!("tv channel {} playout save failed: {err}", self.id);
                false
            }
        }
    }

    /// Snapshots the config generation before a catalog fetch, so
    /// a later ensure rejects catalog data fetched before a bump.
    async fn config_generation_snapshot(&self) -> u64 { self.inner.lock().await.config_generation }

    /// Directory selection recorded for the channel, as of the
    /// last sync.
    async fn recorded_directories(&self) -> Vec<String> { self.inner.lock().await.directories.clone() }

    async fn current_runtime(&self) -> Option<Arc<dyn TvRuntime>> { self.inner.lock().await.runtime.clone() }

    /// The shared origin of the current runtime, when one exists.
    /// The viewer routes resolve it per request, so a boundary
    /// rebuild moves every viewer to the new origin at once.
    pub async fn current_origin(&self) -> Option<Arc<HlsOrigin>> {
        self.current_runtime().await.map(|runtime| runtime.origin())
    }

    pub async fn viewer_count(&self) -> usize { self.inner.lock().await.viewers.len() }

    /// Releases the playout, the schedule facts and the runtime of
    /// a channel nobody used for a while. The next request loads
    /// the playout from disk like after a restart, which also
    /// resolves the schedule facts again. A playout that is not on
    /// disk stays, and so does everything of a `KeepRunning`
    /// channel. The runtime goes with the playout it reads from.
    async fn release_idle(&self) {
        // A held gate is a watch or a handoff in progress.
        let Ok(_gate) = self.handoff_gate.try_lock() else { return };
        let runtime = {
            let mut inner = self.inner.lock().await;
            // The idle time starts when the last viewer is gone.
            if !inner.viewers.is_empty() || !inner.ts_holders.is_empty() {
                inner.last_used = tokio::time::Instant::now();
                return;
            }
            if inner.last_used.elapsed() < IDLE_RELEASE_AFTER
                || inner.stopped
                || inner.storage_dir.is_empty()
                || inner.channel.idle == TvIdle::KeepRunning
            {
                return;
            }
            if inner
                .playout
                .as_ref()
                .is_some_and(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty())
            {
                return;
            }
            if let Some(runtime) = inner.runtime.as_ref() {
                let state = runtime.status().await.state;
                if !matches!(state, SupervisorRuntimeState::Idle | SupervisorRuntimeState::Error) {
                    return;
                }
            }
            inner.playout = None;
            *inner.shared_videos.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::default();
            *inner.shared_schedule.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
                TvScheduleFacts::default();
            inner.runtime_generation = inner.runtime_generation.saturating_add(1);
            inner.runtime.take()
        };
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
    }

    /// Drops every viewer idle longer than `ttl` and unsubscribes
    /// it from the current runtime.
    async fn prune_viewers(&self, ttl: Duration) {
        // Unsubscribe under the inner lock: a boundary handoff takes
        // the same lock before sampling, so its sample always sees
        // the counts after these unsubscribes landed.
        let mut inner = self.inner.lock().await;
        let expired: Vec<String> = inner
            .viewers
            .iter()
            .filter(|(token, viewer)| {
                viewer.pending_ts == 0 && !inner.ts_holders.contains_key(*token) && viewer.last_seen.elapsed() >= ttl
            })
            .map(|(token, _)| token.clone())
            .collect();
        for token in &expired {
            inner.viewers.remove(token);
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(token) {
                *inserted_viewer = false;
            }
        }
        if let Some(runtime) = inner.runtime.clone() {
            for _ in expired {
                runtime.unsubscribe().await;
            }
        }
    }

    /// Refreshes one viewer last-seen time without subscribing:
    /// segment fetches of a known viewer land here.
    pub async fn touch_viewer(&self, session_token: &str) {
        let mut inner = self.inner.lock().await;
        if let Some(viewer) = inner.viewers.get_mut(session_token) {
            viewer.last_seen = tokio::time::Instant::now();
        }
    }

    /// Expiry outcome of one viewer timer wakeup.
    async fn expire_viewer(&self, session_token: &str, ttl: Duration) -> Option<Duration> {
        let mut inner = self.inner.lock().await;
        if inner.stopped {
            return None;
        }
        let (last_seen, pending_ts) =
            inner.viewers.get(session_token).map(|viewer| (viewer.last_seen, viewer.pending_ts))?;
        if pending_ts > 0 {
            // A TS join still in startup owns the subscription:
            // wake again after the TTL instead of expiring under it.
            return Some(ttl);
        }
        if inner.ts_holders.contains_key(session_token) {
            // An open TS response owns the viewer until it drops:
            // wake again after the TTL instead of expiring under it.
            return Some(ttl);
        }
        let elapsed = last_seen.elapsed();
        if elapsed >= ttl {
            inner.viewers.remove(session_token);
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                *inserted_viewer = false;
            }
            if let Some(runtime) = inner.runtime.clone() {
                runtime.unsubscribe().await;
            }
            None
        } else {
            Some(ttl.checked_sub(elapsed).unwrap_or(Duration::ZERO))
        }
    }

    /// Joins one viewer session to the supervisor. A session that
    /// already joined only refreshes its last-seen time, so the
    /// subscriber count follows active viewer sessions exactly.
    /// Subscribes on `runtime`, or on its replacement when a
    /// boundary handoff retired it before the subscribe ran: the
    /// handoff samples the viewer count once, so a late subscribe
    /// must land on the runtime that carries the count forward.
    async fn subscribe_current(
        &self,
        runtime: &Arc<dyn TvRuntime>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Arc<dyn TvRuntime>, TvWatchError> {
        let mut target = Arc::clone(runtime);
        for _ in 0..3 {
            // The handoff gate keeps a boundary swap out of the
            // subscribe: the swap samples subscribers only between
            // whole subscribes, never in the middle of one.
            let result = {
                let _gate = self.handoff_gate.lock().await;
                target.subscribe_at(candidate_id, offset_ms, start_utc_ms).await
            };
            match result {
                Ok(()) => return Ok(target),
                Err(SupervisorError::Stopped) => {
                    let inner = self.inner.lock().await;
                    if inner.stopped {
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match inner.runtime.as_ref() {
                        Some(current) if !Arc::ptr_eq(current, &target) => target = Arc::clone(current),
                        _ => return Err(TvWatchError::UnknownChannel),
                    }
                }
                Err(err) => return Err(watch_error(err)),
            }
        }
        Err(TvWatchError::Unavailable("tv pipeline boundary handoff in progress".to_string()))
    }

    /// Restarts the pipeline of a viewer session that already
    /// joined, when it died meanwhile. The restart runs under the
    /// handoff gate with the subscribe retry shape: a boundary
    /// swap in flight finishes its old stop before this start, and
    /// a runtime retired meanwhile retries on its replacement.
    async fn restart_existing_viewer(
        &self,
        existing: Arc<dyn TvRuntime>,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<Arc<dyn TvRuntime>, TvWatchError> {
        let mut target = existing;
        for _ in 0..3 {
            let result = {
                let _gate = self.handoff_gate.lock().await;
                let (current, stopped) = {
                    let inner = self.inner.lock().await;
                    (inner.runtime.clone(), inner.stopped)
                };
                if stopped {
                    return Err(TvWatchError::UnknownChannel);
                }
                let current = current.unwrap_or_else(|| Arc::clone(&target));
                let status = current.status().await;
                if matches!(status.state, SupervisorRuntimeState::Idle | SupervisorRuntimeState::Error) {
                    match current.start_boundary_at(candidate_id, offset_ms, start_utc_ms).await {
                        Ok(()) => Ok(Arc::clone(&current)),
                        Err(err) => Err(err),
                    }
                } else {
                    Ok(current)
                }
            };
            match result {
                Ok(current) => return Ok(current),
                Err(SupervisorError::Stopped) => {
                    let inner = self.inner.lock().await;
                    if inner.stopped {
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match inner.runtime.as_ref() {
                        Some(current) if !Arc::ptr_eq(current, &target) => target = Arc::clone(current),
                        _ => return Err(TvWatchError::UnknownChannel),
                    }
                }
                Err(err) => return Err(watch_error(err)),
            }
        }
        Err(TvWatchError::Unavailable("tv pipeline boundary handoff in progress".to_string()))
    }

    /// Joins one viewer session and returns whether this call
    /// inserted the viewer entry plus the runtime the viewer landed
    /// on. A session that already joined only refreshes its
    /// last-seen time; when its pipeline died meanwhile, the poll
    /// restarts it (respecting supervisor backoff) instead of
    /// stranding the connected viewer on a dead origin.
    #[allow(clippy::too_many_arguments)]
    async fn join_viewer(
        self: &Arc<Self>,
        runtime: &Arc<dyn TvRuntime>,
        session_token: &str,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
        ttl: Duration,
        is_ts: bool,
    ) -> Result<(bool, Arc<dyn TvRuntime>), TvWatchError> {
        let existing = {
            let mut inner = self.inner.lock().await;
            if let Some(viewer) = inner.viewers.get_mut(session_token) {
                viewer.last_seen = tokio::time::Instant::now();
                if !is_ts {
                    viewer.hls_joined = true;
                    if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                        *inserted_viewer = false;
                    }
                }
                if inner.stopped {
                    return Err(TvWatchError::UnknownChannel);
                }
                inner.runtime.clone()
            } else {
                None
            }
        };
        if let Some(existing_runtime) = existing {
            let current = self.restart_existing_viewer(existing_runtime, candidate_id, offset_ms, start_utc_ms).await?;
            return Ok((false, current));
        }
        {
            let inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
        }
        let joined = self.subscribe_current(runtime, candidate_id, offset_ms, start_utc_ms).await?;
        let mut guard = JoinGuard {
            channel: Arc::downgrade(self),
            runtime: Arc::clone(&joined),
            armed: true,
            handle: tokio::runtime::Handle::try_current().ok(),
        };
        let already_joined = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                let target = inner.runtime.clone().unwrap_or_else(|| Arc::clone(&joined));
                target.unsubscribe().await;
                guard.armed = false;
                return Err(TvWatchError::UnknownChannel);
            }
            if inner.viewers.contains_key(session_token) {
                if let Some(viewer) = inner.viewers.get_mut(session_token) {
                    viewer.last_seen = tokio::time::Instant::now();
                    if !is_ts {
                        viewer.hls_joined = true;
                    }
                }
                if !is_ts {
                    if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                        *inserted_viewer = false;
                    }
                }
                // Unsubscribe under the lock on the current runtime:
                // a handoff may have seeded this subscribe onto the
                // replacement, and the seeded count must drop here.
                let target = inner.runtime.clone().unwrap_or_else(|| Arc::clone(&joined));
                target.unsubscribe().await;
                guard.armed = false;
                return Ok((false, target));
            }
            inner.viewers.insert(
                session_token.to_string(),
                TvViewer { last_seen: tokio::time::Instant::now(), hls_joined: !is_ts, pending_ts: 0 },
            );
            if !is_ts {
                if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                    *inserted_viewer = false;
                }
            }
            guard.armed = false;
            false
        };
        debug_assert!(!already_joined);
        // The expiry timer drops the subscription when the viewer
        // stays silent past the HLS session idle timeout.
        let channel = Arc::downgrade(self);
        let token = session_token.to_string();
        tokio::spawn(async move {
            let mut remaining = ttl;
            loop {
                tokio::time::sleep(remaining).await;
                let Some(channel) = channel.upgrade() else { return };
                match channel.expire_viewer(&token, ttl).await {
                    Some(next) => remaining = next,
                    None => return,
                }
            }
        });
        Ok((true, joined))
    }

    /// Removes one viewer entry and unsubscribes it from the
    /// encoder supervisor. A missing entry unsubscribes nothing,
    /// so release stays exactly once across drop and expiry.
    async fn leave_viewer(&self, session_token: &str) {
        // Unsubscribe under the inner lock, like prune and expiry,
        // so a concurrent handoff sample never seeds a ghost count.
        // An open TS holder owns the entry now: its own release
        // removes it, so an HLS-side leave must not evict it. The
        // leave still transfers ownership to the holder, so the
        // last TS release removes the entry instead of stranding
        // it until the TTL expiry.
        let mut inner = self.inner.lock().await;
        if inner.ts_holders.contains_key(session_token) {
            if let Some(viewer) = inner.viewers.get_mut(session_token) {
                viewer.hls_joined = false;
            }
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                *inserted_viewer = true;
            }
            return;
        }
        if inner.viewers.remove(session_token).is_some() {
            if let Some((_, inserted_viewer)) = inner.ts_holders.get_mut(session_token) {
                *inserted_viewer = false;
            }
            if let Some(runtime) = inner.runtime.clone() {
                runtime.unsubscribe().await;
            }
        }
    }

    /// Drops one TS stream holder of a session. The viewer entry
    /// leaves only when the last holder of a session that inserted
    /// it closes; returns true when the session itself ended. A
    /// startup release (`startup`) also hands the pending-join
    /// count back; a listener drop passes false because the count
    /// transferred to the listener at startup completion.
    ///
    /// The ownership check and the viewer removal commit in one
    /// lock section: an HLS join landing after the count decision
    /// re-reads here as `hls_joined` and keeps its viewer entry
    /// and subscription instead of losing them to this release.
    async fn release_ts_holder(&self, session_token: &str, startup: bool) -> bool {
        {
            let mut inner = self.inner.lock().await;
            if startup {
                if let Some(viewer) = inner.viewers.get_mut(session_token) {
                    viewer.pending_ts = viewer.pending_ts.saturating_sub(1);
                }
            }
            if let Some((holders, _)) = inner.ts_holders.get_mut(session_token) {
                if *holders > 1 {
                    *holders -= 1;
                    return inner.stopped;
                }
            }
        }
        #[cfg(test)]
        {
            let gate = self.inner.lock().await.ts_release_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }
        let mut inner = self.inner.lock().await;
        let stopped = inner.stopped;
        let Some((holders, inserted_viewer)) = inner.ts_holders.get(session_token).copied() else {
            return stopped;
        };
        if holders != 1 {
            // A new holder registered in the gap: account this
            // release against the count and keep the entry.
            if let Some((count, _)) = inner.ts_holders.get_mut(session_token) {
                *count -= 1;
            }
            return stopped;
        }
        inner.ts_holders.remove(session_token);
        let should_leave = inserted_viewer && inner.viewers.get(session_token).is_none_or(|viewer| !viewer.hls_joined);
        if should_leave && inner.viewers.remove(session_token).is_some() {
            if let Some(runtime) = inner.runtime.clone() {
                runtime.unsubscribe().await;
            }
        }
        should_leave || stopped
    }
}

impl TvChannel {
    /// Ensures the playout and runtime for one viewer request and
    /// refuses saturated cold starts before any subscription. A
    /// pending rebuild waits for the next item boundary while the
    /// pipeline runs.
    async fn ensure_runtime(
        self: &Arc<Self>,
        facts: &TvWatchFacts<'_>,
    ) -> Result<(Arc<dyn TvRuntime>, String, u64, Option<u64>), TvWatchError> {
        // The gate serializes every runtime replacement: the old
        // runtime stops (and removes its segment directory) before
        // the fresh one is returned for subscribing. The owned
        // guard moves into the detached stop below, so cancelling
        // this watch cannot release it while the stop still runs.
        let gate = Arc::clone(&self.handoff_gate).lock_owned().await;
        let force = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            inner.limiter = Some(facts.limiter.clone());
            // Placement follows the latest noted root (a reload
            // publishes through note_storage_dir), never the
            // snapshot this watch took before waiting for the
            // gate: writing the snapshot back would undo a
            // root-only reload that landed in between and build
            // the encoder under the retired root.
            if inner.storage_dir.is_empty() {
                inner.storage_dir = facts.storage_dir.to_string();
            }
            // A schedule edit rebuilds the playout on the next watch even
            // when an item boundary already swapped the pipeline. A
            // pending rebuild alone never forces a playout rebuild: it
            // applies at the next boundary instead. The flag clears only
            // when the generation-matched build installs, so a cancelled
            // or superseded build leaves the edit pending.
            (inner.pending_playout, inner.storage_dir.clone())
        };
        let (force, placement_dir) = force;
        let position = self
            .ensure_playout(
                &placement_dir,
                facts.entries,
                &facts.videos,
                force,
                facts.config_generation,
                &facts.directories,
            )
            .await;
        let Some((candidate_id, offset_ms, start_utc_ms)) = position else {
            return Err(TvWatchError::Unavailable("tv playout unavailable".to_string()));
        };
        let (runtime, replaced_old) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            let active = match inner.runtime.as_ref() {
                Some(runtime) => {
                    let status = runtime.status().await;
                    matches!(status.state, SupervisorRuntimeState::Running | SupervisorRuntimeState::Starting)
                }
                None => false,
            };
            if inner.runtime.is_none() || (inner.pending_rebuild && !active) {
                let generation = inner.runtime_generation.saturating_add(1);
                // Build under the root noted latest, read here
                // under the gate like the boundary handoff.
                let build_root =
                    if inner.storage_dir.is_empty() { placement_dir.clone() } else { inner.storage_dir.clone() };
                let fresh = Self::build_runtime_for(
                    &Arc::downgrade(self),
                    &self.id,
                    &inner,
                    facts.limiter.clone(),
                    &build_root,
                    generation,
                );
                if let Some(old) = inner.runtime.clone() {
                    // Freeze the old supervisor before sampling, like the
                    // boundary handoff: the sample also carries viewers
                    // whose join is still in flight and counted there.
                    old.mark_stopped().await;
                    let surviving = old.subscriber_count().await;
                    if surviving > 0 {
                        fresh.seed_subscribers(surviving).await;
                    }
                }
                let old = inner.runtime.replace(Arc::clone(&fresh));
                inner.runtime_generation = generation;
                inner.pending_rebuild = false;
                (fresh, old)
            } else {
                let Some(runtime) = inner.runtime.clone() else {
                    return Err(TvWatchError::Unavailable("tv pipeline unavailable".to_string()));
                };
                (runtime, None)
            }
        };
        if let Some(old) = replaced_old {
            // Detached like the restart handoff: cancelling this watch
            // must not orphan the replaced encoder in the shared dir.
            // The gate guard moves with it and releases only when
            // the stop completes.
            let handle = tokio::spawn(async move {
                let _gate = gate;
                old.stop().await;
            });
            // A panicked stop may leave the old encoder writing in
            // the shared directory, so fail the watch for a retry
            // instead of subscribing beside it.
            if handle.await.is_err() {
                return Err(TvWatchError::Unavailable("tv pipeline boundary handoff failed".to_string()));
            }
        }
        // A starting runtime already holds its permit: joining it
        // coalesces on the singleflight start instead of failing.
        if facts.limiter.available() == 0 {
            let status = runtime.status().await;
            if !matches!(status.state, SupervisorRuntimeState::Running | SupervisorRuntimeState::Starting) {
                return Err(TvWatchError::Saturated);
            }
        }
        Ok((runtime, candidate_id, offset_ms, start_utc_ms))
    }

    /// Joins the viewer and reads the raw origin playlist once the
    /// first segments landed, with the run id of the origin that
    /// produced it so served segment URLs bind to that run. A
    /// timeout leaves a fresh viewer again.
    async fn watch_raw_playlist(self: &Arc<Self>, facts: &TvWatchFacts<'_>) -> Result<(u64, String), TvWatchError> {
        self.prune_viewers(facts.viewer_ttl).await;
        let (runtime, candidate_id, offset_ms, start_utc_ms) = self.ensure_runtime(facts).await?;
        let (inserted, _joined) = self
            .join_viewer(&runtime, facts.session_token, &candidate_id, offset_ms, start_utc_ms, facts.viewer_ttl, false)
            .await?;
        // A cancel while waiting for records must release a
        // viewer this request inserted; the timeout branches
        // below leave explicitly and disarm.
        let mut fresh_guard = FreshViewerGuard {
            channel: Arc::downgrade(self),
            session_token: facts.session_token.to_string(),
            armed: inserted,
            handle: tokio::runtime::Handle::try_current().ok(),
        };

        // The origin of the current runtime: a boundary rebuild may
        // have swapped it while this request waited to join.
        let origin = match self.current_runtime().await {
            Some(current) => current.origin(),
            None => runtime.origin(),
        };
        let deadline = tokio::time::Instant::now() + facts.wait;
        if !origin.wait_records(TV_MIN_SEGMENTS, deadline).await {
            if inserted {
                self.leave_viewer(facts.session_token).await;
                fresh_guard.armed = false;
            }
            return Err(TvWatchError::Timeout);
        }
        let (run_id, _generation, text) = origin.playlist_with_run_id().await;
        let Some(text) = text else {
            if inserted {
                self.leave_viewer(facts.session_token).await;
                fresh_guard.armed = false;
            }
            return Err(TvWatchError::Timeout);
        };
        fresh_guard.armed = false;
        Ok((run_id, text))
    }

    /// Opens one viewer session on the channel over an already
    /// resolved catalog: ensures the playout, builds the runtime
    /// lazily, joins the viewer to the encoder supervisor
    /// (singleflight start), waits for the first segments, and
    /// answers the rewritten media playlist.
    async fn watch_on_entries(
        self: &Arc<Self>,
        app_state: &Arc<AppState>,
        facts: &TvWatchFacts<'_>,
        target: &TvPlaylistTarget<'_>,
    ) -> Result<String, TvWatchError> {
        let (run_id, text) = self.watch_raw_playlist(facts).await?;
        Ok(rewrite_playlist(&text, run_id, app_state, target, &self.id))
    }

    /// Ends a failed TS join exactly once. The guard record is
    /// cleared and the guard disarmed in the same synchronous step
    /// that hands the release to a detached task, so a cancel
    /// while the release runs neither drops it (the task owns it)
    /// nor repeats it (the disarmed guard stays out).
    async fn release_failed_ts_join(self: &Arc<Self>, guard: &mut TsJoinGuard, session_token: &str) {
        let runtime = guard.runtime.take().filter(|_| guard.subscribed);
        guard.subscribed = false;
        guard.armed = false;
        let channel = Arc::clone(self);
        let token = session_token.to_string();
        let handle = tokio::spawn(async move {
            if let Some(runtime) = runtime {
                runtime.ts_unsubscribe().await;
            }
            channel.release_ts_holder(&token, true).await;
        });
        let _ = handle.await;
    }

    /// Subscribes the remuxer on the joined runtime, retrying on
    /// the replacement when a boundary handoff retired it. The
    /// subscribe runs without the handoff gate: holding the gate
    /// across it blocks every other watch and boundary for the
    /// whole subscribe, and a subscribe parked on a retired
    /// runtime strands the handoff behind it. A successful
    /// subscribe instead verifies under the gate that its runtime
    /// is still current; one that landed on a retired runtime
    /// unsubscribes there and retries on the replacement, like a
    /// subscribe that saw the retired runtime stopped. A
    /// successful subscribe records itself on the guard before
    /// the next await, so a cancel after it drops the remuxer
    /// subscription with the holder.
    async fn ts_subscribe_joined(
        self: &Arc<Self>,
        guard: &mut TsJoinGuard,
        joined: Arc<dyn TvRuntime>,
        candidate_id: &str,
        offset_ms: u64,
        session_token: &str,
    ) -> Result<Arc<dyn TvRuntime>, TvWatchError> {
        let mut target = joined;
        let mut attempts = 0;
        loop {
            match target.ts_subscribe(candidate_id, offset_ms).await {
                Ok(()) => {
                    // Record the counted subscription on the guard
                    // before the next await: a cancel while
                    // waiting for the gate must still drop it via
                    // the guard instead of leaking the count.
                    guard.subscribed = true;
                    guard.runtime = Some(Arc::clone(&target));
                    #[cfg(test)]
                    {
                        let gate = self.inner.lock().await.ts_validation_gate.clone();
                        if let Some(gate) = gate {
                            gate.pass_once().await;
                        }
                    }
                    let (current, stopped_now) = {
                        let _gate = self.handoff_gate.lock().await;
                        let inner = self.inner.lock().await;
                        (inner.runtime.clone(), inner.stopped)
                    };
                    if stopped_now {
                        self.release_failed_ts_join(guard, session_token).await;
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match current {
                        Some(current) if Arc::ptr_eq(&current, &target) => {
                            guard.subscribed = true;
                            guard.runtime = Some(Arc::clone(&target));
                            return Ok(target);
                        }
                        Some(current) => {
                            if attempts >= 3 {
                                self.release_failed_ts_join(guard, session_token).await;
                                return Err(TvWatchError::Unavailable(
                                    "tv pipeline boundary handoff in progress".to_string(),
                                ));
                            }
                            target.ts_unsubscribe().await;
                            // The retired subscription is dropped;
                            // clear its record before the next await
                            // so a cancel during the retry cannot
                            // unsubscribe the old runtime again.
                            guard.subscribed = false;
                            guard.runtime = None;
                            attempts += 1;
                            target = current;
                        }
                        None => {
                            self.release_failed_ts_join(guard, session_token).await;
                            return Err(TvWatchError::UnknownChannel);
                        }
                    }
                }
                Err(SupervisorError::Stopped) if attempts < 3 => {
                    attempts += 1;
                    let (current, stopped_now) = {
                        let inner = self.inner.lock().await;
                        (inner.runtime.clone(), inner.stopped)
                    };
                    if stopped_now {
                        self.release_failed_ts_join(guard, session_token).await;
                        return Err(TvWatchError::UnknownChannel);
                    }
                    match current {
                        Some(current) if !Arc::ptr_eq(&current, &target) => {
                            target = current;
                        }
                        _ => {
                            self.release_failed_ts_join(guard, session_token).await;
                            return Err(TvWatchError::UnknownChannel);
                        }
                    }
                }
                Err(error) => {
                    let error = watch_error(error);
                    self.release_failed_ts_join(guard, session_token).await;
                    return Err(error);
                }
            }
        }
    }

    /// Opens one TS viewer on the channel over an already resolved
    /// catalog: ensures the runtime, joins the viewer to the
    /// encoder supervisor (the encoder stays up while TS viewers
    /// exist), subscribes to the remuxer supervisor, and joins the
    /// fan-out with the TS lead. A remuxer failure after a fresh
    /// viewer join leaves the viewer again at once.
    #[allow(clippy::too_many_lines)]
    async fn watch_ts_on_entries(self: &Arc<Self>, facts: &TvWatchFacts<'_>) -> Result<TvTsListener, TvWatchError> {
        self.prune_viewers(facts.viewer_ttl).await;
        let (runtime, candidate_id, offset_ms, start_utc_ms) = self.ensure_runtime(facts).await?;
        let (inserted, joined) = self
            .join_viewer(&runtime, facts.session_token, &candidate_id, offset_ms, start_utc_ms, facts.viewer_ttl, true)
            .await?;

        #[cfg(test)]
        {
            let gate = self.inner.lock().await.ts_join_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }

        // Register the TS holder before subscribing to the remuxer,
        // merging the inserted flag across concurrent streams of
        // one session, so an HLS join during the subscribe sees the
        // holder and the last drop releases the right owner. An HLS
        // join landing between the TS join and this registration
        // marked the viewer entry, so the stale inserted flag does
        // not claim ownership of a live HLS viewer here. The
        // pending count keeps this startup's encoder subscription
        // past the viewer TTL until it transfers to the listener.
        let stopped = {
            let mut inner = self.inner.lock().await;
            if let Some(viewer) = inner.viewers.get_mut(facts.session_token) {
                viewer.pending_ts = viewer.pending_ts.saturating_add(1);
            }
            if inner.stopped {
                true
            } else {
                let hls_joined = inner.viewers.get(facts.session_token).is_some_and(|viewer| viewer.hls_joined);
                let owns_viewer = inserted && !hls_joined;
                match inner.ts_holders.get_mut(facts.session_token) {
                    Some((holders, inserted_viewer)) => {
                        *holders += 1;
                        *inserted_viewer |= owns_viewer;
                    }
                    None => {
                        inner.ts_holders.insert(facts.session_token.to_string(), (1, owns_viewer));
                    }
                }
                false
            }
        };
        if stopped {
            // Detached like the failed-join release: a cancel
            // during the holder release must not strand the count
            // this registration just added.
            let channel = Arc::clone(self);
            let token = facts.session_token.to_string();
            let handle = tokio::spawn(async move {
                channel.release_ts_holder(&token, true).await;
            });
            let _ = handle.await;
            return Err(TvWatchError::UnknownChannel);
        }
        let mut guard = TsJoinGuard {
            channel: Arc::downgrade(self),
            runtime: None,
            session_token: facts.session_token.to_string(),
            subscribed: false,
            armed: true,
            handle: tokio::runtime::Handle::try_current().ok(),
        };
        let mut target =
            self.ts_subscribe_joined(&mut guard, joined, &candidate_id, offset_ms, facts.session_token).await?;
        // Transfer the subscription to the listener: the pending
        // count drops and the idle clock restarts, so the TTL timer
        // only expires a listener that stays silent from here on.
        #[cfg(test)]
        {
            let gate = self.inner.lock().await.ts_transfer_gate.clone();
            if let Some(gate) = gate {
                gate.pass_once().await;
            }
        }
        // Attach the fan-out reader under the handoff gate with
        // the runtime identity rechecked in the same step: a
        // boundary swap between the subscribe validation and the
        // attach must not hand back a reader of the retired
        // runtime. A changed runtime releases the old
        // subscription and retries the subscribe on the
        // replacement (remuxer startup stays outside the gate).
        let mut attach_attempts = 0u32;
        let reader = loop {
            let (attached, current, _stopped_now) = {
                let _gate = self.handoff_gate.lock().await;
                let mut inner = self.inner.lock().await;
                if inner.stopped {
                    (None, None, true)
                } else if inner.runtime.as_ref().is_some_and(|current| Arc::ptr_eq(current, &target)) {
                    if let Some(viewer) = inner.viewers.get_mut(facts.session_token) {
                        viewer.pending_ts = viewer.pending_ts.saturating_sub(1);
                        viewer.last_seen = tokio::time::Instant::now();
                    }
                    (Some(target.ts_fanout().subscribe(tuliprox_channels::TS_LEAD_CHUNKS)), None, false)
                } else {
                    (None, inner.runtime.clone(), false)
                }
            };
            if let Some(reader) = attached {
                break reader;
            }
            let Some(current) = current else {
                self.release_failed_ts_join(&mut guard, facts.session_token).await;
                return Err(TvWatchError::UnknownChannel);
            };
            if attach_attempts >= 3 {
                self.release_failed_ts_join(&mut guard, facts.session_token).await;
                return Err(TvWatchError::Unavailable("tv pipeline boundary handoff in progress".to_string()));
            }
            target.ts_unsubscribe().await;
            // Clear the retired record before the retry subscribe:
            // a cancel there must not unsubscribe it a second time.
            guard.subscribed = false;
            guard.runtime = None;
            attach_attempts += 1;
            target =
                self.ts_subscribe_joined(&mut guard, current, &candidate_id, offset_ms, facts.session_token).await?;
        };
        guard.armed = false;
        Ok(TvTsListener {
            reader,
            guard: TvTsGuard {
                channel: Arc::downgrade(self),
                runtime: target,
                session_token: facts.session_token.to_string(),
                session_owner: None,
                handle: tokio::runtime::Handle::try_current().ok(),
            },
            last_session_touch: tokio::time::Instant::now(),
        })
    }

    /// Applies a changed channel configuration. Nothing restarts
    /// here: the next item boundary swaps in a new pipeline with
    /// the new settings, and a watch after an idle stop rebuilds
    /// immediately when the pipeline is not running.
    async fn apply_config(&self, config: TvChannelConfig) {
        let mut inner = self.inner.lock().await;
        if inner.channel == config {
            return;
        }
        inner.channel = config;
        inner.pending_rebuild = true;
        inner.pending_playout = true;
        inner.config_generation = inner.config_generation.saturating_add(1);
    }

    /// Re-resolves the shared schedule facts from the live catalog
    /// so a boundary rebuild sees the current channel config, not
    /// the facts of the config it replaces. A config change landing
    /// during the catalog load leaves the facts untouched.
    async fn refresh_schedule_facts(&self) {
        let Some(state) = self.app_state() else {
            return;
        };
        let (channel, generation) = {
            let inner = self.inner.lock().await;
            if inner.stopped {
                return;
            }
            (inner.channel.clone(), inner.config_generation)
        };
        let Some(input) = state.app_config.get_input_by_name(&self.input_name) else {
            return;
        };
        // The fence compares the recorded selection against the
        // selection the catalog was loaded under, never against a
        // snapshot from before the load.
        let (entries, videos, directories) = state.tv.catalog_with_videos(&state, &input).await;
        let facts = self.resolve_schedule_facts(&channel, &entries);
        let inner = self.inner.lock().await;
        if inner.stopped || inner.config_generation != generation || inner.directories != directories {
            return;
        }
        {
            let mut slot = inner.shared_videos.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Arc::clone(&videos);
        }
        let mut slot = inner.shared_schedule.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = facts;
    }

    /// Tracks the configured storage directory. A change marks the
    /// channel for a runtime rebuild so the next boundary (or watch
    /// on an idle pipeline) builds the runtime under the new root,
    /// and dirties the playout snapshot so the next boundary save
    /// carries the checkpoint to the new root before the encoder
    /// starts there.
    async fn note_storage_dir(&self, storage_dir: &str) {
        let mut inner = self.inner.lock().await;
        if !inner.storage_dir.is_empty() && inner.storage_dir != storage_dir {
            inner.pending_rebuild = true;
            if let Some(shared) = inner.playout.as_ref() {
                shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).mark_dirty();
            }
        }
        inner.storage_dir = storage_dir.to_string();
    }

    /// Tracks the input directory selection. A change invalidates
    /// the playout (and fences in-flight builds over the old
    /// catalog) so the next watch rebuilds schedule and
    /// collections from the new selection; an unchanged selection
    /// keeps the fast path.
    async fn note_directories(&self, directories: &[String]) {
        let mut inner = self.inner.lock().await;
        if inner.directories != directories {
            inner.directories = directories.to_vec();
            inner.pending_playout = true;
            inner.config_generation = inner.config_generation.saturating_add(1);
        }
    }

    /// Item boundary hook. A pending rebuild swaps in a new
    /// pipeline instance with the new settings at exactly this
    /// boundary, keeping the playout position; one subscription
    /// on the new runtime stands in for the connected viewers,
    /// whose sessions stay in the viewer map. Without a pending
    /// rebuild the hook delegates to the supervisor unchanged.
    pub async fn on_item_boundary_for(
        self: &Arc<Self>,
        runtime_generation: u64,
        candidate_id: &str,
        offset_ms: u64,
    ) -> Result<(), SupervisorError> {
        self.on_item_boundary_for_at(runtime_generation, candidate_id, offset_ms, None).await
    }

    pub async fn on_item_boundary_for_at(
        self: &Arc<Self>,
        runtime_generation: u64,
        candidate_id: &str,
        offset_ms: u64,
        start_utc_ms: Option<u64>,
    ) -> Result<(), SupervisorError> {
        if self.inner.lock().await.pending_playout {
            self.refresh_schedule_facts().await;
        }
        let (runtime, pending, save_info) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            if inner.runtime_generation != runtime_generation {
                return Ok(());
            }
            // A schedule edit applies at this boundary even when no
            // new watch arrives; the save path below persists it.
            if inner.pending_playout {
                apply_pending_playout_edit(&mut inner, &self.id);
            }
            let save_info = playout_save_info(&inner);
            (inner.runtime.clone(), inner.pending_rebuild, save_info)
        };
        if let Some((shared, storage_dir, gen, data)) = save_info {
            let directory = Self::playout_directory(&storage_dir);
            let file_name = self.playout_file_name();
            self.save_playout_file(&directory, &file_name, &shared, gen, &data).await;
        }
        let Some(runtime) = runtime else { return Ok(()) };
        if !pending {
            return runtime.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await;
        }
        let running = runtime.is_running().await;
        // Hold the gate from the swap until the fresh runtime
        // started: no viewer subscribes to it while the old runtime
        // still stops and removes the shared segment directory.
        let gate = self.handoff_gate.lock().await;
        let outcome = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(SupervisorError::Stopped);
            }
            if inner.runtime_generation != runtime_generation {
                return Ok(());
            }
            // Read limiter and storage root under the gate lock, so a
            // root noted while this task waited applies to the build
            // instead of being overwritten by the stale snapshot.
            let limiter = inner.limiter.clone().unwrap_or_else(|| TranscodeLimiter::new(0));
            let storage_dir = inner.storage_dir.clone();
            let still_current = inner.runtime.as_ref().is_some_and(|current| std::sync::Arc::ptr_eq(current, &runtime));
            if still_current {
                // Freeze the old supervisor before sampling, so a joining
                // viewer either counts here or retries on the new runtime.
                runtime.mark_stopped().await;
                let surviving = runtime.subscriber_count().await;
                let keep_running = inner.channel.idle == TvIdle::KeepRunning;
                let should_start = surviving > 0 || (running && keep_running);
                let generation = inner.runtime_generation.saturating_add(1);
                let built =
                    Self::build_runtime_for(&Arc::downgrade(self), &self.id, &inner, limiter, &storage_dir, generation);
                if surviving > 0 {
                    built.seed_subscribers(surviving).await;
                }
                inner.runtime = Some(Arc::clone(&built));
                inner.runtime_generation = generation;
                inner.pending_rebuild = false;
                BoundarySwapOutcome::Swap(built, should_start)
            } else {
                BoundarySwapOutcome::Delegate(inner.runtime.clone())
            }
        };
        let (fresh, should_start) = match outcome {
            BoundarySwapOutcome::Delegate(current) => {
                drop(gate);
                return match current {
                    Some(current) => current.on_item_boundary_at(candidate_id, offset_ms, start_utc_ms).await,
                    None => Ok(()),
                };
            }
            BoundarySwapOutcome::Swap(fresh, should_start) => (fresh, should_start),
        };
        runtime.stop().await;
        if should_start {
            fresh.start_boundary_at(candidate_id, offset_ms, start_utc_ms).await?;
        }
        Ok(())
    }

    /// Stops the pipeline for good, refuses later watches, and
    /// removes the channel segment directory.
    pub async fn stop(&self, storage_dir: &str) {
        let old_storage_dir = {
            let mut inner = self.inner.lock().await;
            inner.stopped = true;
            inner.viewers.clear();
            inner.ts_holders.clear();
            inner.storage_dir.clone()
        };
        // Wait out an in-flight boundary handoff before the final
        // stop and directory removal: the handoff holds the gate
        // from its swap until the fresh runtime started, so no
        // live writer remains below the channel directory.
        let _gate = self.handoff_gate.lock().await;
        let runtime = {
            let mut inner = self.inner.lock().await;
            inner.runtime_generation = inner.runtime_generation.saturating_add(1);
            inner.runtime.take()
        };
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
        let dir = tv_channel_dir(Path::new(storage_dir), &self.id);
        if let Err(err) = remove_channel_dir(&dir).await {
            warn!("tv channel {} dir cleanup failed {}: {err}", self.id, dir.display());
        }
        if !old_storage_dir.is_empty() && old_storage_dir != storage_dir {
            let old_dir = tv_channel_dir(Path::new(&old_storage_dir), &self.id);
            if let Err(err) = remove_channel_dir(&old_dir).await {
                warn!("tv channel {} dir cleanup failed {}: {err}", self.id, old_dir.display());
            }
        }
    }

    /// Deletes the persisted playout file of a removed channel, in
    /// the current storage directory and in the one the channel
    /// last ran under, so a re-created channel starts fresh.
    async fn remove_playout_file(&self, storage_dir: &str) {
        let mut dirs: Vec<String> = Vec::new();
        if !storage_dir.is_empty() {
            dirs.push(storage_dir.to_string());
        }
        {
            let inner = self.inner.lock().await;
            if !inner.storage_dir.is_empty() && !dirs.iter().any(|dir| dir == &inner.storage_dir) {
                dirs.push(inner.storage_dir.clone());
            }
        }
        let _gate = self.playout_file_gate.lock().await;
        for dir in dirs {
            let path = Self::playout_directory(&dir).join(self.playout_file_name());
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => warn!("tv channel {} playout removal failed {}: {err}", self.id, path.display()),
            }
        }
    }

    async fn wait_and_read_preview_playlist(
        self: &Arc<Self>,
        facts: &TvWatchFacts<'_>,
        segment_base_url: &str,
        preview_token: &str,
    ) -> Result<String, TvWatchError> {
        let (run_id, text) = self.watch_raw_playlist(facts).await?;
        Ok(rewrite_preview_playlist(&text, run_id, segment_base_url, preview_token))
    }

    /// Ensures the playout is populated and returns a live status snapshot.
    pub async fn status_snapshot(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        now: u64,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> TvChannelStatusDto {
        let _ =
            self.ensure_playout(storage_dir, entries, videos, false, expected_generation, expected_directories).await;
        let (name, number, logo, viewers, pending_rebuild, runtime, now_playing) = {
            let inner = self.inner.lock().await;
            // Re-read clock after ensure_playout so a freshly built playout is not 1ms ahead of `now`.
            let eval_now = now.max(now_ms());
            let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let now_playing = inner.playout.as_ref().and_then(|playout| {
                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.item_at(eval_now).map(|(item, offset)| TvNowPlayingDto {
                    title: resolve_item_title(item, &videos),
                    kind: map_item_kind(item.kind),
                    start_utc_ms: item.start_utc_ms,
                    duration_ms: item.duration_ms,
                    elapsed_ms: offset.min(item.duration_ms),
                })
            });
            (
                inner.channel.name.to_string(),
                inner.channel.number,
                inner.channel.logo.clone(),
                inner.viewers.len(),
                inner.pending_rebuild,
                inner.runtime.clone(),
                now_playing,
            )
        };
        let (state, error, restart_pending) = if let Some(runtime) = runtime {
            let status = runtime.status().await;
            let origin_ready =
                status.state == SupervisorRuntimeState::Running && !runtime.origin().records().await.is_empty();
            let mapped_state = match status.state {
                SupervisorRuntimeState::Idle => TvChannelRuntimeState::Idle,
                SupervisorRuntimeState::Starting => TvChannelRuntimeState::Starting,
                SupervisorRuntimeState::Running => {
                    if origin_ready {
                        TvChannelRuntimeState::Running
                    } else {
                        TvChannelRuntimeState::Starting
                    }
                }
                SupervisorRuntimeState::Error => TvChannelRuntimeState::Error,
            };
            (mapped_state, status.last_error, pending_rebuild || status.restart_requested)
        } else {
            (TvChannelRuntimeState::Idle, None, pending_rebuild)
        };
        TvChannelStatusDto {
            id: self.id.clone(),
            input_name: self.input_name.to_string(),
            name,
            number,
            logo: logo.as_deref().map(str::to_string),
            state,
            error,
            viewers,
            now_playing,
            restart_pending,
        }
    }

    /// Returns one page of upcoming playout items inside `[now, now + window_hours)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn guide_page(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        now: u64,
        window_hours: u64,
        offset: usize,
        limit: usize,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> TvChannelGuidePageDto {
        self.guide_page_anchored(
            storage_dir,
            entries,
            videos,
            now,
            window_hours,
            offset,
            limit,
            None,
            None,
            expected_generation,
            expected_directories,
        )
        .await
    }

    /// Returns one page of playout items anchored to `anchor_utc_ms` (default `live_now`)
    /// and optionally positioned at the first item with `start_utc_ms >= since_utc_ms`.
    #[allow(clippy::too_many_arguments)]
    pub async fn guide_page_anchored(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        now: u64,
        window_hours: u64,
        offset: usize,
        limit: usize,
        anchor_utc_ms: Option<u64>,
        since_utc_ms: Option<u64>,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> TvChannelGuidePageDto {
        let _ =
            self.ensure_playout(storage_dir, entries, videos, false, expected_generation, expected_directories).await;
        let (live_now, channel_name, time_zone, all_items) = {
            let inner = self.inner.lock().await;
            let live_now = now.max(now_ms());
            let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let items = inner
                .playout
                .as_ref()
                .map(|playout| {
                    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    slice_guide_items(guard.items(), &videos, live_now, anchor_utc_ms, window_hours)
                })
                .unwrap_or_default();
            (live_now, inner.channel.name.to_string(), inner.channel.time_zone.clone(), items)
        };
        paginate_guide_items(
            &self.id,
            channel_name,
            time_zone.as_deref(),
            live_now,
            window_hours,
            offset,
            limit,
            since_utc_ms,
            &all_items,
        )
    }

    /// Rebuilds the playout keeping the current item and restarts any active
    /// runtime (or resets an errored/idle runtime for the next start).
    pub async fn restart(
        self: &Arc<Self>,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        limiter: TranscodeLimiter,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> Result<(), TvWatchError> {
        let generation = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            // A restart or config change since the catalog fetch
            // superseded this snapshot: installing it would undo
            // the newer rebuild, so report success without acting.
            if inner.config_generation != expected_generation || inner.directories != expected_directories {
                return Ok(());
            }
            inner.limiter = Some(limiter.clone());
            inner.storage_dir = storage_dir.to_string();
            // Fence every playout build in flight with an older
            // catalog snapshot: it must not overwrite this restart.
            inner.config_generation = inner.config_generation.saturating_add(1);
            inner.config_generation
        };
        let position = self.ensure_playout(storage_dir, entries, videos, true, generation, expected_directories).await;
        // Hold the gate from the swap until the fresh runtime
        // started, like the boundary handoff. The owned guard
        // moves into the detached handoff below, so cancelling
        // this restart cannot release it while the handoff runs.
        let gate = Arc::clone(&self.handoff_gate).lock_owned().await;
        let (old_runtime, fresh, should_start, position) = {
            let mut inner = self.inner.lock().await;
            if inner.stopped {
                return Err(TvWatchError::UnknownChannel);
            }
            // A restart or config change landed while this
            // restart built its playout: the build came back
            // fenced, so swapping now would undo the newer
            // state. Report success without acting, like the
            // entry fence above.
            if inner.config_generation != generation || inner.directories != expected_directories {
                return Ok(());
            }
            inner.pending_rebuild = false;
            // The replacement runtime is installed under the same lock
            // that retires the old one, and the old supervisor is frozen
            // before sampling: a viewer leaving or joining meanwhile
            // either counts in the sample or acts on the replacement.
            let old_runtime = inner.runtime.take();
            let (running, surviving) = match old_runtime.as_ref() {
                Some(old) => {
                    let running = old.is_running().await;
                    old.mark_stopped().await;
                    (running, old.subscriber_count().await)
                }
                None => (false, 0),
            };
            let keep_running = inner.channel.idle == TvIdle::KeepRunning;
            let should_start = position.is_some() && (surviving > 0 || (running && keep_running));
            let generation = inner.runtime_generation.saturating_add(1);
            inner.runtime_generation = generation;
            let fresh = if old_runtime.is_some() {
                let built = Self::build_runtime_for(
                    &Arc::downgrade(self),
                    &self.id,
                    &inner,
                    limiter.clone(),
                    storage_dir,
                    generation,
                );
                if surviving > 0 {
                    built.seed_subscribers(surviving).await;
                }
                inner.runtime = Some(Arc::clone(&built));
                Some(built)
            } else {
                None
            };
            (old_runtime, fresh, should_start, position)
        };
        // The old stop and the fresh start run detached: this restart
        // future belongs to the admin request, and cancelling it must
        // not orphan the old encoder in the shared segment directory
        // or leave the exposed fresh runtime unstarted.
        let handle = tokio::spawn(async move {
            let _gate = gate;
            if let Some(old) = old_runtime.as_ref() {
                old.stop().await;
            }
            if let (true, Some(fresh), Some((candidate_id, offset_ms, start_utc_ms))) = (should_start, fresh, position)
            {
                fresh.start_boundary_at(&candidate_id, offset_ms, start_utc_ms).await?;
            }
            Ok::<(), SupervisorError>(())
        });
        // A completed handoff reports its start failure to the caller;
        // a cancelled restart leaves the detached task to finish it.
        // A panicked handoff never started the fresh runtime, so it
        // reports unavailable instead of success.
        match handle.await {
            Ok(result) => result.map_err(watch_error),
            Err(_) => Err(TvWatchError::Unavailable("tv pipeline restart handoff failed".to_string())),
        }
    }
}

/// The channels of the loaded sources, keyed by stable channel
/// id. Carries the input directory selection so a selection
/// change invalidates the channel playout in sync.
fn desired_channels(state: &AppState) -> HashMap<String, (Arc<str>, TvChannelConfig, Vec<String>)> {
    let sources = state.app_config.sources.load();
    let mut desired = HashMap::new();
    for input in &sources.inputs {
        if !input.input_type.is_tv_channel() || !input.enabled {
            continue;
        }
        if let Some(tv) = input.channels.as_ref() {
            let directories: Vec<String> = input.directories.iter().map(std::string::ToString::to_string).collect();
            for channel in &tv.channels {
                let id = shared::model::tv_channel_id(&input.name, &channel.name);
                desired.insert(id, (Arc::clone(&input.name), channel.clone(), directories.clone()));
            }
        }
    }
    desired
}

/// Whether an active runtime origin directory sits under the
/// storage root (origin dirs are `<root>/channels/tv/<key>`).
fn origin_dir_is_under(dir: &Path, storage_dir: &str) -> bool {
    dir.ancestors().nth(3).is_some_and(|root| root == Path::new(storage_dir))
}

fn tv_permits(config: &Config) -> usize {
    config.library.as_ref().map_or_else(
        || usize::from(default_max_channel_transcodes()),
        |library| usize::from(library.max_channel_transcodes),
    )
}

/// One catalog snapshot: entries, their video map, and the
/// directory selection the snapshot was loaded under. Callers
/// fence installs against that selection, so a reload under a
/// changed selection never installs under the previous one.
type CatalogVideos = (Arc<Vec<TvCatalogEntry>>, Arc<HashMap<String, TvVideoInfo>>, Vec<String>);

/// Cache identity of one catalog snapshot: the input name plus
/// its directory selection. A selection change under the same
/// name must never hit the previous selection's snapshot.
type CatalogKey = (String, Vec<String>);

fn catalog_key(input: &crate::model::ConfigInput) -> CatalogKey {
    (input.name.to_string(), input.directories.iter().map(std::string::ToString::to_string).collect())
}

type CatalogCache =
    HashMap<CatalogKey, (tokio::time::Instant, Arc<Vec<TvCatalogEntry>>, Arc<HashMap<String, TvVideoInfo>>)>;

/// Shared TV state of the server: the channel registry, the global
/// transcode limiter, and per-input catalog snapshots.
pub struct TvRegistry {
    channels: Mutex<HashMap<String, Arc<TvChannel>>>,
    limiter: Mutex<TranscodeLimiter>,
    /// Per-input catalog snapshots. A snapshot stays resident for
    /// `CATALOG_TTL` after it is stored; the expiry timer armed at
    /// store time drops it then. Invalidation and shutdown clear
    /// every snapshot at once.
    catalogs: Arc<Mutex<CatalogCache>>,
    /// Bumped by every invalidation. A scan that started before
    /// the bump never repopulates the cache afterwards. The
    /// counter itself stays resident for the registry lifetime.
    catalog_generation: Arc<Mutex<u64>>,
    /// Serializes sync against shutdown so a reload landing during
    /// teardown cannot re-register drained channels.
    lifecycle_lock: Mutex<()>,
    shut_down: std::sync::atomic::AtomicBool,
    /// Published storage root: the root watches and restarts place
    /// writers below. A sync publishes a changed root only after
    /// cleaning its stale channel directories, so cleanup can
    /// never delete segments of a writer live under the new root.
    storage_dir: Mutex<String>,
}

impl TvRegistry {
    pub fn new(permits: usize) -> Self {
        Self {
            channels: Mutex::new(HashMap::new()),
            limiter: Mutex::new(TranscodeLimiter::new(permits)),
            catalogs: Arc::new(Mutex::new(HashMap::new())),
            catalog_generation: Arc::new(Mutex::new(0)),
            lifecycle_lock: Mutex::new(()),
            shut_down: std::sync::atomic::AtomicBool::new(false),
            storage_dir: Mutex::new(String::new()),
        }
    }

    pub fn from_config(config: &Config) -> Self {
        let registry = Self::new(tv_permits(config));
        if let Ok(mut published) = registry.storage_dir.try_lock() {
            published.clone_from(&config.storage_dir);
        }
        registry
    }

    /// Releases idle channels until the token cancels.
    pub(crate) fn spawn_idle_sweep(self: &Arc<Self>, cancel_token: &tokio_util::sync::CancellationToken) {
        let registry = Arc::clone(self);
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(IDLE_SWEEP_INTERVAL);
            loop {
                tokio::select! {
                    () = cancel_token.cancelled() => break,
                    _ = interval.tick() => {
                        let channels: Vec<Arc<TvChannel>> = registry.channels.lock().await.values().cloned().collect();
                        for channel in channels {
                            channel.release_idle().await;
                        }
                    }
                }
            }
        });
    }

    async fn limiter(&self) -> TranscodeLimiter { self.limiter.lock().await.clone() }

    /// The storage root placements use: the registry-published
    /// root, or the config root before the first sync publishes
    /// one. A config change alone never moves placement, so a
    /// sync cleanup of the new root hits no live writer.
    async fn placement_storage_dir(&self, state: &AppState) -> String {
        let published = self.storage_dir.lock().await;
        if published.is_empty() {
            state.app_config.config.load().storage_dir.clone()
        } else {
            published.clone()
        }
    }

    /// The video catalog one input sees, refreshed outside its
    /// TTL. A disabled or unreadable library reads as an empty
    /// catalog: every channel then plays the error slate.
    pub async fn catalog(&self, state: &AppState, input: &crate::model::ConfigInput) -> Arc<Vec<TvCatalogEntry>> {
        self.catalog_with_videos(state, input).await.0
    }

    /// The catalog snapshot together with its video map. The map is
    /// built once per catalog load, so a poll against an unchanged
    /// snapshot installs the same Arc instead of cloning every entry.
    pub async fn catalog_with_videos(&self, state: &AppState, input: &crate::model::ConfigInput) -> CatalogVideos {
        let mut reloaded: Option<Arc<crate::model::ConfigInput>> = None;
        loop {
            let effective: &crate::model::ConfigInput = reloaded.as_deref().unwrap_or(input);
            let key = catalog_key(effective);
            {
                let cached = self.catalogs.lock().await;
                if let Some((at, entries, videos)) = cached.get(&key) {
                    if at.elapsed() < CATALOG_TTL {
                        return (Arc::clone(entries), Arc::clone(videos), key.1.clone());
                    }
                }
            }
            let generation = *self.catalog_generation.lock().await;
            let loaded = load_tv_catalog(&state.app_config, effective).await.unwrap_or_default();
            let entries = Arc::new(loaded);
            let videos = Arc::new(video_infos(&entries));
            let directories = key.1.clone();
            if self.store_catalog_if_current(generation, key, Arc::clone(&entries), Arc::clone(&videos)).await {
                return (entries, videos, directories);
            }
            // The scan lost its generation fence, so the input
            // selection may have changed under it: reload the
            // current input instead of rescanning the stale one
            // into the cache under the new generation.
            if let Some(current) = state.app_config.get_input_by_name(&input.name) {
                reloaded = Some(current);
            }
        }
    }

    async fn store_catalog_if_current(
        &self,
        generation: u64,
        key: CatalogKey,
        entries: Arc<Vec<TvCatalogEntry>>,
        videos: Arc<HashMap<String, TvVideoInfo>>,
    ) -> bool {
        let current = self.catalog_generation.lock().await;
        if *current != generation {
            return false;
        }
        let stored_at = tokio::time::Instant::now();
        {
            let mut catalogs = self.catalogs.lock().await;
            catalogs.retain(|_, (at, _, _)| at.elapsed() < CATALOG_TTL);
            catalogs.insert(key.clone(), (stored_at, entries, videos));
        }
        drop(current);
        // Arm the TTL expiry at store time: an idle server must
        // not hold catalog snapshots between watches, and no later
        // call is guaranteed to run the expiry check. The timer
        // drops only the snapshot it was armed for, fenced on the
        // generation and the store instant, so a newer snapshot
        // under the same key keeps its own timer.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let catalogs = Arc::clone(&self.catalogs);
            let catalog_generation = Arc::clone(&self.catalog_generation);
            handle.spawn(async move {
                tokio::time::sleep_until(stored_at + CATALOG_TTL).await;
                if *catalog_generation.lock().await != generation {
                    return;
                }
                let mut catalogs = catalogs.lock().await;
                if catalogs.get(&key).is_some_and(|(at, _, _)| *at == stored_at) {
                    catalogs.remove(&key);
                }
            });
        }
        true
    }

    /// Drops the cached catalog snapshots so the next watch
    /// re-reads the scanned library. In-flight scans started
    /// earlier lose their store fence and rescan.
    pub async fn invalidate_catalogs(&self) {
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        self.catalogs.lock().await.clear();
    }

    /// Points every channel at the live app state so boundary
    /// rebuilds can re-resolve schedule facts after an edit.
    /// Owners holding the `Arc<AppState>` call this after `sync`.
    pub async fn bind_app_state(&self, state: &Arc<AppState>) {
        let channels: Vec<Arc<TvChannel>> = self.channels.lock().await.values().cloned().collect();
        for channel in channels {
            channel.set_app_state(Arc::downgrade(state));
        }
    }

    pub async fn channel(&self, channel_id: &str) -> Option<Arc<TvChannel>> {
        self.channels.lock().await.get(channel_id).cloned()
    }

    pub async fn channel_count(&self) -> usize { self.channels.lock().await.len() }

    /// Applies the loaded sources: removed channels stop and clean
    /// their directory, changed channels keep their pipeline and
    /// restart at the next item boundary, new channels register
    /// without starting anything.
    /// Stops every registered channel so encoders and remuxers reap
    /// and segment directories are removed before the server exits.
    pub async fn shutdown(&self, storage_dir: &str) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.shut_down.store(true, std::sync::atomic::Ordering::SeqCst);
        {
            let mut generation = self.catalog_generation.lock().await;
            *generation = generation.saturating_add(1);
        }
        self.catalogs.lock().await.clear();
        let channels: Vec<Arc<TvChannel>> = {
            let mut channels = self.channels.lock().await;
            channels.drain().map(|(_, channel)| channel).collect()
        };
        futures::future::join_all(channels.iter().map(|channel| channel.stop(storage_dir))).await;
    }

    pub async fn sync(&self, state: &AppState) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        if self.shut_down.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let desired = desired_channels(state);
        let permits = tv_permits(&state.app_config.config.load());
        {
            let limiter = self.limiter.lock().await;
            if limiter.permits() != permits {
                limiter.set_permits(permits);
            }
        }
        self.invalidate_catalogs().await;
        let storage_dir = state.app_config.config.load().storage_dir.clone();
        // Roots an active encoder still writes under. Publishing
        // a new root does not move a running encoder out of the
        // old one until its next item boundary, so changing the
        // root back before that boundary must not clean the root
        // the writer never left.
        let live_roots: Vec<PathBuf> = {
            let channels = self.channels.lock().await;
            let mut roots = Vec::new();
            for channel in channels.values() {
                let runtime = channel.inner.lock().await.runtime.clone();
                if let Some(runtime) = runtime {
                    let status = runtime.status().await;
                    if matches!(status.state, SupervisorRuntimeState::Running | SupervisorRuntimeState::Starting) {
                        roots.push(runtime.origin().dir().to_path_buf());
                    }
                }
            }
            roots
        };
        let target_is_live = live_roots.iter().any(|dir| origin_dir_is_under(dir, &storage_dir));
        // A changed storage root starts clean like a boot: stale
        // segment directories of an earlier run under the new root
        // would otherwise survive until the next restart. The new
        // root publishes only after this clean: placements keep
        // using the old root until then, so the clean hits no
        // active writer. A root a live writer still occupies is
        // skipped instead of deleting its segment directory.
        {
            let mut tracked = self.storage_dir.lock().await;
            if !tracked.is_empty() && *tracked != storage_dir && !target_is_live {
                if let Err(err) = clean_tv_channel_dirs(Path::new(&storage_dir)).await {
                    warn!("TV channel dir cleanup after storage_dir change failed: {err}");
                }
            }
            tracked.clone_from(&storage_dir);
        }
        let mut channels = self.channels.lock().await;
        let mut removed: Vec<Arc<TvChannel>> = Vec::new();
        channels.retain(|id, channel| {
            if desired.contains_key(id) {
                true
            } else {
                removed.push(Arc::clone(channel));
                false
            }
        });
        drop(channels);
        // Stop removed channels together: one pipeline stuck in its
        // stop must not hold the remaining stops (and a reload under
        // the save lock) behind its full timeout each.
        futures::future::join_all(removed.iter().map(|channel| channel.stop(&storage_dir))).await;
        futures::future::join_all(removed.iter().map(|channel| channel.remove_playout_file(&storage_dir))).await;
        let mut channels = self.channels.lock().await;
        for (id, (input_name, config, directories)) in desired {
            if let Some(existing) = channels.get(&id) {
                let existing = Arc::clone(existing);
                drop(channels);
                existing.apply_config(config).await;
                existing.note_directories(&directories).await;
                existing.note_storage_dir(&storage_dir).await;
                channels = self.channels.lock().await;
            } else {
                let channel = TvChannel::new(id.clone(), input_name, config, directories);
                // Without its root a playout is never marked as saved.
                channel.note_storage_dir(&storage_dir).await;
                channels.insert(id, Arc::new(channel));
            }
        }
    }

    /// Opens one viewer session on a channel: resolves the
    /// collection, joins the supervisor (lazy start), waits for
    /// the first segments, and answers the rewritten playlist.
    pub async fn watch(
        &self,
        state: &Arc<AppState>,
        channel_id: &str,
        session_token: &str,
        viewer_ttl: Duration,
        wait: Duration,
        target: &TvPlaylistTarget<'_>,
    ) -> Result<String, TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel
            .watch_on_entries(
                state,
                &TvWatchFacts {
                    entries: &entries,
                    videos,
                    config_generation,
                    directories,
                    limiter,
                    storage_dir: &storage_dir,
                    session_token,
                    viewer_ttl,
                    wait,
                },
                target,
            )
            .await
    }

    /// Opens one TS viewer on a channel: resolves the collection,
    /// joins the viewer session to the encoder, subscribes to the
    /// shared remuxer, and joins its fan-out with the TS lead.
    pub async fn watch_ts(
        &self,
        state: &Arc<AppState>,
        channel_id: &str,
        session_token: &str,
        viewer_ttl: Duration,
    ) -> Result<TvTsListener, TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel
            .watch_ts_on_entries(&TvWatchFacts {
                entries: &entries,
                videos,
                config_generation,
                directories,
                limiter,
                storage_dir: &storage_dir,
                session_token,
                viewer_ttl,
                wait: Duration::ZERO,
            })
            .await
    }

    /// Returns sorted live status snapshots of all registered channels.
    pub async fn channel_statuses(&self, state: &AppState) -> Vec<TvChannelStatusDto> {
        let channels: Vec<Arc<TvChannel>> = {
            let map = self.channels.lock().await;
            map.values().cloned().collect()
        };
        let storage_dir = self.placement_storage_dir(state).await;
        let now = now_ms();
        let mut catalogs: HashMap<String, (CatalogVideos, Arc<Vec<String>>)> = HashMap::new();
        let mut statuses = Vec::with_capacity(channels.len());
        for channel in channels {
            let input_name = channel.input_name().to_string();
            let config_generation = channel.config_generation_snapshot().await;
            let (entries, videos, directories) = if let Some(cached) = catalogs.get(&input_name) {
                (Arc::clone(&cached.0 .0), Arc::clone(&cached.0 .1), Arc::clone(&cached.1))
            } else {
                let loaded = match state.app_config.get_input_by_name(&Arc::from(input_name.as_str())) {
                    Some(input) => {
                        let loaded = self.catalog_with_videos(state, &input).await;
                        let directories = Arc::new(loaded.2.clone());
                        (loaded, directories)
                    }
                    None => (
                        (Arc::new(Vec::new()), Arc::new(HashMap::new()), Vec::new()),
                        Arc::new(channel.recorded_directories().await),
                    ),
                };
                catalogs.insert(
                    input_name,
                    ((Arc::clone(&loaded.0 .0), Arc::clone(&loaded.0 .1), loaded.0 .2.clone()), Arc::clone(&loaded.1)),
                );
                (loaded.0 .0, loaded.0 .1, loaded.1)
            };
            statuses.push(
                channel.status_snapshot(&storage_dir, &entries, &videos, now, config_generation, &directories).await,
            );
        }
        statuses.sort_by(|a, b| {
            a.number
                .unwrap_or(u32::MAX)
                .cmp(&b.number.unwrap_or(u32::MAX))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        statuses
    }

    /// Returns a paged guide timeline for one channel.
    #[allow(clippy::too_many_arguments)]
    pub async fn channel_guide(
        &self,
        state: &AppState,
        channel_id: &str,
        window_hours: u64,
        offset: usize,
        limit: usize,
        anchor_utc_ms: Option<u64>,
        since_utc_ms: Option<u64>,
    ) -> Option<TvChannelGuidePageDto> {
        let channel = self.channel(channel_id).await?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let (entries, videos, directories) = match state.app_config.get_input_by_name(&input_name) {
            Some(input) => {
                let loaded = self.catalog_with_videos(state, &input).await;
                (loaded.0, loaded.1, loaded.2)
            }
            None => (Arc::new(Vec::new()), Arc::new(HashMap::new()), channel.recorded_directories().await),
        };
        let storage_dir = self.placement_storage_dir(state).await;
        Some(
            channel
                .guide_page_anchored(
                    &storage_dir,
                    &entries,
                    &videos,
                    now_ms(),
                    window_hours,
                    offset,
                    limit,
                    anchor_utc_ms,
                    since_utc_ms,
                    config_generation,
                    &directories,
                )
                .await,
        )
    }

    /// Rebuilds playout and restarts a channel pipeline on demand.
    pub async fn restart_channel(&self, state: &AppState, channel_id: &str) -> Result<(), TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        self.invalidate_catalogs().await;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel.restart(&storage_dir, &entries, &videos, limiter, config_generation, &directories).await
    }

    /// Opens an admin preview HLS playlist for a channel without requiring a
    /// target or proxy user.
    #[allow(clippy::too_many_arguments)]
    pub async fn watch_admin_preview(
        &self,
        state: &Arc<AppState>,
        channel_id: &str,
        session_token: &str,
        viewer_ttl: Duration,
        wait: Duration,
        segment_base_url: &str,
        preview_token: &str,
    ) -> Result<String, TvWatchError> {
        let channel = self.channel(channel_id).await.ok_or(TvWatchError::UnknownChannel)?;
        let input_name = Arc::clone(channel.input_name());
        let config_generation = channel.config_generation_snapshot().await;
        let input = state.app_config.get_input_by_name(&input_name).ok_or(TvWatchError::UnknownChannel)?;
        let (entries, videos, directories) = self.catalog_with_videos(state, &input).await;
        let limiter = self.limiter().await;
        let storage_dir = self.placement_storage_dir(state).await;
        channel
            .wait_and_read_preview_playlist(
                &TvWatchFacts {
                    entries: &entries,
                    videos,
                    config_generation,
                    directories,
                    limiter,
                    storage_dir: &storage_dir,
                    session_token,
                    viewer_ttl,
                    wait,
                },
                segment_base_url,
                preview_token,
            )
            .await
    }
}

/// Fake TV pipeline for tests: registers a fixed number of
/// segments into its origin at start, then idles until stopped.
/// No ffmpeg process runs.
/// A one-shot gate for fake pipeline steps: the first caller parks
/// until the test opens the gate, later callers pass at once.
#[cfg(test)]
pub(crate) struct TestGate {
    entered: std::sync::atomic::AtomicBool,
    taken: std::sync::atomic::AtomicBool,
    release: tokio::sync::Notify,
}

#[cfg(test)]
impl TestGate {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: std::sync::atomic::AtomicBool::new(false),
            taken: std::sync::atomic::AtomicBool::new(false),
            release: tokio::sync::Notify::new(),
        })
    }

    async fn pass_once(&self) {
        if !self.taken.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.entered.store(true, std::sync::atomic::Ordering::SeqCst);
            self.release.notified().await;
        }
    }

    fn entered(&self) -> bool { self.entered.load(std::sync::atomic::Ordering::SeqCst) }

    fn open(&self) { self.release.notify_one(); }

    async fn wait_entered(&self) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if self.entered() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("gate was never entered");
    }
}

#[cfg(test)]
pub(crate) struct FakeTvPipeline {
    starts: std::sync::atomic::AtomicUsize,
    stops: std::sync::atomic::AtomicUsize,
    origin: Arc<HlsOrigin>,
    seed_segments: usize,
    fail_saturation: bool,
    width: u32,
    panic_on_start: std::sync::atomic::AtomicBool,
    start_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
}

#[cfg(test)]
impl FakeTvPipeline {
    pub(crate) fn new(origin: Arc<HlsOrigin>, seed_segments: usize, width: u32) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
            origin,
            seed_segments,
            fail_saturation: false,
            width,
            panic_on_start: std::sync::atomic::AtomicBool::new(false),
            start_gate: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn saturating(origin: Arc<HlsOrigin>) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
            origin,
            seed_segments: 0,
            fail_saturation: true,
            width: 1280,
            panic_on_start: std::sync::atomic::AtomicBool::new(false),
            start_gate: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn starts(&self) -> usize { self.starts.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn stops(&self) -> usize { self.stops.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn width(&self) -> u32 { self.width }

    fn set_start_gate(&self, gate: Option<Arc<TestGate>>) {
        *self.start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = gate;
    }

    fn set_panic_on_start(&self, panic: bool) { self.panic_on_start.store(panic, std::sync::atomic::Ordering::SeqCst); }
}

#[cfg(test)]
impl tuliprox_channels::Pipeline for FakeTvPipeline {
    type Handle = ();

    async fn start(
        &self,
        _candidate_id: &str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, tuliprox_channels::PipelineError> {
        assert!(!self.panic_on_start.load(std::sync::atomic::Ordering::SeqCst), "fake pipeline start panic");
        let gate = self.start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(gate) = gate.as_ref() {
            gate.pass_once().await;
        }
        tokio::task::yield_now().await;
        self.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_saturation {
            return Err(tuliprox_channels::PipelineError::new(tuliprox_channels::SATURATED_MESSAGE));
        }
        let dir = self.origin.dir().to_path_buf();
        tokio::fs::create_dir_all(&dir).await.map_err(|err| tuliprox_channels::PipelineError::new(err.to_string()))?;
        for index in 0..self.seed_segments {
            let name = tuliprox_channels::segment_file_name(index as u64);
            tokio::fs::write(dir.join(&name), b"segment-bytes")
                .await
                .map_err(|err| tuliprox_channels::PipelineError::new(err.to_string()))?;
            self.origin.register(tuliprox_channels::SegmentRecord::new(index as u64, 4000, false)).await;
        }
        Ok(())
    }

    async fn stop(&self, _handle: Self::Handle) { self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }
}

/// Fake TS remuxer for tests: seeds fixed aligned chunks at start
/// (chunk i carries marker byte i at offset 4, two packets each),
/// then idles until stopped. No ffmpeg process runs.
#[cfg(test)]
pub(crate) struct FakeTvTsPipeline {
    starts: std::sync::atomic::AtomicUsize,
    fanout: std::sync::Mutex<RingFanout<Bytes>>,
    seed_chunks: usize,
}

#[cfg(test)]
impl FakeTvTsPipeline {
    pub(crate) fn new(seed_chunks: usize) -> Arc<Self> {
        Arc::new(Self {
            starts: std::sync::atomic::AtomicUsize::new(0),
            fanout: std::sync::Mutex::new(RingFanout::new(16)),
            seed_chunks,
        })
    }

    pub(crate) fn starts(&self) -> usize { self.starts.load(std::sync::atomic::Ordering::SeqCst) }

    pub(crate) fn fanout(&self) -> RingFanout<Bytes> {
        self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

#[cfg(test)]
fn fake_ts_chunk(marker: u8) -> Vec<u8> {
    let mut packet = vec![0xFFu8; 188];
    packet[0] = 0x47;
    packet[1] = 0x40;
    packet[2] = 0x00;
    packet[3] = 0x10;
    packet[4] = marker;
    [packet.clone(), packet].concat()
}

#[cfg(test)]
impl tuliprox_channels::Pipeline for FakeTvTsPipeline {
    type Handle = ();

    async fn start(
        &self,
        _candidate_id: &str,
        _offset_ms: u64,
        _start_utc_ms: Option<u64>,
    ) -> Result<Self::Handle, tuliprox_channels::PipelineError> {
        tokio::task::yield_now().await;
        self.starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let fanout = RingFanout::new(16);
        for index in 0..self.seed_chunks {
            #[allow(clippy::cast_possible_truncation)]
            fanout.write(Bytes::from(fake_ts_chunk(index as u8)), None);
        }
        *self.fanout.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = fanout;
        Ok(())
    }

    async fn stop(&self, _handle: Self::Handle) { tokio::task::yield_now().await; }
}

#[cfg(test)]
pub(crate) struct FakeRuntime {
    supervisor: Arc<ChannelSupervisor<FakeTvPipeline>>,
    pipeline: Arc<FakeTvPipeline>,
    ts_supervisor: Arc<ChannelSupervisor<FakeTvTsPipeline>>,
    ts_pipeline: Arc<FakeTvTsPipeline>,
    encoder_subscribe_gate: Option<Arc<TestGate>>,
    unsubscribe_gate: Option<Arc<TestGate>>,
    stop_gate: Option<Arc<TestGate>>,
    ts_subscribe_gate: Option<Arc<TestGate>>,
    panic_on_stop: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl FakeRuntime {
    fn set_panic_on_stop(&self, panic: bool) { self.panic_on_stop.store(panic, std::sync::atomic::Ordering::SeqCst); }
}

#[cfg(test)]
impl TvRuntime for FakeRuntime {
    fn subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(gate) = self.encoder_subscribe_gate.as_ref() {
                gate.pass_once().await;
            }
            self.supervisor.subscribe(candidate_id, offset_ms).await
        })
    }

    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.supervisor);
        let gate = self.unsubscribe_gate.clone();
        Box::pin(async move {
            if let Some(gate) = gate.as_ref() {
                gate.pass_once().await;
            }
            supervisor.unsubscribe().await;
        })
    }

    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(self.supervisor.is_running())
    }

    fn status(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = SupervisorStatus> + Send + '_>> {
        Box::pin(self.supervisor.status())
    }

    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.supervisor);
        let ts_supervisor = Arc::clone(&self.ts_supervisor);
        let gate = self.stop_gate.clone();
        let panic_on_stop = self.panic_on_stop.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            assert!(!panic_on_stop, "fake runtime stop panic");
            if let Some(gate) = gate.as_ref() {
                gate.pass_once().await;
            }
            ts_supervisor.stop().await;
            supervisor.stop().await;
        })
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

    fn origin(&self) -> Arc<HlsOrigin> { Arc::clone(&self.pipeline.origin) }

    fn ts_subscribe<'a>(
        &'a self,
        candidate_id: &'a str,
        offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(gate) = self.ts_subscribe_gate.as_ref() {
                gate.pass_once().await;
            }
            self.ts_supervisor.subscribe(candidate_id, offset_ms).await
        })
    }

    fn ts_unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let supervisor = Arc::clone(&self.ts_supervisor);
        Box::pin(async move { supervisor.unsubscribe().await })
    }

    fn ts_fanout(&self) -> RingFanout<Bytes> { self.ts_pipeline.fanout() }

    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.supervisor.mark_stopped())
    }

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
}

/// Every fake pipeline instance a test channel built, in build
/// order, with the supervisor that drives it.
#[cfg(test)]
pub(crate) struct FakeTvInstances {
    base_dir: PathBuf,
    seed_segments: usize,
    pipelines: std::sync::Mutex<Vec<Arc<FakeTvPipeline>>>,
    supervisors: std::sync::Mutex<Vec<Arc<ChannelSupervisor<FakeTvPipeline>>>>,
    ts_pipelines: std::sync::Mutex<Vec<Arc<FakeTvTsPipeline>>>,
    ts_supervisors: std::sync::Mutex<Vec<Arc<ChannelSupervisor<FakeTvTsPipeline>>>>,
    runtimes: std::sync::Mutex<Vec<Arc<FakeRuntime>>>,
    pipeline_start_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    pipeline_panic_on_start: std::sync::Mutex<bool>,
    unsubscribe_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    stop_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    ts_subscribe_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
}

#[cfg(test)]
impl FakeTvInstances {
    pub(crate) fn set_pipeline_start_gate(&self, gate: Arc<TestGate>) {
        *self.pipeline_start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn set_pipeline_panic_on_start(&self, panic: bool) {
        *self.pipeline_panic_on_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = panic;
    }

    pub(crate) fn set_unsubscribe_gate(&self, gate: Arc<TestGate>) {
        *self.unsubscribe_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn set_stop_gate(&self, gate: Arc<TestGate>) {
        *self.stop_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn set_ts_subscribe_gate(&self, gate: Arc<TestGate>) {
        *self.ts_subscribe_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(gate);
    }

    pub(crate) fn new(base_dir: PathBuf, seed_segments: usize) -> Arc<Self> {
        Arc::new(Self {
            base_dir,
            seed_segments,
            pipelines: std::sync::Mutex::new(Vec::new()),
            supervisors: std::sync::Mutex::new(Vec::new()),
            ts_pipelines: std::sync::Mutex::new(Vec::new()),
            ts_supervisors: std::sync::Mutex::new(Vec::new()),
            runtimes: std::sync::Mutex::new(Vec::new()),
            pipeline_start_gate: std::sync::Mutex::new(None),
            pipeline_panic_on_start: std::sync::Mutex::new(false),
            unsubscribe_gate: std::sync::Mutex::new(None),
            stop_gate: std::sync::Mutex::new(None),
            ts_subscribe_gate: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn builder(self: &Arc<Self>) -> TvRuntimeBuilder {
        let instances = Arc::clone(self);
        Arc::new(move |channel, _playout, _limiter| {
            let index = instances.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len();
            let dir = instances.base_dir.join(format!("fake-{index}"));
            let origin = Arc::new(HlsOrigin::new(dir, 6, 3, 6));
            let width = channel.profile.as_ref().map_or(1280, |profile| match profile.resolution {
                shared::model::TvResolution::H1080 => 1920,
                shared::model::TvResolution::H720 => 1280,
            });
            let pipeline = FakeTvPipeline::new(origin, instances.seed_segments, width);
            pipeline.set_panic_on_start(
                *instances.pipeline_panic_on_start.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            pipeline.set_start_gate(
                instances.pipeline_start_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
            );
            instances.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&pipeline));
            let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), TvChannel::supervisor_config(channel));
            instances
                .supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&supervisor));
            let ts_pipeline = FakeTvTsPipeline::new(6);
            instances
                .ts_pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&ts_pipeline));
            let ts_supervisor = ChannelSupervisor::new(Arc::clone(&ts_pipeline), TvChannel::ts_supervisor_config());
            instances
                .ts_supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&ts_supervisor));
            let fake = Arc::new(FakeRuntime {
                supervisor,
                pipeline,
                ts_supervisor,
                ts_pipeline,
                encoder_subscribe_gate: None,
                unsubscribe_gate: instances
                    .unsubscribe_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                stop_gate: instances.stop_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
                ts_subscribe_gate: instances
                    .ts_subscribe_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                panic_on_stop: std::sync::atomic::AtomicBool::new(false),
            });
            instances.runtimes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&fake));
            let runtime: Arc<dyn TvRuntime> = fake;
            runtime
        })
    }

    pub(crate) fn runtime(&self, index: usize) -> Arc<FakeRuntime> {
        Arc::clone(&self.runtimes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn count(&self) -> usize {
        self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    pub(crate) fn pipeline(&self, index: usize) -> Arc<FakeTvPipeline> {
        Arc::clone(&self.pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn supervisor(&self, index: usize) -> Arc<ChannelSupervisor<FakeTvPipeline>> {
        Arc::clone(&self.supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn ts_pipeline(&self, index: usize) -> Arc<FakeTvTsPipeline> {
        Arc::clone(&self.ts_pipelines.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }

    pub(crate) fn ts_supervisor(&self, index: usize) -> Arc<ChannelSupervisor<FakeTvTsPipeline>> {
        Arc::clone(&self.ts_supervisors.lock().unwrap_or_else(std::sync::PoisonError::into_inner)[index])
    }
}

#[cfg(test)]
impl TvChannel {
    pub(crate) async fn install_builder_for_test(&self, builder: TvRuntimeBuilder) {
        self.inner.lock().await.builder = Some(builder);
    }
}

#[cfg(test)]
impl TvRegistry {
    /// Registers one channel running on fake pipelines and returns
    /// the channel so tests can drive boundaries and viewers.
    pub(crate) async fn register_fake_channel_for_test(
        &self,
        channel_id: &str,
        input_name: &str,
        channel: TvChannelConfig,
        instances: &Arc<FakeTvInstances>,
    ) -> Arc<TvChannel> {
        let entry = TvChannel::new(channel_id.to_string(), Arc::from(input_name), channel, Vec::new());
        entry.inner.lock().await.builder = Some(instances.builder());
        let entry = Arc::new(entry);
        self.channels.lock().await.insert(channel_id.to_string(), Arc::clone(&entry));
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Config, ProxyUserCredentials, TvInputConfig, TvMode, TvProfile, TvScheduleItem, TvStart};
    use shared::model::{PlaylistItem, PlaylistItemHeader, TvOrder, TvResolution};
    use tuliprox_channels::{TvCandidate, TvEpgInfo};

    fn flood_channel() -> TvChannelConfig {
        TvChannelConfig {
            name: Arc::from("Prime"),
            schedule: vec![TvScheduleItem {
                filter: None,
                order: TvOrder::Chronological,
                mode: TvMode::Flood,
                start: TvStart::Dynamic,
                ..Default::default()
            }],
            idle: TvIdle::OnDemand,
            ..TvChannelConfig::default()
        }
    }

    fn channel_1080() -> TvChannelConfig {
        TvChannelConfig {
            profile: Some(TvProfile {
                resolution: TvResolution::H1080,
                video_bitrate_kbps: 8000,
                audio_bitrate_kbps: 192,
            }),
            ..flood_channel()
        }
    }

    fn fake_entry(id: &str, path: &str, duration_ms: u64) -> TvCatalogEntry {
        TvCatalogEntry {
            item: PlaylistItem {
                header: PlaylistItemHeader {
                    title: Arc::from(id),
                    name: Arc::from(id),
                    url: format!("file://{path}").into(),
                    ..PlaylistItemHeader::default()
                },
            },
            candidate: Arc::new(TvCandidate::new(
                id.to_string(),
                duration_ms,
                TvEpgInfo { title: id.to_string(), desc: None, icon: None },
            )),
        }
    }

    fn test_state(temp: &Path) -> Arc<AppState> {
        let config = Config {
            storage_dir: temp.to_string_lossy().into_owned(),
            backup_dir: Some(temp.join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        super::super::test_support::create_test_app_state(config)
    }

    fn target_user() -> ProxyUserCredentials {
        let mut user = ProxyUserCredentials::default();
        user.username = "tv-viewer".to_string();
        user.password = "tv-pass".to_string();
        user
    }

    async fn fake_channel(
        temp: &Path,
        seed_segments: usize,
    ) -> (Arc<AppState>, Arc<TvRegistry>, Arc<TvChannel>, Arc<FakeTvInstances>) {
        let state = test_state(temp);
        let instances = FakeTvInstances::new(temp.join("fake-origin"), seed_segments);
        let registry = Arc::new(TvRegistry::new(4));
        let channel =
            registry.register_fake_channel_for_test("test-tv::Prime", "test-tv", flood_channel(), &instances).await;
        (state, registry, channel, instances)
    }

    fn facts<'a>(
        entries: &'a [TvCatalogEntry],
        storage: &'a str,
        token: &'a str,
        ttl: Duration,
        wait: Duration,
    ) -> TvWatchFacts<'a> {
        TvWatchFacts {
            config_generation: 0,
            directories: Vec::new(),
            entries,
            videos: Arc::new(video_infos(entries)),
            limiter: TranscodeLimiter::new(4),
            storage_dir: storage,
            session_token: token,
            viewer_ttl: ttl,
            wait,
        }
    }

    /// Watch facts with the channel generation snapshotted now, as
    /// a registry watch that fetched its catalog after the last
    /// config change carries.
    async fn facts_at<'a>(
        channel: &Arc<TvChannel>,
        entries: &'a [TvCatalogEntry],
        storage: &'a str,
        token: &'a str,
        ttl: Duration,
        wait: Duration,
    ) -> TvWatchFacts<'a> {
        let mut facts = facts(entries, storage, token, ttl, wait);
        facts.config_generation = channel.config_generation_snapshot().await;
        facts.directories = channel.recorded_directories().await;
        facts
    }

    async fn boundary(channel: &Arc<TvChannel>, candidate_id: &str, offset_ms: u64) -> Result<(), SupervisorError> {
        let generation = channel.inner.lock().await.runtime_generation;
        channel.on_item_boundary_for(generation, candidate_id, offset_ms).await
    }

    /// Bounds a test handshake wait so a regression fails fast
    /// instead of hanging the suite.
    async fn bounded<F: std::future::Future>(future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(30), future).await.expect("timed out waiting for a tv test step")
    }

    fn movie_entries(count: usize) -> Vec<TvCatalogEntry> {
        (0..count)
            .map(|index| fake_entry(&format!("movie-{index}"), &format!("/media/movie-{index}.mp4"), 600_000))
            .collect()
    }

    async fn guide_titles(
        channel: &Arc<TvChannel>,
        storage: &str,
        entries: &[TvCatalogEntry],
        limit: usize,
    ) -> Vec<String> {
        channel
            .guide_page(
                storage,
                entries,
                &Arc::new(video_infos(entries)),
                now_ms(),
                2,
                0,
                limit,
                channel.config_generation_snapshot().await,
                &[],
            )
            .await
            .items
            .into_iter()
            .map(|item| item.title)
            .collect()
    }

    fn sources_with(channel: TvChannelConfig) -> Arc<tuliprox_core::model::SourcesConfig> {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(crate::model::ConfigInput {
                name: Arc::from("test-tv"),
                input_type: shared::model::InputType::TvChannel,
                enabled: true,
                channels: Some(TvInputConfig { channels: vec![channel] }),
                ..crate::model::ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    }

    #[tokio::test]
    async fn three_viewers_share_one_start_and_subscribe_once_each() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 3).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        for token in ["viewer-s1", "viewer-s2", "viewer-s3"] {
            let target = TvPlaylistTarget {
                base_url: "http://127.0.0.1:8080",
                user: &user,
                target_id: 1,
                input_id: 7,
                virtual_id: 42,
                session_token: token,
            };
            let text = channel
                .watch_on_entries(
                    &state,
                    &TvWatchFacts {
                        config_generation: 0,
                        directories: Vec::new(),
                        entries: &entries,
                        videos: Arc::new(video_infos(&entries)),
                        limiter: TranscodeLimiter::new(4),
                        storage_dir: &storage,
                        session_token: token,
                        viewer_ttl: Duration::from_secs(60),
                        wait: Duration::from_secs(5),
                    },
                    &target,
                )
                .await
                .unwrap();
            assert!(text.contains("#EXTINF:4.000,"), "{text}");
            assert!(text.contains("/hls/tv-viewer/tv-pass/1/7/42/"), "segment URIs carry route auth: {text}");
            assert!(!text.lines().any(|line| line == "seg-000000.ts"), "plain names rewritten: {text}");
            let segment_token = text
                .lines()
                .find(|line| line.contains("/hls/"))
                .and_then(|line| line.rsplit('/').next())
                .expect("segment token present");
            let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
                &state.get_encrypt_secret(),
                segment_token,
            )
            .expect("segment token decodes");
            assert_eq!(decoded.session_token.as_deref(), Some(token));
            assert!(
                decoded.url.starts_with("tvchannel://test-tv::Prime/r") && decoded.url.ends_with("-seg-000000.ts"),
                "segment URL is bound to its encoder run: {}",
                decoded.url
            );
        }
        assert_eq!(instances.pipeline(0).starts(), 1, "one pipeline start for three viewers");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 3);
        assert_eq!(channel.viewer_count().await, 3);

        // A playlist poll of a known session joins nothing new.
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap();
        assert_eq!(instances.pipeline(0).starts(), 1);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 3, "poll counts once per session");

        // The playout persists below channels/tv/.
        let playout_file = temp.path().join("channels/tv/test-tv%3A%3APrime.json");
        assert!(playout_file.is_file(), "playout persisted at {}", playout_file.display());
        let loaded = TvPlayout::load(&temp.path().join("channels/tv"), "test-tv%3A%3APrime.json").await.unwrap();
        assert!(loaded.is_some(), "persisted playout parses");
    }

    #[tokio::test]
    async fn empty_collection_keeps_channel_on_air_with_slate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let text = channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &[],
                    videos: Arc::new(video_infos(&[])),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap();
        assert!(text.contains("#EXTINF:4.000,"), "slate segments answer: {text}");
        assert_eq!(instances.pipeline(0).starts(), 1);
    }

    #[tokio::test]
    async fn saturated_limiter_and_saturated_pipeline_refuse_without_start() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let err = channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(0),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap_err();
        assert_eq!(err, TvWatchError::Saturated);
        assert_eq!(err.retry_after_secs(), 5);
        assert_eq!(instances.pipeline(0).starts(), 0, "saturated limiter starts nothing");

        // A pipeline start that reports saturation maps the same way.
        let origin = Arc::new(HlsOrigin::new(temp.path().join("saturated-origin"), 6, 3, 6));
        let pipeline = FakeTvPipeline::saturating(origin);
        let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), tuliprox_channels::SupervisorConfig::default());
        let ts_pipeline = FakeTvTsPipeline::new(0);
        let ts_supervisor = ChannelSupervisor::new(Arc::clone(&ts_pipeline), TvChannel::ts_supervisor_config());
        let runtime: Arc<dyn TvRuntime> = Arc::new(FakeRuntime {
            supervisor,
            pipeline: Arc::clone(&pipeline),
            ts_supervisor,
            ts_pipeline,
            encoder_subscribe_gate: None,
            unsubscribe_gate: None,
            stop_gate: None,
            ts_subscribe_gate: None,
            panic_on_stop: std::sync::atomic::AtomicBool::new(false),
        });
        let saturated_channel =
            TvChannel::new("test-tv::Full".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new());
        saturated_channel.inner.lock().await.builder =
            Some(Arc::new(move |_channel, _playout, _limiter| Arc::clone(&runtime)));
        let saturated_channel = Arc::new(saturated_channel);
        let err = saturated_channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap_err();
        assert_eq!(err, TvWatchError::Saturated);
        assert_eq!(pipeline.starts(), 1, "the saturated start was attempted once");
    }

    #[tokio::test]
    async fn segment_wait_timeout_is_bounded() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 0).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let err = channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_millis(300),
                },
                &target,
            )
            .await
            .unwrap_err();
        assert_eq!(err, TvWatchError::Timeout);
        assert_eq!(err.retry_after_secs(), 5);
        assert_eq!(instances.pipeline(0).starts(), 1, "pipeline started, segments never arrived");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_channel_releases_its_schedule_and_resumes_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        channel.inner.lock().await.storage_dir.clone_from(&storage);
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let videos = Arc::new(video_infos(&entries));
        let first = channel.ensure_playout(&storage, &entries, &videos, false, 0, &[]).await.expect("item on air");

        tokio::time::advance(IDLE_RELEASE_AFTER / 2).await;
        channel.release_idle().await;
        assert!(channel.inner.lock().await.playout.is_some(), "still inside the idle time");

        let viewer = TvViewer { last_seen: tokio::time::Instant::now(), hls_joined: true, pending_ts: 0 };
        channel.inner.lock().await.viewers.insert("viewer-s1".to_string(), viewer);
        tokio::time::advance(IDLE_RELEASE_AFTER).await;
        channel.release_idle().await;
        assert!(channel.inner.lock().await.playout.is_some(), "a viewer keeps the schedule");

        channel.inner.lock().await.viewers.clear();
        channel.release_idle().await;
        assert!(channel.inner.lock().await.playout.is_some(), "the idle time starts after the last viewer");
        tokio::time::advance(IDLE_RELEASE_AFTER).await;
        channel.release_idle().await;
        {
            let inner = channel.inner.lock().await;
            assert!(inner.playout.is_none());
            assert!(inner.shared_videos.read().unwrap().is_empty());
            assert_eq!(inner.shared_schedule.read().unwrap().collections.len(), 0);
        }

        let resumed = channel.ensure_playout(&storage, &entries, &videos, false, 0, &[]).await.expect("item on air");
        assert_eq!((&resumed.0, resumed.2), (&first.0, first.2), "the stored playout goes on");
        assert_ne!(channel.inner.lock().await.shared_schedule.read().unwrap().collections.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn on_demand_stops_after_viewer_expiry_and_idle_grace() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(10),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap();
        assert!(instances.supervisor(0).is_running().await);
        assert_eq!(channel.viewer_count().await, 1);
        // Let the expiry timer poll once and register its deadline
        // before the clock moves.
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }

        // The viewer stays silent past the session idle timeout:
        // the subscription drops, the grace clock starts. Poll the
        // timer task instead of counting yields: how many yields a
        // wakeup needs is a scheduler detail.
        tokio::time::advance(Duration::from_secs(10)).await;
        for _ in 0..10_000 {
            if channel.viewer_count().await == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(channel.viewer_count().await, 0, "viewer expired after the idle timeout");
        // Let the unsubscribe land and the idle timer register.
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
        assert!(instances.supervisor(0).is_running().await, "grace keeps the pipeline");

        tokio::time::advance(Duration::from_secs(29)).await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        assert!(instances.supervisor(0).is_running().await, "still inside the idle grace");
        assert_eq!(instances.pipeline(0).stops(), 0);

        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..10_000 {
            if !instances.supervisor(0).is_running().await {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!instances.supervisor(0).is_running().await, "grace expired: pipeline stopped");
        assert_eq!(instances.pipeline(0).stops(), 1);
    }

    #[tokio::test]
    async fn boot_sync_registers_reload_rebuilds_at_boundary_and_removal_stops() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let user = target_user();

        // Boot sync with no tv input registers nothing.
        state.tv.sync(&state).await;
        assert_eq!(state.tv.channel_count().await, 0);

        // Boot sync with a configured channel registers it without
        // starting anything.
        state.app_config.sources.store(sources_with(flood_channel()));
        state.tv.sync(&state).await;
        assert_eq!(state.tv.channel_count().await, 1);
        let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");

        // Swap in the fake builder and watch once: one start.
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        channel.inner.lock().await.builder = Some(instances.builder());
        let channel_dir = tv_channel_dir(temp.path(), "test-tv::Prime");
        tokio::fs::create_dir_all(&channel_dir).await.unwrap();
        tokio::fs::write(channel_dir.join("seg-000000.ts"), b"stale").await.unwrap();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let text = state
            .tv
            .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
            .await
            .unwrap();
        assert!(text.contains("#EXTINF:4.000,"), "{text}");
        assert_eq!(instances.count(), 1);
        assert_eq!(instances.pipeline(0).width(), 1280);
        assert_eq!(instances.pipeline(0).starts(), 1);

        // A changed profile waits for the item boundary.
        state.app_config.sources.store(sources_with(channel_1080()));
        state.tv.sync(&state).await;
        assert_eq!(instances.count(), 1, "no rebuild before the boundary");
        boundary(&channel, "movie-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2, "boundary built exactly one new pipeline");
        assert_eq!(instances.pipeline(0).stops(), 1, "old pipeline stops at the boundary");
        assert_eq!(instances.pipeline(1).width(), 1920, "new pipeline carries the new profile");
        assert_eq!(instances.pipeline(1).starts(), 1, "new pipeline starts at the boundary");
        assert_eq!(channel.viewer_count().await, 1, "viewer session survives the rebuild");

        // Removal stops the channel and cleans its directory.
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
        state.tv.sync(&state).await;
        assert!(state.tv.channel("test-tv::Prime").await.is_none(), "removed channel leaves the registry");
        assert_eq!(instances.pipeline(1).stops(), 1, "removed channel stops its pipeline");
        assert_eq!(
            instances.supervisor(1).subscribe("movie-1", 0).await,
            Err(SupervisorError::Stopped),
            "removed channel supervisor is stopped"
        );
        assert!(!channel_dir.exists(), "removed channel directory is cleaned");
    }

    fn sources_with_dirs(directories: &[&str]) -> Arc<tuliprox_core::model::SourcesConfig> {
        Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(crate::model::ConfigInput {
                name: Arc::from("test-tv"),
                input_type: shared::model::InputType::TvChannel,
                enabled: true,
                directories: directories.iter().map(|dir| Arc::from(*dir)).collect(),
                channels: Some(TvInputConfig { channels: vec![flood_channel()] }),
                ..crate::model::ConfigInput::default()
            })],
            ..tuliprox_core::model::SourcesConfig::default()
        })
    }

    #[tokio::test]
    async fn directory_selection_change_invalidates_playout_in_sync() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        state.app_config.sources.store(sources_with_dirs(&["/media/a"]));
        state.tv.sync(&state).await;
        let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
        // Settle the directory baseline, then prove an unchanged
        // selection keeps the fast path.
        state.tv.sync(&state).await;
        let (generation, pending) = {
            let inner = channel.inner.lock().await;
            (inner.config_generation, inner.pending_playout)
        };
        state.tv.sync(&state).await;
        {
            let inner = channel.inner.lock().await;
            assert_eq!(inner.config_generation, generation, "unchanged selection must not bump the generation");
            assert_eq!(inner.pending_playout, pending, "unchanged selection must not invalidate the playout");
        }
        // Consume any pending state from settling, then change
        // only the directory selection (child config unchanged).
        channel.inner.lock().await.pending_playout = false;
        let generation = channel.inner.lock().await.config_generation;
        state.app_config.sources.store(sources_with_dirs(&["/media/b"]));
        state.tv.sync(&state).await;
        let inner = channel.inner.lock().await;
        assert_eq!(inner.config_generation, generation + 1, "a selection change fences older builds");
        assert!(inner.pending_playout, "a selection change invalidates the playout for rebuild");
        assert_eq!(inner.directories, vec!["/media/b".to_string()]);
    }

    #[tokio::test]
    async fn new_channel_starts_with_desired_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        state.app_config.sources.store(sources_with_dirs(&["/media/a"]));
        state.tv.sync(&state).await;
        let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
        {
            let inner = channel.inner.lock().await;
            assert_eq!(inner.directories, vec!["/media/a".to_string()], "a new channel records its desired selection");
            assert_eq!(inner.config_generation, 0, "registration alone does not bump the generation");
        }
        state.app_config.sources.store(sources_with_dirs(&[]));
        state.tv.sync(&state).await;
        let inner = channel.inner.lock().await;
        assert_eq!(inner.config_generation, 1, "clearing the selection fences older builds");
        assert!(inner.pending_playout, "clearing the selection invalidates the playout");
        assert_eq!(inner.directories, Vec::<String>::new());
    }

    #[test]
    fn origin_dir_is_under_only_the_exact_storage_root() {
        let dir = Path::new("/data").join("channels").join("tv").join("test-tv%3A%3APrime");
        assert!(origin_dir_is_under(&dir, "/data"));
        assert!(!origin_dir_is_under(&dir, "/other"));
        assert!(!origin_dir_is_under(&dir, "/dat"));
        let other = Path::new("/data-other").join("channels").join("tv").join("k");
        assert!(!origin_dir_is_under(&other, "/data"));
    }

    #[tokio::test]
    async fn boundary_rebuild_keeps_every_viewer_and_a_leave_does_not_stop_the_rest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        for token in ["viewer-s1", "viewer-s2"] {
            let target = TvPlaylistTarget {
                base_url: "http://127.0.0.1:8080",
                user: &user,
                target_id: 1,
                input_id: 7,
                virtual_id: 42,
                session_token: token,
            };
            channel
                .watch_on_entries(
                    &state,
                    &TvWatchFacts {
                        config_generation: 0,
                        directories: Vec::new(),
                        entries: &entries,
                        videos: Arc::new(video_infos(&entries)),
                        limiter: TranscodeLimiter::new(4),
                        storage_dir: &storage,
                        session_token: token,
                        viewer_ttl: Duration::from_secs(60),
                        wait: Duration::from_secs(5),
                    },
                    &target,
                )
                .await
                .unwrap();
        }
        assert_eq!(instances.supervisor(0).subscriber_count().await, 2);

        channel.apply_config(channel_1080()).await;
        boundary(&channel, "movie-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2, "boundary built one new pipeline");
        assert_eq!(instances.supervisor(1).subscriber_count().await, 2, "both viewers move to the new pipeline");
        assert_eq!(instances.pipeline(1).starts(), 1);

        channel.leave_viewer("viewer-s1").await;
        assert_eq!(instances.supervisor(1).subscriber_count().await, 1);
        assert!(instances.supervisor(1).is_running().await, "one leave keeps the pipeline for the other viewer");
        assert_eq!(instances.pipeline(1).stops(), 0);
    }

    #[tokio::test]
    async fn late_subscribe_on_retired_runtime_moves_to_the_replacement() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        channel
            .restart(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                TranscodeLimiter::new(4),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await
            .unwrap();
        let facts = TvWatchFacts {
            config_generation: 0,
            directories: Vec::new(),
            entries: &entries,
            videos: Arc::new(video_infos(&entries)),
            limiter: TranscodeLimiter::new(4),
            storage_dir: &storage,
            session_token: "viewer-s1",
            viewer_ttl: Duration::from_secs(60),
            wait: Duration::from_secs(5),
        };
        let (retired, candidate_id, offset_ms, _start_utc) = channel.ensure_runtime(&facts).await.unwrap();
        // A boundary handoff retires the runtime between resolve and subscribe.
        channel.apply_config(channel_1080()).await;
        boundary(&channel, &candidate_id, offset_ms).await.unwrap();
        let joined = channel.subscribe_current(&retired, &candidate_id, offset_ms, None).await.unwrap();
        assert!(!Arc::ptr_eq(&joined, &retired), "subscribe lands on the replacement runtime");
        let last = instances.count() - 1;
        assert_eq!(instances.supervisor(last).subscriber_count().await, 1);
    }

    #[tokio::test]
    async fn registry_shutdown_stops_running_channels_and_cleans_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        channel
            .restart(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                TranscodeLimiter::new(4),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await
            .unwrap();
        let facts = TvWatchFacts {
            config_generation: 0,
            directories: Vec::new(),
            entries: &entries,
            videos: Arc::new(video_infos(&entries)),
            limiter: TranscodeLimiter::new(4),
            storage_dir: &storage,
            session_token: "viewer-s1",
            viewer_ttl: Duration::from_secs(60),
            wait: Duration::from_secs(5),
        };
        let (runtime, candidate_id, offset_ms, _start_utc) = channel.ensure_runtime(&facts).await.unwrap();
        channel.subscribe_current(&runtime, &candidate_id, offset_ms, None).await.unwrap();
        let last = instances.count() - 1;
        assert!(instances.supervisor(last).is_running().await);
        let channel_dir = tv_channel_dir(temp.path(), "test-tv::Prime");
        tokio::fs::create_dir_all(&channel_dir).await.unwrap();

        registry.shutdown(&storage).await;
        assert_eq!(registry.channel_count().await, 0);
        assert_eq!(instances.pipeline(last).stops(), 1, "shutdown stops the running encoder");
        assert!(!channel_dir.exists(), "shutdown removes the segment directory");
    }

    #[tokio::test]
    async fn on_item_boundary_extends_short_playout_horizon_past_48h() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &TvWatchFacts {
                    config_generation: 0,
                    directories: Vec::new(),
                    entries: &entries,
                    videos: Arc::new(video_infos(&entries)),
                    limiter: TranscodeLimiter::new(4),
                    storage_dir: &storage,
                    session_token: "viewer-s1",
                    viewer_ttl: Duration::from_secs(60),
                    wait: Duration::from_secs(5),
                },
                &target,
            )
            .await
            .unwrap();
        assert_eq!(instances.pipeline(0).starts(), 1);

        // Shrink the playout horizon so less than HORIZON_REBUILD_THRESHOLD_MS remains.
        let now = now_ms();
        {
            let mut inner = channel.inner.lock().await;
            let mut enumerators = [tuliprox_channels::AnyEnumerator::chronological()];
            let mut filler = tuliprox_channels::AnyEnumerator::chronological();
            let short = TvPlayout::build(
                &[tuliprox_channels::TvScheduleSpec::dynamic(tuliprox_channels::TvMode::Flood)],
                &[vec![TvCandidate::new(
                    "movie-1",
                    600_000,
                    TvEpgInfo { title: "movie-1".into(), desc: None, icon: None },
                )]],
                &[],
                &mut enumerators,
                &mut filler,
                chrono_tz::UTC,
                now.saturating_sub(60_000),
                600_000,
            );
            inner.playout = Some(Arc::new(std::sync::Mutex::new(short)));
        }

        boundary(&channel, "movie-1", 0).await.unwrap();
        let end = {
            let inner = channel.inner.lock().await;
            inner
                .playout
                .as_ref()
                .and_then(|playout| playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner).horizon_end_ms())
                .unwrap()
        };
        assert!(
            end >= now + HORIZON_REBUILD_THRESHOLD_MS,
            "horizon must extend past HORIZON_REBUILD_THRESHOLD_MS at item boundary: end={end} now={now}"
        );
    }

    #[tokio::test]
    async fn leave_during_boundary_handoff_does_not_seed_the_new_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_unsubscribe_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

        channel.apply_config(channel_1080()).await;
        let leaving = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { channel.leave_viewer("viewer-s1").await })
        };
        gate.wait_entered().await;
        let boundary = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
        };
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        assert!(!boundary.is_finished(), "the boundary must wait for the leave unsubscribe");
        assert_eq!(instances.count(), 1, "no fresh runtime while the leave is in flight");

        gate.open();
        bounded(leaving).await.unwrap();
        bounded(boundary).await.unwrap().unwrap();
        assert_eq!(instances.count(), 2);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
        assert_eq!(instances.supervisor(1).subscriber_count().await, 0, "the fresh runtime inherits no ghost");
        assert_eq!(channel.viewer_count().await, 0);
    }

    #[tokio::test]
    async fn starting_runtime_is_not_replaced_by_a_concurrent_watch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_pipeline_start_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();

        let watch_a = {
            let channel = Arc::clone(&channel);
            let state = Arc::clone(&state);
            let storage = storage.clone();
            let user = user.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                let target = TvPlaylistTarget {
                    base_url: "http://127.0.0.1:8080",
                    user: &user,
                    target_id: 1,
                    input_id: 7,
                    virtual_id: 42,
                    session_token: "viewer-a",
                };
                channel
                    .watch_on_entries(
                        &state,
                        &facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)),
                        &target,
                    )
                    .await
            })
        };
        gate.wait_entered().await;
        channel.apply_config(channel_1080()).await;

        let watch_b = {
            let channel = Arc::clone(&channel);
            let state = Arc::clone(&state);
            let storage = storage.clone();
            let user = user.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                let target = TvPlaylistTarget {
                    base_url: "http://127.0.0.1:8080",
                    user: &user,
                    target_id: 1,
                    input_id: 7,
                    virtual_id: 42,
                    session_token: "viewer-b",
                };
                channel
                    .watch_on_entries(
                        &state,
                        &facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)),
                        &target,
                    )
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(instances.count(), 1, "a starting runtime is active and must not be replaced");

        gate.open();
        bounded(watch_a).await.unwrap().unwrap();
        bounded(watch_b).await.unwrap().unwrap();
        assert_eq!(instances.count(), 1);
        assert_eq!(instances.pipeline(0).starts(), 1, "both viewers share the single start");
        assert_eq!(instances.pipeline(0).stops(), 0, "the starting pipeline is never stopped underneath");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 2);
        assert_eq!(channel.viewer_count().await, 2);
    }

    #[tokio::test]
    async fn boundary_stop_finishes_before_fresh_runtime_starts_for_new_viewers() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-a",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        channel.apply_config(channel_1080()).await;
        let boundary = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
        };
        gate.wait_entered().await;

        let watch_b = {
            let channel = Arc::clone(&channel);
            let state = Arc::clone(&state);
            let storage = storage.clone();
            let user = user.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                let target = TvPlaylistTarget {
                    base_url: "http://127.0.0.1:8080",
                    user: &user,
                    target_id: 1,
                    input_id: 7,
                    virtual_id: 42,
                    session_token: "viewer-b",
                };
                channel
                    .watch_on_entries(
                        &state,
                        &facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)),
                        &target,
                    )
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(instances.count(), 2, "the boundary built the fresh runtime");
        assert_eq!(instances.pipeline(1).starts(), 0, "the fresh runtime starts only after the old stop");
        assert!(!watch_b.is_finished(), "the new viewer waits out the handoff");

        gate.open();
        bounded(boundary).await.unwrap().unwrap();
        bounded(watch_b).await.unwrap().unwrap();
        assert_eq!(instances.pipeline(1).starts(), 1);
        assert_eq!(instances.supervisor(1).subscriber_count().await, 2, "seeded viewer plus the new viewer");
        assert_eq!(channel.viewer_count().await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn existing_viewer_restarts_crashed_pipeline_on_poll_and_on_restart() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let watch_facts = || facts(&entries, &storage, "viewer-s1", Duration::from_secs(3600), Duration::from_secs(5));
        channel.watch_on_entries(&state, &watch_facts(), &target).await.unwrap();
        assert_eq!(instances.pipeline(0).starts(), 1);

        instances.supervisor(0).report_failure().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        channel.watch_on_entries(&state, &watch_facts(), &target).await.unwrap();
        assert_eq!(instances.pipeline(0).starts(), 2, "a poll of a connected viewer restarts the crashed encoder");

        instances.supervisor(0).report_failure().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        channel
            .restart(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                TranscodeLimiter::new(4),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(instances.count(), 2, "admin restart builds a fresh runtime");
        assert_eq!(instances.pipeline(1).starts(), 1, "admin restart starts it for the surviving viewer");
        assert_eq!(instances.supervisor(1).subscriber_count().await, 1);
    }

    #[tokio::test]
    async fn cold_start_keeps_persisted_items_after_the_current_one() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = movie_entries(300);
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        let before = guide_titles(&channel, &storage, &entries, 3).await;
        assert_eq!(before.len(), 3, "the guide shows the current item and the next two");
        assert_eq!(before[0], "movie-0", "the first build starts at the pool head");

        // A fresh channel over the same storage loads the persisted playout.
        let cold = TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new());
        cold.inner.lock().await.builder = Some(instances.builder());
        let cold = Arc::new(cold);
        let target2 = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s2",
        };
        cold.watch_on_entries(
            &state,
            &facts(&entries, &storage, "viewer-s2", Duration::from_secs(60), Duration::from_secs(5)),
            &target2,
        )
        .await
        .unwrap();
        assert_eq!(
            guide_titles(&cold, &storage, &entries, 3).await,
            before,
            "a cold start resumes the persisted items instead of rebuilding past them"
        );
    }

    #[tokio::test]
    async fn pending_rebuild_does_not_rebuild_the_playout_on_every_poll() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = movie_entries(1000);
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-0", "movie-1"]);

        channel.apply_config(channel_1080()).await;
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        let after_first_poll = guide_titles(&channel, &storage, &entries, 2).await;
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(
            guide_titles(&channel, &storage, &entries, 2).await,
            after_first_poll,
            "only the first poll after the edit rebuilds; later polls keep the playout"
        );
    }

    #[tokio::test]
    async fn schedule_edit_applies_at_the_boundary_without_a_new_watch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = movie_entries(600);
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-0", "movie-1"]);

        let mut edited = flood_channel();
        edited.schedule[0].order = TvOrder::Shuffled;
        channel.apply_config(edited).await;
        boundary(&channel, "movie-0", 0).await.unwrap();

        let titles = guide_titles(&channel, &storage, &entries, 2).await;
        assert_eq!(titles[0], "movie-0", "the item on air survives the schedule edit");
        assert_ne!(titles[1], "movie-1", "the boundary rebuilt the playout with the new order");
        assert!(!channel.inner.lock().await.pending_playout, "the boundary consumed the pending edit");
    }

    #[tokio::test]
    async fn ts_watch_retries_on_the_replacement_runtime_after_a_boundary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_ts_subscribe_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-a",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        let ts_watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-b",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        gate.wait_entered().await;
        channel.apply_config(channel_1080()).await;
        bounded(boundary(&channel, "movie-1", 0)).await.unwrap();
        gate.open();

        let listener = bounded(ts_watch).await.unwrap().expect("the TS watch lands on the replacement runtime");
        assert_eq!(instances.ts_pipeline(1).starts(), 1, "the replacement remuxer started for the TS viewer");
        drop(listener);
    }

    #[tokio::test]
    async fn ts_holder_inserted_viewer_flag_merges_across_concurrent_streams() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_ts_subscribe_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        let first = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        gate.wait_entered().await;
        let second = bounded(channel.watch_ts_on_entries(&facts(
            &entries,
            &storage,
            "viewer-s1",
            Duration::from_secs(60),
            Duration::ZERO,
        )))
        .await
        .unwrap();
        gate.open();
        let first = bounded(first).await.unwrap().unwrap();

        drop(first);
        drop(second);
        for _ in 0..200 {
            if channel.viewer_count().await == 0 && instances.supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 0, "the session that inserted the viewer leaves with its last stream");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn cancelled_ts_watch_releases_the_encoder_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_ts_subscribe_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        gate.wait_entered().await;
        watch.abort();
        gate.open();
        for _ in 0..200 {
            if channel.viewer_count().await == 0 && instances.supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "a cancelled TS watch leaks no subscription");
    }

    #[tokio::test]
    async fn cancelled_ts_watch_at_validation_gate_releases_remuxer_subscription() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        channel.inner.lock().await.ts_validation_gate = Some(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        // Parked after the subscribe succeeded and recorded on
        // the guard, before the handoff-gate validation.
        gate.wait_entered().await;
        watch.abort();
        gate.open();
        for _ in 0..200 {
            if channel.viewer_count().await == 0 && instances.ts_supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            instances.ts_supervisor(0).subscriber_count().await,
            0,
            "a cancel at the validation gate must drop the counted remuxer subscription"
        );
        assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn cancelled_ts_watch_at_release_gate_in_terminal_branch_releases_holder() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let validation_gate = TestGate::new();
        channel.inner.lock().await.ts_validation_gate = Some(Arc::clone(&validation_gate));
        let release_gate = TestGate::new();
        channel.inner.lock().await.ts_release_gate = Some(Arc::clone(&release_gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-term",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        validation_gate.wait_entered().await;
        // Retire the runtime slot so the validation branch ends the
        // join as a terminal failure and releases the TS holder.
        channel.inner.lock().await.runtime = None;
        validation_gate.open();
        release_gate.wait_entered().await;
        watch.abort();
        release_gate.open();
        for _ in 0..200 {
            if channel.inner.lock().await.ts_holders.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            channel.inner.lock().await.ts_holders.len(),
            0,
            "a cancel during the terminal holder release must still release the holder"
        );
        assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn cancelled_ts_watch_retry_after_retiring_old_runtime_keeps_other_subscriber() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let validation_gate = TestGate::new();
        channel.inner.lock().await.ts_validation_gate = Some(Arc::clone(&validation_gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-retry",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        validation_gate.wait_entered().await;
        // Another subscriber shares the old remuxer: the watch
        // joins (count 2), then a direct subscribe adds one more.
        let _ = instances.ts_supervisor(0).subscribe("movie-1", 0).await;
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 2, "watch plus direct subscriber");
        let ts_sub_gate = TestGate::new();
        instances.set_ts_subscribe_gate(Arc::clone(&ts_sub_gate));
        channel.apply_config(channel_1080()).await;
        bounded(boundary(&channel, "movie-1", 0)).await.unwrap();
        validation_gate.open();
        // The mismatch retires the old subscription and retries on
        // the replacement; park inside that retry subscribe.
        ts_sub_gate.wait_entered().await;
        assert_eq!(
            instances.ts_supervisor(0).subscriber_count().await,
            1,
            "retiring the old runtime drops only the watch subscription"
        );
        watch.abort();
        for _ in 0..200 {
            if channel.viewer_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 0, "a cancelled TS watch leaves no viewer entry");
        assert_eq!(
            instances.ts_supervisor(0).subscriber_count().await,
            1,
            "a cancel during the retry subscribe must not unsubscribe the retired runtime again"
        );
        assert_eq!(instances.ts_supervisor(1).subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn ts_attach_after_boundary_uses_replacement_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        channel.inner.lock().await.ts_transfer_gate = Some(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let ts_watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-b",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        // Parked after the subscribe validated on runtime 0,
        // before the fan-out reader attaches.
        gate.wait_entered().await;
        channel.apply_config(channel_1080()).await;
        bounded(boundary(&channel, "movie-1", 0)).await.unwrap();
        gate.open();

        let mut listener = bounded(ts_watch).await.unwrap().expect("the TS watch lands on the replacement runtime");
        assert_eq!(instances.ts_pipeline(1).starts(), 1, "the replacement remuxer started for the TS viewer");
        let first = tokio::time::timeout(Duration::from_secs(2), listener.reader.recv()).await;
        assert!(
            first.is_ok_and(|chunk| chunk.is_ok_and(|chunk| chunk.is_some())),
            "listener reads from the replacement"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn cancelled_playlist_wait_releases_fresh_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 0).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let watch = {
            let channel = Arc::clone(&channel);
            let state = Arc::clone(&state);
            let storage = storage.clone();
            tokio::spawn(async move {
                let user = target_user();
                let target = TvPlaylistTarget {
                    base_url: "http://127.0.0.1:8080",
                    user: &user,
                    target_id: 1,
                    input_id: 7,
                    virtual_id: 42,
                    session_token: "viewer-s1",
                };
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_on_entries(
                        &state,
                        &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(60)),
                        &target,
                    )
                    .await
            })
        };
        // The fresh viewer joined and waits for records that
        // never land (seed 0): parked in the startup wait.
        for _ in 0..200 {
            if channel.viewer_count().await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 1, "the fresh viewer joined before the wait");
        watch.abort();
        for _ in 0..200 {
            if channel.viewer_count().await == 0 && instances.supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 0, "a cancelled playlist wait releases the fresh viewer at once");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn sync_after_shutdown_does_not_reregister_channels() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let user = target_user();
        state.app_config.sources.store(sources_with(flood_channel()));
        let storage = temp.path().to_string_lossy().into_owned();
        let registry = Arc::new(TvRegistry::new(4));
        registry.sync(&state).await;
        assert_eq!(registry.channel_count().await, 1);
        let channel = registry.channel("test-tv::Prime").await.expect("channel registered");
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        channel.inner.lock().await.builder = Some(instances.builder());
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        // Shutdown parks in the channel stop; a racing sync must not
        // re-register the drained channels behind its back.
        let shutting = {
            let registry = Arc::clone(&registry);
            let storage = storage.clone();
            tokio::spawn(async move { registry.shutdown(&storage).await })
        };
        gate.wait_entered().await;
        let syncing = {
            let registry = Arc::clone(&registry);
            let state = Arc::clone(&state);
            tokio::spawn(async move { registry.sync(&state).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!syncing.is_finished(), "sync waits while shutdown runs");

        gate.open();
        bounded(shutting).await.unwrap();
        bounded(syncing).await.unwrap();
        assert_eq!(registry.channel_count().await, 0, "sync after shutdown must not re-register channels");
    }

    #[tokio::test]
    async fn sync_stops_removed_channels_concurrently() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let registry = Arc::new(TvRegistry::new(4));

        // Two registered channels whose stops block on the boundary
        // handoff gate. The desired sources are empty, so the sync
        // removes both.
        let mut channels = Vec::new();
        for id in ["test-tv::Prime", "test-tv::Second"] {
            let channel = Arc::new(TvChannel::new(id.to_string(), Arc::from("test-tv"), flood_channel(), Vec::new()));
            registry.channels.lock().await.insert(id.to_string(), Arc::clone(&channel));
            channels.push(channel);
        }
        let mut gates = Vec::new();
        for channel in &channels {
            gates.push(channel.handoff_gate.lock().await);
        }

        let syncing = {
            let registry = Arc::clone(&registry);
            let state = Arc::clone(&state);
            tokio::spawn(async move { registry.sync(&state).await })
        };

        // Both stops must be in flight at once: a sequential stop
        // would leave the second channel unstopped behind the first
        // one's blocked handoff gate.
        let both_stopping = async {
            loop {
                let mut stopped = 0;
                for channel in &channels {
                    if channel.inner.lock().await.stopped {
                        stopped += 1;
                    }
                }
                if stopped == channels.len() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), both_stopping)
            .await
            .expect("both removed channels stop concurrently, not one after another");
        assert!(!syncing.is_finished(), "sync still waits for the blocked handoffs");

        drop(gates);
        tokio::time::timeout(Duration::from_secs(5), syncing).await.expect("sync finishes").expect("sync task");
        assert_eq!(registry.channel_count().await, 0, "removed channels leave the registry");
    }

    #[tokio::test]
    async fn removal_deletes_the_persisted_playout_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let user = target_user();
        state.app_config.sources.store(sources_with(flood_channel()));
        state.tv.sync(&state).await;
        let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        channel.inner.lock().await.builder = Some(instances.builder());
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        state
            .tv
            .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
            .await
            .unwrap();
        let playout_file = temp.path().join("channels/tv/test-tv%3A%3APrime.json");
        assert!(playout_file.is_file(), "playout persisted before removal");

        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig::default()));
        state.tv.sync(&state).await;
        assert!(state.tv.channel("test-tv::Prime").await.is_none());
        assert!(!playout_file.exists(), "removal deletes the persisted playout so a re-created channel starts fresh");
    }

    #[tokio::test]
    async fn status_of_a_stopped_channel_does_not_recreate_its_playout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let instances = FakeTvInstances::new(temp.path().join("fake-origin"), 2);
        let channel = TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new());
        channel.inner.lock().await.builder = Some(instances.builder());
        let channel = Arc::new(channel);
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        channel.stop(&storage).await;

        let status = channel
            .status_snapshot(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                now_ms(),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await;
        assert_eq!(status.state, TvChannelRuntimeState::Idle);
        let playout_file = temp.path().join("channels/tv/test-tv%3A%3APrime.json");
        assert!(!playout_file.exists(), "a stopped channel recreates no playout file");

        let guide = channel
            .guide_page(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                now_ms(),
                2,
                0,
                10,
                channel.config_generation_snapshot().await,
                &[],
            )
            .await;
        assert_eq!(guide.total, 0);
        assert!(!playout_file.exists(), "the guide path recreates no playout file either");
    }

    #[tokio::test]
    async fn ts_guard_drop_outside_a_runtime_does_not_panic() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        let joined = std::thread::spawn(move || drop(listener)).join();
        assert!(joined.is_ok(), "dropping the TS guard on a plain thread must not panic");
        // The captured runtime still runs the release: the holder, the
        // viewer and both subscriptions leave.
        for _ in 0..200 {
            let holder_left = !channel.inner.lock().await.ts_holders.contains_key("viewer-s1");
            if holder_left
                && channel.viewer_count().await == 0
                && instances.ts_supervisor(0).subscriber_count().await == 0
                && instances.supervisor(0).subscriber_count().await == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!channel.inner.lock().await.ts_holders.contains_key("viewer-s1"), "TS holder released");
        assert_eq!(channel.viewer_count().await, 0, "viewer released");
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0, "remuxer subscription released");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "encoder subscription released");
    }

    #[tokio::test]
    async fn sync_marks_channels_for_rebuild_when_storage_dir_changes() {
        let temp_a = tempfile::tempdir().expect("tempdir");
        let temp_b = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp_a.path());
        let user = target_user();
        state.app_config.sources.store(sources_with(flood_channel()));
        state.tv.sync(&state).await;
        let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
        assert_eq!(
            channel.inner.lock().await.storage_dir,
            temp_a.path().to_string_lossy(),
            "known from the first sync"
        );
        let instances = FakeTvInstances::new(temp_a.path().join("fake-origin"), 2);
        channel.inner.lock().await.builder = Some(instances.builder());
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        state
            .tv
            .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
            .await
            .unwrap();
        assert!(!channel.inner.lock().await.pending_rebuild);

        let config_b = Config {
            storage_dir: temp_b.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp_b.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        state.app_config.config.store(Arc::new(config_b));
        state.tv.sync(&state).await;
        assert!(
            channel.inner.lock().await.pending_rebuild,
            "a storage_dir change marks the channel for a runtime rebuild"
        );
    }

    #[tokio::test]
    async fn sync_after_storage_dir_change_cleans_stale_channel_dirs_in_new_root() {
        let temp_a = tempfile::tempdir().expect("tempdir");
        let temp_b = tempfile::tempdir().expect("tempdir");
        let stale_dir = temp_b.path().join("channels").join("tv").join("StaleChannel");
        std::fs::create_dir_all(&stale_dir).expect("stale dir creates");
        std::fs::write(stale_dir.join("segment.ts"), b"stale").expect("stale segment writes");

        let state = test_state(temp_a.path());
        state.app_config.sources.store(sources_with(flood_channel()));
        state.tv.sync(&state).await;
        assert!(stale_dir.exists(), "first sync under the old root leaves the new root untouched");

        let config_b = Config {
            storage_dir: temp_b.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp_b.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        state.app_config.config.store(Arc::new(config_b));
        state.tv.sync(&state).await;
        assert!(!stale_dir.exists(), "storage_dir change cleans stale channel dirs in the new root");
    }

    #[tokio::test]
    async fn watch_uses_published_storage_root_until_sync_publishes_new_one() {
        let temp_a = tempfile::tempdir().expect("tempdir");
        let temp_b = tempfile::tempdir().expect("tempdir");
        let stale_dir_b = temp_b.path().join("channels").join("tv").join("StaleChannel");
        std::fs::create_dir_all(&stale_dir_b).expect("stale dir creates");
        std::fs::write(stale_dir_b.join("segment.ts"), b"stale").expect("stale segment writes");

        let state = test_state(temp_a.path());
        state.app_config.sources.store(sources_with(flood_channel()));
        state.tv.sync(&state).await;
        let channel = state.tv.channel("test-tv::Prime").await.expect("channel registered");
        let instances = FakeTvInstances::new(temp_a.path().join("fake-origin"), 2);
        channel.inner.lock().await.builder = Some(instances.builder());
        let root_a = temp_a.path().to_string_lossy().into_owned();
        let root_b = temp_b.path().to_string_lossy().into_owned();

        // The config points at the new root, but sync has not published it:
        // watches keep placing writers below the published root.
        let config_b = Config {
            storage_dir: root_b.clone(),
            backup_dir: Some(temp_b.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        state.app_config.config.store(Arc::new(config_b));
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        state
            .tv
            .watch(&state, "test-tv::Prime", "viewer-s1", Duration::from_secs(60), Duration::from_secs(5), &target)
            .await
            .unwrap();
        assert_eq!(channel.inner.lock().await.storage_dir, root_a, "pre-sync watches keep the published root");
        assert!(stale_dir_b.exists(), "no cleanup runs before publish");

        state.tv.sync(&state).await;
        assert!(!stale_dir_b.exists(), "sync cleans the new root before publishing it");
        let target = TvPlaylistTarget { session_token: "viewer-s2", ..target };
        state
            .tv
            .watch(&state, "test-tv::Prime", "viewer-s2", Duration::from_secs(60), Duration::from_secs(5), &target)
            .await
            .unwrap();
        assert_eq!(channel.inner.lock().await.storage_dir, root_b, "published watches use the new root");
    }

    #[tokio::test]
    async fn expired_catalog_entries_are_evicted_on_the_next_load() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let registry = TvRegistry::new(4);
        registry.catalogs.lock().await.insert(
            ("old-input".to_string(), Vec::new()),
            (tokio::time::Instant::now() - Duration::from_secs(120), Arc::new(Vec::new()), Arc::new(HashMap::new())),
        );
        let input = crate::model::ConfigInput { name: Arc::from("test-tv"), ..crate::model::ConfigInput::default() };
        registry.catalog(&state, &input).await;
        let catalogs = registry.catalogs.lock().await;
        assert!(
            !catalogs.contains_key(&("old-input".to_string(), Vec::new())),
            "expired catalog snapshots are evicted"
        );
        assert!(catalogs.contains_key(&("test-tv".to_string(), Vec::new())), "the fresh snapshot stays cached");
    }

    #[tokio::test]
    async fn boundary_applies_a_shrunk_schedule_without_stale_facts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = movie_entries(600);
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let mut two_slots = flood_channel();
        two_slots.schedule.push(TvScheduleItem {
            filter: None,
            order: TvOrder::Chronological,
            mode: TvMode::Flood,
            start: TvStart::Dynamic,
            ..Default::default()
        });
        channel.apply_config(two_slots).await;
        channel
            .watch_on_entries(
                &state,
                &facts_at(&channel, &entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5))
                    .await,
                &target,
            )
            .await
            .unwrap();
        assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-0", "movie-1"]);

        channel.apply_config(flood_channel()).await;
        boundary(&channel, "movie-0", 0).await.unwrap();

        let titles = guide_titles(&channel, &storage, &entries, 2).await;
        assert_eq!(titles[0], "movie-0", "the item on air survives the schedule edit");
        assert!(titles[1].starts_with("movie-"), "the shrunk schedule plays the next movie, not the slate: {titles:?}");
        assert!(!channel.inner.lock().await.pending_playout, "the edit is consumed exactly once");
    }

    #[tokio::test]
    async fn existing_viewer_restart_waits_for_the_boundary_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        instances.supervisor(0).report_failure().await;

        channel.apply_config(channel_1080()).await;
        let boundary = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
        };
        gate.wait_entered().await;
        assert_eq!(instances.count(), 2, "the boundary installed the fresh runtime");

        let current = channel.current_runtime().await.expect("fresh runtime installed");
        let joining = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move {
                channel.join_viewer(&current, "viewer-s1", "movie-1", 0, None, Duration::from_secs(60), false).await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            instances.pipeline(1).starts(),
            0,
            "the existing viewer must not start the fresh runtime while the old stop runs"
        );
        assert!(!joining.is_finished(), "the existing viewer waits out the handoff");

        gate.open();
        bounded(boundary).await.unwrap().unwrap();
        bounded(joining).await.unwrap().unwrap();
        assert_eq!(instances.pipeline(1).starts(), 1, "the fresh runtime starts once after the handoff");
    }

    #[tokio::test]
    async fn ts_join_guard_drop_does_not_unsubscribe_another_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);

        drop(TsJoinGuard {
            channel: Arc::downgrade(&channel),
            runtime: None,
            session_token: "viewer-b".to_string(),
            subscribed: false,
            armed: true,
            handle: tokio::runtime::Handle::try_current().ok(),
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            instances.ts_supervisor(0).subscriber_count().await,
            1,
            "a guard whose subscribe never landed must not drop another viewer subscription"
        );
        drop(listener);
    }

    #[tokio::test]
    async fn channel_stop_waits_for_the_in_flight_boundary_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        channel.apply_config(channel_1080()).await;
        let boundary = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
        };
        gate.wait_entered().await;

        let stopping = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move { channel.stop(&storage).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!stopping.is_finished(), "stop waits for the in-flight handoff to finish");

        gate.open();
        bounded(boundary).await.unwrap().unwrap();
        bounded(stopping).await.unwrap();
        assert!(channel.inner.lock().await.runtime.is_none(), "stop leaves no runtime behind");
        assert_eq!(instances.pipeline(1).starts(), 1, "the handoff started the fresh runtime");
        assert_eq!(instances.pipeline(1).stops(), 1, "stop reaps the fresh runtime it waited for");
    }

    #[tokio::test]
    async fn disabled_tv_input_registers_no_channels() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let registry = Arc::new(TvRegistry::new(4));
        let sources = |enabled: bool| {
            Arc::new(tuliprox_core::model::SourcesConfig {
                inputs: vec![Arc::new(crate::model::ConfigInput {
                    name: Arc::from("test-tv"),
                    input_type: shared::model::InputType::TvChannel,
                    enabled,
                    channels: Some(TvInputConfig { channels: vec![flood_channel()] }),
                    ..crate::model::ConfigInput::default()
                })],
                ..tuliprox_core::model::SourcesConfig::default()
            })
        };

        state.app_config.sources.store(sources(false));
        registry.sync(&state).await;
        assert_eq!(registry.channel_count().await, 0, "a disabled tv input registers no channel");

        state.app_config.sources.store(sources(true));
        registry.sync(&state).await;
        assert_eq!(registry.channel_count().await, 1, "an enabled tv input registers its channel");

        state.app_config.sources.store(sources(false));
        registry.sync(&state).await;
        assert_eq!(registry.channel_count().await, 0, "disabling the input removes its channel");
    }

    #[tokio::test]
    async fn ts_touch_fails_closed_without_a_session_identity() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let mut listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:55171".parse().expect("addr parses");
        listener.guard.session_owner = Some((Arc::clone(&state), "tv-viewer".to_string(), addr, None));
        assert!(!listener.touch().await, "a bound session without identity ends the TS stream");
    }

    #[tokio::test]
    async fn ts_guard_drop_without_identity_keeps_the_newer_session() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let mut user = target_user();
        user.username = "tv-viewer".to_string();
        let addr: std::net::SocketAddr = "127.0.0.1:55171".parse().expect("addr parses");
        state.connection_manager.add_connection(&addr).await;
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: "viewer-s1",
                virtual_id: 7,
                provider: "provider-a",
                stream_url: "http://provider-1.example/vod/7.ts",
                addr: &addr,
                client_ip: "",
                connection_permission: shared::model::UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: true,
            })
            .await;
        assert!(
            state.active_users.session_identity("tv-viewer", "viewer-s1").await.is_some(),
            "the newer session exists before the drop"
        );

        let mut listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        listener.guard.session_owner = Some((Arc::clone(&state), "tv-viewer".to_string(), addr, None));
        drop(listener);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            state.active_users.session_identity("tv-viewer", "viewer-s1").await.is_some(),
            "dropping a guard without identity must not terminate the newer session"
        );
    }

    #[tokio::test]
    async fn stale_ensure_playout_cannot_overwrite_the_newer_generation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = movie_entries(600);

        let stale = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                channel
                    .ensure_playout(
                        &storage,
                        &movie_entries(600),
                        &Arc::new(video_infos(&movie_entries(600))),
                        false,
                        channel.config_generation_snapshot().await,
                        &[],
                    )
                    .await
            })
        };
        gate.wait_entered().await;

        let mut edited = flood_channel();
        edited.schedule[0].mode = TvMode::Multiple(3);
        channel.apply_config(edited.clone()).await;
        let position = channel
            .ensure_playout(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                true,
                channel.config_generation_snapshot().await,
                &[],
            )
            .await;
        assert!(position.is_some(), "the newer build installs its playout");

        gate.open();
        bounded(stale).await.unwrap();

        let inner = channel.inner.lock().await;
        let facts = inner.shared_schedule.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        assert_eq!(
            facts.specs,
            tv_schedule_specs(&edited),
            "the stale build must not overwrite the newer schedule facts"
        );
        let playout = inner.playout.as_ref().expect("playout installed");
        let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (item, _) = guard.item_at(now_ms()).expect("the newer playout covers now");
        assert_eq!(item.candidate_id, "movie-0", "the newer playout stays installed");
    }

    #[tokio::test]
    async fn ensure_playout_rejects_directories_mismatch_at_current_generation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = movie_entries(600);
        channel.inner.lock().await.directories = vec!["/media/a".to_string()];
        let generation = channel.config_generation_snapshot().await;

        let rejected = channel
            .ensure_playout(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                true,
                generation,
                &["/media/b".to_string()],
            )
            .await;
        assert_eq!(rejected, None, "a build over a stale selection installs nothing");
        {
            let inner = channel.inner.lock().await;
            assert!(inner.playout.is_none(), "the stale build must not install a playout");
            let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(videos.is_empty(), "the stale build must not publish its catalog");
        }
        let accepted = channel
            .ensure_playout(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                true,
                generation,
                &["/media/a".to_string()],
            )
            .await;
        assert!(accepted.is_some(), "a build over the recorded selection installs");
    }

    #[tokio::test]
    async fn stale_tv_catalog_store_is_rejected_after_invalidation() {
        let registry = TvRegistry::new(4);
        let stale_generation = *registry.catalog_generation.lock().await;
        registry.invalidate_catalogs().await;
        let stored = registry
            .store_catalog_if_current(
                stale_generation,
                ("test-tv".to_string(), Vec::new()),
                Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
                Arc::new(HashMap::new()),
            )
            .await;
        assert!(!stored, "a scan that finished after invalidation must not repopulate the cache");
        assert!(!registry.catalogs.lock().await.contains_key(&("test-tv".to_string(), Vec::new())));

        let generation = *registry.catalog_generation.lock().await;
        let stored = registry
            .store_catalog_if_current(
                generation,
                ("test-tv".to_string(), Vec::new()),
                Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
                Arc::new(HashMap::new()),
            )
            .await;
        assert!(stored);
        assert_eq!(registry.catalogs.lock().await.get(&("test-tv".to_string(), Vec::new())).unwrap().1.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn tv_catalog_snapshot_expires_after_ttl_without_access() {
        let registry = TvRegistry::new(4);
        let generation = *registry.catalog_generation.lock().await;
        let key = ("test-tv".to_string(), Vec::new());
        let stored = registry
            .store_catalog_if_current(
                generation,
                key.clone(),
                Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
                Arc::new(HashMap::new()),
            )
            .await;
        assert!(stored);
        assert_eq!(registry.catalogs.lock().await.get(&key).unwrap().1.len(), 1);
        tokio::time::advance(CATALOG_TTL + Duration::from_secs(1)).await;
        for _ in 0..100 {
            if !registry.catalogs.lock().await.contains_key(&key) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            registry.catalogs.lock().await.len(),
            0,
            "the expiry timer armed at store time drops the snapshot at TTL with no access"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tv_newer_catalog_survives_the_earlier_snapshot_expiry_timer() {
        let registry = TvRegistry::new(4);
        let generation = *registry.catalog_generation.lock().await;
        let key = ("test-tv".to_string(), Vec::new());
        let first = registry
            .store_catalog_if_current(
                generation,
                key.clone(),
                Arc::new(vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)]),
                Arc::new(HashMap::new()),
            )
            .await;
        assert!(first);
        tokio::time::advance(Duration::from_secs(30)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let second = registry
            .store_catalog_if_current(
                generation,
                key.clone(),
                Arc::new(vec![
                    fake_entry("movie-1", "/media/movie.mp4", 3_600_000),
                    fake_entry("movie-2", "/media/movie2.mp4", 3_600_000),
                ]),
                Arc::new(HashMap::new()),
            )
            .await;
        assert!(second);
        // Past the first snapshot deadline, before the second one.
        tokio::time::advance(Duration::from_secs(31)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            registry.catalogs.lock().await.get(&key).unwrap().1.len(),
            2,
            "a newer catalog stored after the timer armed survives the earlier timer"
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        for _ in 0..100 {
            if !registry.catalogs.lock().await.contains_key(&key) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(registry.catalogs.lock().await.len(), 0, "the second snapshot expires at its own TTL");
    }

    #[tokio::test]
    async fn catalog_cache_key_includes_input_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = test_state(temp.path());
        let registry = TvRegistry::new(4);
        let input_a = crate::model::ConfigInput {
            name: Arc::from("test-tv"),
            directories: vec![Arc::from("/media-a")],
            ..crate::model::ConfigInput::default()
        };
        let input_b = crate::model::ConfigInput {
            name: Arc::from("test-tv"),
            directories: vec![Arc::from("/media-b")],
            ..crate::model::ConfigInput::default()
        };
        registry.catalogs.lock().await.insert(
            ("test-tv".to_string(), vec!["/media-a".to_string()]),
            (
                tokio::time::Instant::now(),
                Arc::new(vec![fake_entry("movie-a", "/media-a/movie.mp4", 3_600_000)]),
                Arc::new(HashMap::new()),
            ),
        );

        let (entries_a, _, directories_a) = registry.catalog_with_videos(&state, &input_a).await;
        assert_eq!(entries_a.len(), 1, "the unchanged selection hits its cached snapshot");
        assert_eq!(directories_a, vec!["/media-a".to_string()]);
        let (entries_b, _, directories_b) = registry.catalog_with_videos(&state, &input_b).await;
        assert_eq!(directories_b, vec!["/media-b".to_string()]);
        assert!(
            entries_b.is_empty(),
            "a changed selection must not hit the previous selection cache, got {} entries",
            entries_b.len()
        );
    }

    #[tokio::test]
    async fn refresh_schedule_facts_rejects_a_selection_the_channel_does_not_record() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        channel.set_app_state(Arc::downgrade(&state));
        channel.inner.lock().await.directories = vec!["/media/a".to_string()];
        state.app_config.sources.store(sources_with_dirs(&["/media/b"]));
        let entries = Arc::new(vec![fake_entry("movie-b", "/media/b/movie.mp4", 3_600_000)]);
        state.tv.catalogs.lock().await.insert(
            ("test-tv".to_string(), vec!["/media/b".to_string()]),
            (tokio::time::Instant::now(), Arc::clone(&entries), Arc::new(video_infos(&entries))),
        );

        channel.refresh_schedule_facts().await;
        {
            let inner = channel.inner.lock().await;
            let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(videos.is_empty(), "a catalog over /media/b must not install while the channel records /media/a");
        }

        channel.inner.lock().await.directories = vec!["/media/b".to_string()];
        channel.refresh_schedule_facts().await;
        let inner = channel.inner.lock().await;
        let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(videos.len(), 1, "the recorded selection installs its catalog");
        assert!(videos.contains_key("movie-b"), "the recorded selection installs its catalog");
    }

    #[tokio::test]
    async fn cancelled_ensure_runtime_keeps_pending_playout_edit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        let gate = TestGate::new();
        channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
        let mut edited = flood_channel();
        edited.schedule[0].mode = TvMode::Multiple(3);
        channel.apply_config(edited).await;
        assert!(channel.inner.lock().await.pending_playout);

        let task = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .ensure_runtime(
                        &facts_at(
                            &channel,
                            &entries,
                            &storage,
                            "viewer-s1",
                            Duration::from_secs(60),
                            Duration::from_secs(5),
                        )
                        .await,
                    )
                    .await
            })
        };
        gate.wait_entered().await;
        task.abort();
        assert!(bounded(task).await.is_err(), "the watch was cancelled inside the playout build");
        assert!(channel.inner.lock().await.pending_playout, "a cancelled build must keep the schedule edit pending");

        gate.open();
        channel
            .ensure_runtime(
                &facts_at(&channel, &entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5))
                    .await,
            )
            .await
            .unwrap();
        assert!(!channel.inner.lock().await.pending_playout, "the next watch applies the kept edit");
    }

    #[tokio::test]
    async fn restart_keeps_playout_edit_landing_during_its_build() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        let gate = TestGate::new();
        channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
        let task = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .restart(
                        &storage,
                        &entries,
                        &Arc::new(video_infos(&entries)),
                        TranscodeLimiter::new(4),
                        channel.config_generation_snapshot().await,
                        &[],
                    )
                    .await
            })
        };
        gate.wait_entered().await;
        let mut edited = flood_channel();
        edited.schedule[0].mode = TvMode::Multiple(3);
        channel.apply_config(edited).await;
        gate.open();
        bounded(task).await.unwrap().unwrap();

        assert_eq!(instances.count(), 1, "the config edit fenced the restart out of the runtime swap");
        assert!(channel.inner.lock().await.pending_playout, "an edit landing during the restart build stays pending");
    }

    #[tokio::test]
    async fn boundary_keeps_playout_edit_when_shared_facts_are_stale() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![
            fake_entry("movie-1", "/media/movie.mp4", 600_000),
            fake_entry("movie-2", "/media/movie2.mp4", 600_000),
        ];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        let mut drama = flood_channel();
        drama.schedule[0].filter = Some("Title = \"movie-1\"".to_string());
        channel.apply_config(drama.clone()).await;
        channel
            .watch_on_entries(
                &state,
                &facts_at(&channel, &entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5))
                    .await,
                &target,
            )
            .await
            .unwrap();
        assert_eq!(guide_titles(&channel, &storage, &entries, 2).await, ["movie-1", "movie-1"]);

        let mut comedy = drama.clone();
        comedy.schedule[0].filter = Some("Title = \"movie-2\"".to_string());
        channel.apply_config(comedy).await;
        boundary(&channel, "movie-1", 0).await.unwrap();
        assert!(
            channel.inner.lock().await.pending_playout,
            "facts resolved for the old filter must not consume the new filter edit"
        );
    }

    #[tokio::test]
    async fn ensure_runtime_seeds_fresh_runtime_with_old_subscriber_count() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        let (old_runtime, _candidate, _offset, _start_utc) = channel
            .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(instances.count(), 1);
        // Viewer A subscribed on the old runtime but its join future was
        // cancelled before the viewer entry landed in the channel map.
        instances.supervisor(0).seed_subscribers(1).await;
        assert_eq!(channel.viewer_count().await, 0);

        channel.apply_config(channel_1080()).await;
        let (fresh, candidate, offset, _start_utc) = channel
            .ensure_runtime(&facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(instances.count(), 2);
        assert_eq!(
            instances.supervisor(1).subscriber_count().await,
            1,
            "the fresh runtime inherits the in-flight viewer from the old runtime"
        );

        drop(JoinGuard {
            channel: Arc::downgrade(&channel),
            runtime: Arc::clone(&old_runtime),
            armed: true,
            handle: tokio::runtime::Handle::try_current().ok(),
        });
        for _ in 0..200 {
            if instances.supervisor(1).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.supervisor(1).subscriber_count().await, 0, "the cancelled join releases its count");

        channel.subscribe_current(&fresh, &candidate, offset, None).await.unwrap();
        assert_eq!(instances.supervisor(1).subscriber_count().await, 1, "viewer B keeps the channel on air");
        assert_eq!(instances.pipeline(1).starts(), 1);
    }

    #[tokio::test]
    async fn aborted_restart_still_stops_old_and_starts_fresh() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(instances.pipeline(0).starts(), 1);

        let task = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .restart(
                        &storage,
                        &entries,
                        &Arc::new(video_infos(&entries)),
                        TranscodeLimiter::new(4),
                        channel.config_generation_snapshot().await,
                        &[],
                    )
                    .await
            })
        };
        gate.wait_entered().await;
        assert_eq!(instances.count(), 2, "restart exposed the fresh runtime before stopping the old one");
        task.abort();
        gate.open();
        for _ in 0..200 {
            if instances.pipeline(0).stops() == 1 && instances.pipeline(1).starts() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.pipeline(0).stops(), 1, "the old encoder stops despite the aborted restart");
        assert_eq!(instances.pipeline(1).starts(), 1, "the fresh runtime starts despite the aborted restart");
    }

    #[tokio::test]
    async fn aborted_ensure_runtime_still_stops_replaced_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        channel
            .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(instances.count(), 1);
        channel.apply_config(channel_1080()).await;

        let task = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .ensure_runtime(&facts(
                        &entries,
                        &storage,
                        "viewer-b",
                        Duration::from_secs(60),
                        Duration::from_secs(5),
                    ))
                    .await
            })
        };
        gate.wait_entered().await;
        assert_eq!(instances.count(), 2, "the replacement runtime is exposed before the old one stops");
        task.abort();
        gate.open();

        let mut stopped = false;
        for _ in 0..200 {
            match instances.ts_supervisor(0).subscribe("movie-1", 0).await {
                Err(SupervisorError::Stopped) => {
                    stopped = true;
                    break;
                }
                Ok(()) => {
                    instances.ts_supervisor(0).unsubscribe().await;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        assert!(stopped, "the replaced runtime stops even when the watch is cancelled");
    }

    #[tokio::test]
    async fn stale_boundary_hook_does_not_swap_the_replacement_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(instances.count(), 1);
        let retired_generation = channel.inner.lock().await.runtime_generation;

        channel
            .restart(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                TranscodeLimiter::new(4),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(instances.count(), 2, "restart installed the replacement runtime");

        channel.apply_config(channel_1080()).await;
        // A boundary task the retired runtime spawned runs only now.
        channel.on_item_boundary_for(retired_generation, "movie-1", 0).await.unwrap();
        assert_eq!(instances.count(), 2, "the stale boundary must not swap the replacement runtime");
        assert_eq!(instances.pipeline(1).stops(), 0, "the replacement runtime keeps playing");
    }

    #[tokio::test]
    async fn expired_ts_viewer_does_not_evict_later_hls_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

        {
            let mut inner = channel.inner.lock().await;
            if let Some(viewer) = inner.viewers.get_mut("viewer-s1") {
                viewer.last_seen = tokio::time::Instant::now() - Duration::from_secs(120);
            }
        }
        assert_eq!(
            channel.expire_viewer("viewer-s1", Duration::from_secs(60)).await,
            Some(Duration::from_secs(60)),
            "an open TS holder never expires through the idle check"
        );
        assert_eq!(channel.viewer_count().await, 1, "the open TS holder keeps its viewer entry");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
        let flag = { channel.inner.lock().await.ts_holders.get("viewer-s1").map(|(_, inserted)| *inserted) };
        assert_eq!(flag, Some(true), "expiry leaves the TS inserted-viewer flag standing");

        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

        assert!(
            !channel.release_ts_holder("viewer-s1", false).await,
            "closing the paused TS stream keeps the HLS viewer"
        );
        assert_eq!(channel.viewer_count().await, 1, "the live HLS viewer stays joined");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
        drop(listener);
    }

    #[tokio::test]
    async fn open_ts_holder_survives_prune_until_response_drops() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();

        {
            let mut inner = channel.inner.lock().await;
            if let Some(viewer) = inner.viewers.get_mut("viewer-s1") {
                viewer.last_seen = tokio::time::Instant::now() - Duration::from_secs(120);
            }
        }
        channel.prune_viewers(Duration::from_secs(60)).await;
        assert_eq!(channel.viewer_count().await, 1, "pruning keeps the viewer of an open TS holder");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
        let flag = { channel.inner.lock().await.ts_holders.get("viewer-s1").map(|(_, inserted)| *inserted) };
        assert_eq!(flag, Some(true), "pruning leaves the TS inserted-viewer flag standing");
        assert!(channel.release_ts_holder("viewer-s1", false).await, "the last holder release ends the session");
        assert_eq!(channel.viewer_count().await, 0, "the viewer leaves when the response drops");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
        assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder is released");
        drop(listener);
    }

    #[tokio::test]
    async fn hls_leave_under_ts_holder_lets_last_ts_release_remove_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        assert_eq!(channel.viewer_count().await, 1);
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

        let listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1);

        channel.leave_viewer("viewer-s1").await;
        assert_eq!(channel.viewer_count().await, 1, "the viewer entry stays while the TS stream plays");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

        drop(listener);
        for _ in 0..200 {
            if channel.viewer_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 0, "the last TS release removes the viewer after the HLS leave");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0);
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn ts_join_cancelled_after_subscribe_releases_remuxer_subscription() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        channel.inner.lock().await.ts_transfer_gate = Some(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let ts_watch = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        gate.wait_entered().await;
        assert_eq!(instances.ts_supervisor(0).subscriber_count().await, 1, "the TS subscribe landed");

        ts_watch.abort();
        let _ = bounded(ts_watch).await;

        for _ in 0..200 {
            if instances.ts_supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            instances.ts_supervisor(0).subscriber_count().await,
            0,
            "a cancel after the subscribe unsubscribes the remuxer"
        );
        assert_eq!(instances.supervisor(0).subscriber_count().await, 0, "the encoder subscription is released");
        assert_eq!(channel.viewer_count().await, 0, "the viewer entry is released");
        assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder is released");
    }

    #[tokio::test]
    async fn restart_generation_fence_rejects_stale_playout_build() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries_old = movie_entries(600);
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries_old, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        let generation_before = channel.inner.lock().await.config_generation;

        let gate = TestGate::new();
        channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
        let old_build = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                channel
                    .ensure_playout(
                        &storage,
                        &movie_entries(600),
                        &Arc::new(video_infos(&movie_entries(600))),
                        true,
                        channel.config_generation_snapshot().await,
                        &[],
                    )
                    .await
            })
        };
        gate.wait_entered().await;

        let entries_new =
            vec![fake_entry("new-1", "/media/new-1.mp4", 600_000), fake_entry("new-2", "/media/new-2.mp4", 600_000)];
        channel
            .restart(
                &storage,
                &entries_new,
                &Arc::new(video_infos(&entries_new)),
                TranscodeLimiter::new(4),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await
            .unwrap();
        assert_eq!(instances.count(), 2);

        gate.open();
        bounded(old_build).await.unwrap();

        assert_eq!(
            channel.inner.lock().await.config_generation,
            generation_before + 1,
            "restart bumps the generation once"
        );
        assert_eq!(
            guide_titles(&channel, &storage, &entries_new, 2).await,
            ["movie-0", "new-1"],
            "the restart keeps the item on air and plays the new catalog, unoverwritten by the stale build"
        );
    }

    #[tokio::test]
    async fn restart_fenced_out_during_ensure_does_not_swap_the_runtime() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = movie_entries(3);
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        let runtime_before = channel.current_runtime().await.expect("watch installed a runtime");
        let count_before = instances.count();
        let generation_before = channel.inner.lock().await.config_generation;
        let runtime_generation_before = channel.inner.lock().await.runtime_generation;

        let gate = TestGate::new();
        channel.inner.lock().await.playout_gate = Some(Arc::clone(&gate));
        let restart_a = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                channel
                    .restart(
                        &storage,
                        &movie_entries(600),
                        &Arc::new(video_infos(&movie_entries(600))),
                        TranscodeLimiter::new(4),
                        generation_before,
                        &[],
                    )
                    .await
            })
        };
        gate.wait_entered().await;

        // A config change lands while restart A builds its
        // playout: it bumps the generation and waits for the
        // next boundary to apply.
        channel.apply_config(channel_1080()).await;
        gate.open();
        let result = bounded(restart_a).await.expect("restart task joins");
        assert!(result.is_ok(), "a fenced-out restart reports success without acting: {result:?}");

        assert_eq!(instances.count(), count_before, "the fenced restart must not build a runtime");
        let runtime_after = channel.current_runtime().await.expect("runtime stays installed");
        assert!(Arc::ptr_eq(&runtime_after, &runtime_before), "the fenced restart keeps the current runtime");
        let inner = channel.inner.lock().await;
        assert!(inner.pending_rebuild, "the config change stays pending for the next boundary");
        assert_eq!(inner.runtime_generation, runtime_generation_before, "no runtime swap happened");
        assert_eq!(inner.config_generation, generation_before + 2, "only the restart bump and the config bump landed");
    }

    #[tokio::test]
    async fn boundary_uses_storage_dir_noted_while_waiting_for_the_gate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let old_root = temp.path().join("old-root");
        let new_root = temp.path().join("new-root");
        tokio::fs::create_dir_all(&old_root).await.unwrap();
        tokio::fs::create_dir_all(&new_root).await.unwrap();
        let old_storage = old_root.to_string_lossy().into_owned();
        let new_storage = new_root.to_string_lossy().into_owned();
        let channel =
            Arc::new(TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new()));
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let (runtime0, _candidate, _offset, _start_utc) = channel
            .ensure_runtime(&TvWatchFacts {
                config_generation: 0,
                directories: Vec::new(),
                entries: &entries,
                videos: Arc::new(video_infos(&entries)),
                limiter: TranscodeLimiter::new(4),
                storage_dir: &old_storage,
                session_token: "viewer-s1",
                viewer_ttl: Duration::from_secs(60),
                wait: Duration::ZERO,
            })
            .await
            .unwrap();
        assert!(runtime0.origin().dir().starts_with(&old_root), "dir={:?}", runtime0.origin().dir());

        channel.apply_config(channel_1080()).await;
        let gate = channel.handoff_gate.lock().await;
        let boundary = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!boundary.is_finished(), "the boundary waits for the handoff gate");
        channel.note_storage_dir(&new_storage).await;
        drop(gate);
        bounded(boundary).await.unwrap().unwrap();

        let runtime1 = channel.current_runtime().await.expect("boundary installed a fresh runtime");
        assert!(
            runtime1.origin().dir().starts_with(&new_root),
            "the fresh runtime must build under the noted root: dir={:?}",
            runtime1.origin().dir()
        );
        assert!(!channel.inner.lock().await.pending_rebuild);
    }

    #[tokio::test]
    async fn watch_uses_storage_dir_noted_while_waiting_for_the_gate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let old_root = temp.path().join("old-root");
        let new_root = temp.path().join("new-root");
        tokio::fs::create_dir_all(&old_root).await.unwrap();
        tokio::fs::create_dir_all(&new_root).await.unwrap();
        let old_storage = old_root.to_string_lossy().into_owned();
        let new_storage = new_root.to_string_lossy().into_owned();
        let channel =
            Arc::new(TvChannel::new("test-tv::Prime".to_string(), Arc::from("test-tv"), flood_channel(), Vec::new()));
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let (runtime0, _candidate, _offset, _start_utc) = channel
            .ensure_runtime(&facts(&entries, &old_storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        assert!(runtime0.origin().dir().starts_with(&old_root), "dir={:?}", runtime0.origin().dir());

        // The watch snapshots the old root, then waits for the
        // handoff gate. A root-only reload landing in between
        // must govern the rebuild, not the stale snapshot.
        let gate = channel.handoff_gate.lock().await;
        let watch = {
            let channel = Arc::clone(&channel);
            let old_storage = old_storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .ensure_runtime(&TvWatchFacts {
                        config_generation: 0,
                        directories: Vec::new(),
                        entries: &entries,
                        videos: Arc::new(video_infos(&entries)),
                        limiter: TranscodeLimiter::new(4),
                        storage_dir: &old_storage,
                        session_token: "viewer-s1",
                        viewer_ttl: Duration::from_secs(60),
                        wait: Duration::ZERO,
                    })
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!watch.is_finished(), "the watch waits for the handoff gate");
        channel.note_storage_dir(&new_storage).await;
        drop(gate);

        let (runtime1, _candidate, _offset, _start_utc) = bounded(watch).await.unwrap().unwrap();
        assert!(
            runtime1.origin().dir().starts_with(&new_root),
            "the rebuild must build under the noted root: dir={:?}",
            runtime1.origin().dir()
        );
        assert_eq!(
            channel.inner.lock().await.storage_dir,
            new_storage,
            "the stale snapshot must not overwrite the noted root"
        );
    }

    #[tokio::test]
    async fn save_playout_file_after_stop_does_not_recreate_deleted_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        let directory = TvChannel::playout_directory(&storage);
        let file_name = channel.playout_file_name();
        let path = directory.join(&file_name);
        assert!(path.exists(), "the watch saved the playout file");
        let (shared, generation, data) = {
            let inner = channel.inner.lock().await;
            let shared = inner.playout.as_ref().expect("playout installed").clone();
            let (generation, data) = {
                let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (guard.mutation_generation(), guard.data().clone())
            };
            (shared, generation, data)
        };
        assert!(channel.save_playout_file(&directory, &file_name, &shared, generation, &data).await);

        channel.remove_playout_file(&storage).await;
        assert!(!path.exists(), "removal deletes the playout file");
        channel.stop(&storage).await;
        assert!(!channel.save_playout_file(&directory, &file_name, &shared, generation, &data).await);
        assert!(!path.exists(), "a stopped channel must not recreate its playout file");
    }

    #[tokio::test]
    async fn unchanged_catalog_reuses_the_cached_video_map() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = movie_entries(3);
        let videos = Arc::new(video_infos(&entries));

        channel
            .ensure_playout(&storage, &entries, &videos, false, channel.config_generation_snapshot().await, &[])
            .await
            .expect("playout builds");
        let first = {
            let inner = channel.inner.lock().await;
            let slot = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(&slot)
        };
        channel
            .ensure_playout(&storage, &entries, &videos, false, channel.config_generation_snapshot().await, &[])
            .await
            .expect("playout stays");
        let second = {
            let inner = channel.inner.lock().await;
            let slot = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(&slot)
        };
        assert!(Arc::ptr_eq(&first, &second), "an unchanged catalog reuses the same video map Arc");
        assert_eq!(second.len(), 3);
        assert_eq!(second.get("movie-1").map(|info| info.title.as_str()), Some("movie-1"));
        assert_eq!(second.get("movie-1").map(|info| info.duration_ms), Some(600_000));
    }

    #[tokio::test]
    async fn cancelled_ensure_runtime_keeps_handoff_gate_until_old_runtime_stops() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        channel
            .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
            .await
            .unwrap();
        channel.apply_config(channel_1080()).await;

        let task = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .ensure_runtime(&facts(
                        &entries,
                        &storage,
                        "viewer-b",
                        Duration::from_secs(60),
                        Duration::from_secs(5),
                    ))
                    .await
            })
        };
        gate.wait_entered().await;
        task.abort();
        let _ = bounded(task).await;
        assert!(
            channel.handoff_gate.try_lock().is_err(),
            "the handoff gate stays held by the detached stop after the caller is cancelled"
        );
        gate.open();
        for _ in 0..200 {
            if channel.handoff_gate.try_lock().is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(channel.handoff_gate.try_lock().is_ok(), "the gate frees once the detached stop completes");
        assert!(
            matches!(instances.ts_supervisor(0).subscribe("movie-1", 0).await, Err(SupervisorError::Stopped)),
            "the replaced runtime is stopped"
        );
    }

    #[tokio::test]
    async fn cancelled_restart_keeps_handoff_gate_until_handoff_completes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        let task = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .restart(
                        &storage,
                        &entries,
                        &Arc::new(video_infos(&entries)),
                        TranscodeLimiter::new(4),
                        channel.config_generation_snapshot().await,
                        &[],
                    )
                    .await
            })
        };
        gate.wait_entered().await;
        task.abort();
        let _ = bounded(task).await;
        assert!(
            channel.handoff_gate.try_lock().is_err(),
            "the handoff gate stays held by the detached handoff after the caller is cancelled"
        );
        gate.open();
        for _ in 0..200 {
            if instances.pipeline(0).stops() == 1 && instances.pipeline(1).starts() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(instances.pipeline(0).stops(), 1);
        assert_eq!(instances.pipeline(1).starts(), 1);
        assert!(channel.handoff_gate.try_lock().is_ok(), "the gate frees once the detached handoff completes");
    }

    #[tokio::test]
    async fn restart_reports_unavailable_when_detached_handoff_panics() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        instances.set_pipeline_panic_on_start(true);

        let result = channel
            .restart(
                &storage,
                &entries,
                &Arc::new(video_infos(&entries)),
                TranscodeLimiter::new(4),
                channel.config_generation_snapshot().await,
                &[],
            )
            .await;
        assert!(
            matches!(result, Err(TvWatchError::Unavailable(_))),
            "a panicked detached handoff reports unavailable, got {result:?}"
        );
    }

    #[tokio::test]
    async fn hls_join_between_ts_join_and_holder_registration_keeps_hls_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        channel.inner.lock().await.ts_join_gate = Some(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let ts_watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        gate.wait_entered().await;

        let user = target_user();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        gate.open();
        let listener = bounded(ts_watch).await.unwrap().unwrap();
        drop(listener);
        for _ in 0..200 {
            let holders_empty = channel.inner.lock().await.ts_holders.is_empty();
            if holders_empty {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder released");
        assert_eq!(channel.viewer_count().await, 1, "the live HLS viewer survives the TS drop");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);
    }

    #[tokio::test]
    async fn ts_holder_release_racing_hls_join_keeps_hls_viewer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        channel.inner.lock().await.ts_release_gate = Some(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        let listener = channel
            .watch_ts_on_entries(&facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::ZERO))
            .await
            .unwrap();
        drop(listener);
        gate.wait_entered().await;

        // An HLS poll joins the same session while the TS release is parked
        // between its holder decision and the viewer removal.
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        gate.open();
        // Settle: a wrongful leave unsubscribes the encoder supervisor.
        for _ in 0..200 {
            if instances.supervisor(0).subscriber_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.inner.lock().await.ts_holders.len(), 0, "the TS holder released");
        assert_eq!(channel.viewer_count().await, 1, "the HLS viewer that joined during the release survives");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1, "the HLS subscription survives");
    }

    #[tokio::test]
    async fn ts_subscribe_on_retired_runtime_retries_on_the_replacement() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let ts_join_gate = TestGate::new();
        channel.inner.lock().await.ts_join_gate = Some(Arc::clone(&ts_join_gate));
        let stop_gate = TestGate::new();
        instances.set_stop_gate(Arc::clone(&stop_gate));
        let ts_sub_gate = TestGate::new();
        instances.set_ts_subscribe_gate(Arc::clone(&ts_sub_gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let ts_watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(60),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        ts_join_gate.wait_entered().await;

        // The boundary handoff swaps the runtime and parks while the old
        // runtime stops, holding the handoff gate.
        channel.inner.lock().await.pending_rebuild = true;
        let boundary_task = {
            let channel = Arc::clone(&channel);
            tokio::spawn(async move { boundary(&channel, "movie-1", 0).await })
        };
        stop_gate.wait_entered().await;

        ts_join_gate.open();
        for _ in 0..50 {
            if ts_sub_gate.entered() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ts_sub_gate.entered(), "the TS subscribe runs while the handoff stop is parked");

        stop_gate.open();
        ts_sub_gate.open();
        bounded(boundary_task).await.expect("boundary task").expect("boundary handoff");
        let listener = bounded(ts_watch).await.expect("ts watch").expect("ts listener");
        let current = channel.current_runtime().await.expect("current runtime");
        assert!(Arc::ptr_eq(&listener.guard.runtime, &current), "TS listener lands on the replacement runtime");
        assert_eq!(
            instances.ts_supervisor(0).subscriber_count().await,
            0,
            "the retired runtime keeps no TS subscriber"
        );
        assert_eq!(instances.ts_supervisor(1).subscriber_count().await, 1, "the replacement carries the TS subscriber");
        assert_eq!(instances.ts_pipeline(1).starts(), 1, "the replacement remuxer started for the TS viewer");
    }

    #[tokio::test(start_paused = true)]
    async fn ts_startup_keeps_encoder_subscription_past_viewer_ttl() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let gate = TestGate::new();
        instances.set_ts_subscribe_gate(Arc::clone(&gate));
        let storage = temp.path().to_string_lossy().into_owned();

        let ts_watch = {
            let channel = Arc::clone(&channel);
            let storage = storage.clone();
            tokio::spawn(async move {
                let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
                channel
                    .watch_ts_on_entries(&facts(
                        &entries,
                        &storage,
                        "viewer-s1",
                        Duration::from_secs(10),
                        Duration::ZERO,
                    ))
                    .await
            })
        };
        gate.wait_entered().await;

        // Startup outlasts the viewer TTL: the pending join still owns
        // the encoder subscription.
        tokio::time::sleep(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        assert_eq!(channel.viewer_count().await, 1, "pending TS startup is not expired");
        assert_eq!(instances.supervisor(0).subscriber_count().await, 1);

        gate.open();
        let listener = bounded(ts_watch).await.expect("ts watch").expect("ts listener");
        drop(listener);
        for _ in 0..100 {
            if channel.viewer_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(channel.viewer_count().await, 0, "the dropped listener releases the viewer");
    }

    #[tokio::test]
    async fn save_after_replacement_does_not_mark_replaced_playout_saved() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();

        let directory = TvChannel::playout_directory(&storage);
        let file_name = channel.playout_file_name();
        let (shared, old_generation, old_data) = {
            let inner = channel.inner.lock().await;
            let shared = inner.playout.as_ref().expect("playout installed").clone();
            let snapshot = {
                let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (guard.mutation_generation(), guard.data().clone())
            };
            (shared, snapshot.0, snapshot.1)
        };
        // A replacement lands with the same mutation generation but
        // different data, still unsaved.
        let replacement_entries = vec![fake_entry("movie-2", "/media/movie-2.mp4", 3_600_000)];
        let channel_config = channel.inner.lock().await.channel.clone();
        let facts = channel.resolve_schedule_facts(&channel_config, &replacement_entries);
        let built = build_playout(&channel_config, &facts, Some(&old_data), now_ms(), true, &channel.id);
        assert_ne!(built.data(), &old_data);
        *shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = built;

        assert!(
            !channel.save_playout_file(&directory, &file_name, &shared, old_generation, &old_data).await,
            "a stale snapshot is rejected before writing"
        );
        assert!(
            shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
            "the older save must not mark the replaced playout clean"
        );

        let (generation, data) = {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.mutation_generation(), guard.data().clone())
        };
        assert!(channel.save_playout_file(&directory, &file_name, &shared, generation, &data).await);
        assert!(
            !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
            "saving the current snapshot marks it clean"
        );
        assert_eq!(
            TvPlayout::load(&directory, &file_name).await.expect("saved playout loads").as_ref(),
            Some(&data),
            "the current snapshot is the one on disk"
        );
    }

    #[tokio::test]
    async fn root_change_dirties_playout_and_save_to_old_root_stays_dirty() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];
        let user = target_user();
        let target = TvPlaylistTarget {
            base_url: "http://127.0.0.1:8080",
            user: &user,
            target_id: 1,
            input_id: 7,
            virtual_id: 42,
            session_token: "viewer-s1",
        };
        channel
            .watch_on_entries(
                &state,
                &facts(&entries, &storage, "viewer-s1", Duration::from_secs(60), Duration::from_secs(5)),
                &target,
            )
            .await
            .unwrap();
        let shared = channel.inner.lock().await.playout.clone().expect("playout installed");
        assert!(
            !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
            "the watch saved the snapshot clean"
        );

        let new_root = temp.path().join("new-root");
        let new_storage = new_root.to_string_lossy().into_owned();
        channel.note_storage_dir(&new_storage).await;
        assert!(
            shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
            "a root change dirties the checkpoint for transfer to the new root"
        );

        // A save landing under the old root (captured before the
        // move) writes there but must not mark the snapshot clean.
        let (generation, data) = {
            let guard = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.mutation_generation(), guard.data().clone())
        };
        let old_directory = TvChannel::playout_directory(&storage);
        let file_name = channel.playout_file_name();
        assert!(channel.save_playout_file(&old_directory, &file_name, &shared, generation, &data).await);
        assert!(
            shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
            "saving to the retired root must not mark the snapshot clean"
        );

        let new_directory = TvChannel::playout_directory(&new_storage);
        assert!(channel.save_playout_file(&new_directory, &file_name, &shared, generation, &data).await);
        assert!(
            !shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_dirty(),
            "saving to the current root marks the snapshot clean"
        );
        assert!(new_directory.join(&file_name).exists(), "the checkpoint landed under the new root");
    }

    #[tokio::test]
    async fn stale_watch_after_restart_cannot_overwrite_shared_videos() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, _instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let old_entries = vec![fake_entry("movie-old", "/media/movie-old.mp4", 3_600_000)];
        let new_entries = vec![fake_entry("movie-new", "/media/movie-new.mp4", 3_600_000)];
        // Snapshot taken before the catalog fetch of a watch that
        // reads the old catalog.
        let stale_generation = channel.config_generation_snapshot().await;

        let generation = channel.config_generation_snapshot().await;
        channel
            .restart(
                &storage,
                &new_entries,
                &Arc::new(video_infos(&new_entries)),
                TranscodeLimiter::new(4),
                generation,
                &[],
            )
            .await
            .unwrap();
        channel.apply_config(channel_1080()).await;

        let position = channel
            .ensure_playout(&storage, &old_entries, &Arc::new(video_infos(&old_entries)), true, stale_generation, &[])
            .await;
        assert_eq!(position.map(|(candidate, _, _)| candidate), Some("movie-new".to_string()));
        let inner = channel.inner.lock().await;
        let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut keys: Vec<&str> = videos.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["movie-new"], "the stale watch must not overwrite the shared videos");
        assert!(inner.pending_playout, "the stale watch must not consume the pending edit");
    }

    #[tokio::test]
    async fn ensure_runtime_reports_unavailable_when_detached_stop_panics() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (_state, _registry, channel, instances) = fake_channel(temp.path(), 2).await;
        let storage = temp.path().to_string_lossy().into_owned();
        let entries = vec![fake_entry("movie-1", "/media/movie.mp4", 3_600_000)];

        channel
            .ensure_runtime(&facts(&entries, &storage, "viewer-a", Duration::from_secs(60), Duration::from_secs(5)))
            .await
            .unwrap();
        channel.apply_config(channel_1080()).await;
        instances.runtime(0).set_panic_on_stop(true);

        let generation = channel.inner.lock().await.config_generation;
        let mut watch_facts = facts(&entries, &storage, "viewer-b", Duration::from_secs(60), Duration::from_secs(5));
        watch_facts.config_generation = generation;
        let result = channel.ensure_runtime(&watch_facts).await;
        assert!(matches!(result, Err(TvWatchError::Unavailable(_))), "a panicked detached stop reports unavailable");
    }

    #[test]
    fn anchored_guide_cursor_preserves_unseen_programmes_even_after_first_item_prunes() {
        let items: Vec<tuliprox_channels::TvPlayoutItem> = (0..5)
            .map(|i| tuliprox_channels::TvPlayoutItem {
                candidate_id: format!("show-{i}"),
                kind: TvItemKind::Scheduled,
                start_utc_ms: 1_000_000 + i * 600_000,
                duration_ms: 600_000,
                schedule_index: Some(0),
            })
            .collect();
        let videos = HashMap::new();
        let anchor = 1_000_000;
        let page1 = paginate_guide_items(
            "tv::Prime",
            "Prime".to_string(),
            None,
            anchor,
            1,
            0,
            2,
            None,
            &slice_guide_items(&items, &videos, anchor, None, 1),
        );
        assert_eq!(page1.items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), vec!["show-0", "show-1"]);
        assert!(page1.items[0].is_current);

        // show-0 ends and is pruned before the operator clicks Next.
        let cursor = page1.items.last().expect("page1 last").stop_utc_ms;
        let live_now = 1_650_000;
        let page2 = paginate_guide_items(
            "tv::Prime",
            "Prime".to_string(),
            None,
            live_now,
            1,
            2,
            2,
            Some(cursor),
            &slice_guide_items(&items[1..], &videos, live_now, Some(anchor), 1),
        );
        assert_eq!(
            page2.items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
            vec!["show-2", "show-3"],
            "cursor paging must not skip show-2 when show-0 disappears"
        );
        assert_eq!(page2.offset, 1);
        assert_eq!(page2.total, 4);
    }
}
