use crate::{
    active_provider_manager::{ConnectionKind, ProviderReleaseSnapshot},
    connection_manager::CleanupEvent,
    failover_group::FailoverBudget,
    ActiveProviderManager, EventManager,
};
use arc_swap::ArcSwapOption;
use lru::LruCache;
use shared::model::{StreamChannel, StreamInfo, StreamMemberInfo, UserConnectionPermission};
use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    net::SocketAddr,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{mpsc, Mutex, Notify, RwLock};
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::{Fingerprint, ProxyUserCredentials};
use tuliprox_repository::GeoIp;

/// Capacity of the per-user divergence cache. A constant so the conversion
/// cannot fail at runtime.
const DIVERGENCE_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();

const USER_GC_TTL: u64 = 900;
// 15 Min
const USER_CON_TTL: u64 = 1_800;
// 30 minutes
const USER_SESSION_LIMIT: usize = 50;
/// Creation grace for a header binding: a binding younger than this stays
/// alive without a session, so the session insert that follows the bind
/// cannot lose it to a GC run in between.
const TP_BINDING_GRACE_SECS: u64 = 60;
/// How long a closed direct archive that is being opened again is kept from parallel requests.
const ARCHIVE_REOPEN_GRACE_SECS: u64 = 10;

const ANON_SOCKET_TTL: u64 = 300;
// 5 Min
const DEFAULT_ACTIVE_SOCKET_TTL_SECS: u64 = 90;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingProviderReason {
    GraceHold,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingProviderWakeSource {
    Activated,
    Timeout,
    CapacityNotify,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingProviderState {
    pub reason_code: PendingProviderReason,
    pub created_at: u64,
    pub deadline: u64,
    pub version: u64,
    pub wake_source: Option<PendingProviderWakeSource>,
}

/// Fence captured when a grace timeout is armed: the provisional
/// lifecycle and the version it carried at arming time. A timeout
/// resolves only while the session still carries this exact fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraceResolutionFence {
    GraceActive(u64),
    /// Pending-provider fence: the pending data version plus the
    /// session transition version at arming time. A same-token
    /// adoption advances only the transition version, so checking
    /// the data version alone would let a stale timer resolve the
    /// adopted session.
    PendingProvider {
        version: u64,
        transition_version: u64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PlaybackLifecycle {
    #[default]
    Prepared,
    /// Waiting for a provider slot (`GraceMode::Hold`). The `data` field holds the pending state.
    PendingProvider {
        data: PendingProviderState,
    },
    Active,
    /// Provisional counted state for `GraceMode::Instant`. Counts against limits immediately
    /// while the grace window resolves (success -> Active, failure -> Expired).
    GraceActive,
    Preserved,
    Expired,
}

static NEXT_SESSION_INCARNATION: AtomicU64 = AtomicU64::new(1);

/// The session object and provider binding a finite resource request was authorized for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionIdentity {
    pub incarnation: u64,
    pub binding_generation: u64,
}

/// Notifications collected while the connection write lock is held and delivered after release.
#[derive(Default)]
pub(crate) struct DeferredWakes {
    pending: std::sync::Mutex<Vec<Arc<Notify>>>,
    has_pending: AtomicBool,
}

/// Wakes the in-flight requests of one session when it ends or switches accounts.
///
/// Only the session stored in the connection table owns the signal: dropping it, by any removal
/// path, signals the end. Snapshot clones share the notification but never signal on drop.
pub struct SessionChangeSignal {
    notify: Arc<Notify>,
    deferred: Option<Arc<DeferredWakes>>,
    owner: bool,
}

/// Provider session headers of one playback session for one target URL.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionProviderHeaders {
    /// The session ended, was replaced or switched provider accounts.
    NoSession,
    /// The session is valid but has no headers for the target.
    NoHeaders,
    Headers(HashMap<String, String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberBinding {
    pub group_vid: u32,
    pub member_vid: u32,
    pub member_index: usize,
    pub input_name: Arc<str>,
    pub member_title: Arc<str>,
    pub provider: Arc<str>,
}

impl MemberBinding {
    pub fn to_stream_member_info(&self) -> StreamMemberInfo {
        StreamMemberInfo {
            title: Arc::clone(&self.member_title),
            input_name: Arc::clone(&self.input_name),
            provider: Arc::clone(&self.provider),
            member_vid: Some(self.member_vid),
        }
    }
}

/// Per-user-session timeline rebase state for legacy (non-cache) HLS failover groups. After a
/// member switch the client media sequence continues monotonically and a discontinuity marks the
/// switch point; the discontinuity sequence advances once the boundary leaves the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LegacyHlsRebase {
    /// Added to the current member's upstream `EXT-X-MEDIA-SEQUENCE` to keep the client timeline
    /// monotonic across a switch.
    pub media_sequence_offset: i64,
    /// Client media sequence of the last served segment; the next member starts at this + 1.
    pub last_served_sequence: u64,
    /// Client media sequence the last served window started at. A response is older than the
    /// committed timeline when its window starts before this value; an identical re-serve starts
    /// at it and is served.
    pub last_served_start: u64,
    /// Client `EXT-X-DISCONTINUITY-SEQUENCE` of the last served window; never decreases.
    pub discontinuity_sequence: u64,
    /// Upstream `EXT-X-DISCONTINUITY-SEQUENCE` of the last served window; its advances are added to
    /// the client value while the same member keeps serving.
    pub upstream_discontinuity_sequence: Option<u64>,
    /// Client media sequence of the last discontinuity boundary, while it is still in the window.
    pub discontinuity_boundary_seq: Option<u64>,
    /// Insert an `EXT-X-DISCONTINUITY` before the first segment of the next manifest serve.
    pub insert_discontinuity: bool,
    /// The member changed; the next media serve starts after `last_served_sequence` with a discontinuity.
    pub pending_member_rebase: bool,
    /// Bumped on every plan that changes the timeline. A request compares it with the value it saw
    /// before downloading a playlist, so a late response for an older upstream window cannot remap
    /// media another request already committed.
    pub commit_generation: u64,
    /// Cooldown timestamp for manual member switches on this legacy playback session.
    pub last_manual_switch: Option<tokio::time::Instant>,
}

#[derive(Clone, Debug)]
pub struct UserSession {
    pub token: String,
    pub playback_id: Option<Arc<str>>,
    pub transition_version: u64,
    pub virtual_id: u32,
    pub provider: Arc<str>,
    pub stream_url: Arc<str>,
    pub provider_session_headers: HashMap<String, String>,
    /// Origin (`scheme://host:port`) whose response set `provider_session_headers`; `None` when unknown.
    pub provider_session_headers_host: Option<String>,
    /// Shared copy-on-write so per-request session snapshots do not copy the cookie jar.
    pub provider_session_cookies: Arc<crate::ProviderSessionCookieStore>,
    /// Unique per session object, so a reused token never authorizes requests of an older session.
    pub incarnation: u64,
    /// Bumped on every provider account switch and on every actual member binding change; child
    /// URLs belong to the account and member that issued them.
    pub binding_generation: u64,
    pub change_signal: SessionChangeSignal,
    /// Shared with the response body so media confirmation survives a released VOD lease.
    pub media_started: Arc<AtomicBool>,
    /// The archive is delivered as one body, so a closed client connection means nobody is watching.
    /// Stays false for HLS archives, which have no open connection between two segments.
    pub direct_archive: bool,
    /// When a request started to open the closed direct archive again. A request that fails leaves it set,
    /// so the protection it gives ends after `ARCHIVE_REOPEN_GRACE_SECS`.
    pub archive_reopened_at: Option<u64>,
    /// Stable suffix appended to upstream User-Agent headers for this playback session.
    pub user_agent_stream_index: Option<u64>,
    pub addr: SocketAddr,
    /// Forwarded client IP from the creating request; empty when unknown.
    pub client_ip: String,
    pub socket_bound: bool,
    pub active_addrs: Vec<SocketAddr>,
    pub ts: u64,
    pub started_at: u64,
    pub permission: UserConnectionPermission,
    pub connection_kind: Option<ConnectionKind>,
    pub lifecycle: PlaybackLifecycle,
    pub member_binding: Option<MemberBinding>,
    /// Legacy HLS failover-group timeline rebase state, next to `member_binding`.
    pub legacy_rebase: Option<LegacyHlsRebase>,
    /// Incident budget for legacy HLS failover-group runtime switches.
    pub legacy_failover_budget: Option<FailoverBudget>,
    /// A legacy segment request of the bound member failed hard (404/410/5xx); the next manifest
    /// refresh switches the member instead of serving it again.
    pub member_failed_on_segment: bool,
    /// Monotonic failure counter for legacy HLS group members; bumped on every segment failure so an
    /// in-flight poll that finishes after the failure cannot clear it.
    pub member_failure_generation: u64,
    /// Single-flight guard for the legacy runtime member switch; one switch per session at a time.
    pub legacy_switch_in_flight: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionRejectionReason {
    UserConnectionsExhausted,
    RecentEvictionReentry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionAdmission {
    permission: UserConnectionPermission,
    kind: Option<ConnectionKind>,
    rejection_reason: Option<AdmissionRejectionReason>,
}

#[derive(Debug)]
pub enum StreamRequestDetach {
    NotFound,
    Retained(StreamInfo),
    Preserved(StreamInfo),
    Removed(StreamInfo),
}

/// How long an ended session token blocks its recreation from a sealed playlist token.
const ENDED_SESSION_RECREATE_BLOCK: Duration = Duration::from_mins(10);

pub struct ReleasedConnection {
    pub addr_removed: bool,
    pub removed_streams: Vec<StreamInfo>,
    pub disconnected_users: Vec<String>,
}

/// Identity of the session whose admission authorized a finite resource request.
#[derive(Clone, Copy, Debug)]
pub struct PlaybackSessionRegistration {
    pub identity: SessionIdentity,
    pub enforce_limits: bool,
    pub grace_admitted: bool,
}

pub struct ActiveUserConnectionParams<'a> {
    pub uid: u32,
    pub meter_uid: u32,
    pub username: &'a str,
    pub max_connections: u32,
    pub soft_connections: u16,
    pub connection_kind: ConnectionKind,
    pub priority: i8,
    pub soft_priority: i8,
    pub fingerprint: &'a Fingerprint,
    pub provider: Arc<str>,
    pub stream_channel: &'a StreamChannel,
    pub user_agent: Cow<'a, str>,
    pub session_token: Option<&'a str>,
    pub history: HistoryDecision,
}

/// Whether the history records a stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryDecision {
    pub record: bool,
    /// Only a connect can turn the history on for a stream that is known already.
    pub is_connect: bool,
}

pub struct CreateUserSessionParams<'a> {
    pub user: &'a ProxyUserCredentials,
    pub session_token: &'a str,
    pub virtual_id: u32,
    pub provider: &'a str,
    pub stream_url: &'a str,
    pub addr: &'a SocketAddr,
    pub client_ip: &'a str,
    pub connection_permission: UserConnectionPermission,
    pub connection_kind: Option<ConnectionKind>,
    pub socket_bound: bool,
}

pub struct ActiveUserManager {
    grace_period_millis: AtomicU64,
    grace_period_timeout_secs: AtomicU64,
    adaptive_session_ttl_secs: AtomicU64,
    log_active_user: AtomicBool,
    next_user_agent_stream_index: AtomicU64,
    gc_ts: Option<AtomicU64>,
    connections: RwLock<UserConnections>,
    adaptive_expiry_queue: Arc<Mutex<BinaryHeap<Reverse<AdaptiveExpiryEntry>>>>,
    adaptive_expiry_index: Arc<Mutex<HashMap<AdaptiveExpiryKey, u64>>>,
    adaptive_expiry_notify: Arc<Notify>,
    adaptive_expiry_cancel: CancellationToken,
    adaptive_expiry_worker_started: AtomicBool,
    event_manager: Arc<EventManager>,
    geo_ip: Arc<ArcSwapOption<GeoIp>>,
    last_logged_user_count: AtomicUsize,
    last_logged_user_connection_count: AtomicUsize,
    cleanup_tx: tokio::sync::OnceCell<mpsc::Sender<CleanupEvent>>,
    provider_manager: tokio::sync::OnceCell<Arc<ActiveProviderManager>>,
    shared_stream_manager: tokio::sync::OnceCell<std::sync::Weak<crate::streams::SharedStreamManager>>,
    transition_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    // An evicted stream can keep its provider slot after its user count is released.
    // Retain the handoff across bounded admission attempts until the slot is gone.
    pending_provider_releases: Mutex<HashMap<String, ProviderReleaseSnapshot>>,
    pub dropped_cleanup_events: AtomicU64,
    reentry_suppressed_total: AtomicU64,
    divergence_cache: Mutex<LruCache<String, DivergenceEntry>>,
    divergence_cooldown_secs: u64,
    // Session change signals raised under the write lock, delivered once it is released.
    deferred_wakes: Arc<DeferredWakes>,
    stream_switch_cooldowns: std::sync::Mutex<HashMap<(String, u32), tokio::time::Instant>>,
}

#[cfg(test)]
mod tests;

mod activity;
mod admission;
mod connections;
mod eviction;
mod expiry;
mod observability;
mod provider_headers;
mod requests;
mod session_lifecycle;

#[cfg(test)]
use self::observability::divergence_key;
#[cfg(test)]
use self::observability::DivergenceKind;
pub use self::{
    activity::ResolvedIdentity,
    connections::MANUAL_SWITCH_RECONNECT_TTL,
    eviction::EvictionOutcome,
    observability::SharedStreamProviderProjection,
    session_lifecycle::{next_session_incarnation, PlaceholderCleanupGuard},
};
use self::{
    connections::{
        create_socket_reentry_guard_key, decide_connection_kind, url_host_key, PromotionAction, SocketRegistration,
        UserConnectionCounts, UserConnectionData, UserConnections, UserConnectionsWriteGuard,
    },
    expiry::{AdaptiveExpiryEntry, AdaptiveExpiryKey},
    observability::DivergenceEntry,
    requests::StreamRequestClaim,
    session_lifecycle::{
        get_adaptive_session_ttl_secs, release_session_addr, remember_session_addr, stream_history_session_id,
        uses_session_reentry_guard, UserSessionParams,
    },
};
