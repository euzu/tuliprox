//! Provider configuration, allocation and the handle that represents a claim.
//!
//! These are the value types of provider brokerage: what a provider is, whether
//! one is available, and the handle a caller holds while using it. The manager
//! that allocates them stays in `api`; these do not, because playlist processing
//! passes them around and would otherwise have to name the API layer.

use crate::{
    model::{is_input_expired, ConfigInput, ConfigInputAlias, ConfigInputFlags, InputUserInfo},
    utils::debug_if_enabled,
};
use log::debug;
use shared::{
    model::{InputType, ProviderAccountIdentity, ProviderAccountInfoSource, ProxyUserStatus},
    utils::sanitize_sensitive_info,
    write_if_some,
};
use std::{
    fmt,
    net::SocketAddr,
    ops::Deref,
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Address of the client holding a provider connection.
pub type ClientConnectionId = SocketAddr;
/// Identifier of one allocation within a provider's lineup.
pub type AllocationId = u64;

#[derive(Debug, Clone)]
pub enum ProviderAllocation {
    Exhausted,
    Available(Arc<ProviderConfig>),
    GracePeriod(Arc<ProviderConfig>),
}

impl ProviderAllocation {
    /// The provider this allocation landed on, if it landed on one.
    ///
    /// Both success variants carry a provider and callers that only need
    /// "which one" should not have to match on why it was granted.
    #[must_use]
    pub fn provider(&self) -> Option<&Arc<ProviderConfig>> {
        match self {
            Self::Exhausted => None,
            Self::Available(config) | Self::GracePeriod(config) => Some(config),
        }
    }

    pub fn short_key(&self) -> &str {
        match self {
            ProviderAllocation::Exhausted => "exhausted",
            ProviderAllocation::Available(_) => "available",
            ProviderAllocation::GracePeriod(_) => "grace_period",
        }
    }

    pub fn new_available(config: Arc<ProviderConfig>) -> Self { ProviderAllocation::Available(config) }

    pub fn new_grace_period(config: Arc<ProviderConfig>) -> Self { ProviderAllocation::GracePeriod(config) }

    pub fn get_provider_name(&self) -> Option<Arc<str>> {
        match self {
            ProviderAllocation::Exhausted => None,
            ProviderAllocation::Available(ref cfg) | ProviderAllocation::GracePeriod(ref cfg) => Some(cfg.name.clone()),
        }
    }

    pub fn get_provider_id(&self) -> Option<u16> {
        match self {
            ProviderAllocation::Exhausted => None,
            ProviderAllocation::Available(ref cfg) | ProviderAllocation::GracePeriod(ref cfg) => Some(cfg.id),
        }
    }

    pub fn get_provider_config(&self) -> Option<Arc<ProviderConfig>> {
        match self {
            ProviderAllocation::Exhausted => None,
            ProviderAllocation::Available(ref cfg) | ProviderAllocation::GracePeriod(ref cfg) => Some(Arc::clone(cfg)),
        }
    }

    pub fn release(&self) {
        match &self {
            ProviderAllocation::Exhausted => {}
            ProviderAllocation::Available(config) | ProviderAllocation::GracePeriod(config) => {
                config.release();
            }
        }
    }

    #[inline]
    pub fn is_unlimited_provider(&self) -> bool {
        matches!(self, Self::Available(c) | Self::GracePeriod(c) if c.is_unlimited())
    }
}

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLifecycle {
    Opening,
    Active,
    Closing,
    Closed,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCloseReason {
    Unspecified = 0,
    Superseded = 1,
    PriorityPreempted = 2,
    ClientClosed = 3,
    IdleTimeout = 4,
    ProviderError = 5,
    Shutdown = 6,
}

impl ProviderCloseReason {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Superseded,
            2 => Self::PriorityPreempted,
            3 => Self::ClientClosed,
            4 => Self::IdleTimeout,
            5 => Self::ProviderError,
            6 => Self::Shutdown,
            _ => Self::Unspecified,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderHandle {
    pub playback_request_id: Option<super::PlaybackRequestId>,
    /// Exact provider binding incarnation this handle was acquired under. A delayed
    /// detach/clear must present this tag to release the slot; a bare generation or
    /// owner lookup is not enough because a recreated lease can reuse generation `1`.
    pub binding_tag: Option<super::ProviderBindingTag>,
    pub client_id: ClientConnectionId,
    pub allocation_id: AllocationId,
    pub allocation: ProviderAllocation,
    // Token to cancel the background task (e.g. internal probe) if preempted
    pub cancel_token: Option<CancellationToken>,
    pub completion_token: Option<CancellationToken>,
    pub close_reason: Arc<AtomicU8>,
    pub open_generation: u64,
}

impl ProviderHandle {
    pub fn new(
        client_id: ClientConnectionId,
        allocation_id: AllocationId,
        allocation: ProviderAllocation,
        cancel_token: Option<CancellationToken>,
    ) -> Self {
        Self {
            client_id,
            allocation_id,
            allocation,
            cancel_token,
            completion_token: None,
            close_reason: Arc::new(AtomicU8::new(ProviderCloseReason::Unspecified as u8)),
            playback_request_id: None,
            binding_tag: None,
            open_generation: 0,
        }
    }

    pub fn set_close_reason(&self, reason: ProviderCloseReason) {
        let _ = self.close_reason.compare_exchange(
            ProviderCloseReason::Unspecified as u8,
            reason as u8,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }

    pub fn get_close_reason(&self) -> ProviderCloseReason {
        ProviderCloseReason::from_u8(self.close_reason.load(Ordering::Acquire))
    }
}

pub type ProviderConnectionChangeCallback = Arc<dyn Fn(&Arc<str>, usize) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub enum ProviderConfigAllocation {
    Exhausted,
    Available,
    GracePeriod,
}

#[derive(Debug, Default, Clone)]
pub struct ProviderConfigConnection {
    pub current_connections: usize,
    pub grace_started_at: Option<Instant>,
    pub health_status: Option<ProviderAccountObservation>,
    pub pending_health: Option<ProviderAccountObservation>,
    /// Set after an authorization failure; the expiry worker checks the account within its own throttle.
    pub probe_requested: bool,
    /// Consecutive stream-open failures that were not a status change (HTTP 401/403/429 at open).
    pub transient_failures: u32,
    /// While set and in the future, the account takes no new streams. Cleared by a successful stream open.
    pub cooldown_until: Option<Instant>,
}

impl ProviderConfigConnection {
    /// Cooldown after the first transient failure; doubled per further failure up to [`TRANSIENT_COOLDOWN_MAX`].
    pub const TRANSIENT_COOLDOWN_BASE: std::time::Duration = std::time::Duration::from_secs(15);
    pub const TRANSIENT_COOLDOWN_MAX: std::time::Duration = std::time::Duration::from_secs(300);

    #[must_use]
    pub fn is_in_cooldown(&self, now: Instant) -> bool { self.cooldown_until.is_some_and(|until| now < until) }

    /// Records one transient failure and starts the next, longer cooldown. A failure that arrives at
    /// least [`TRANSIENT_COOLDOWN_MAX`] after the previous cooldown ended restarts the count at 1, so
    /// sporadic refusals far apart do not escalate to the cap; a refusal right after a cooldown does.
    pub fn record_transient_failure(&mut self, now: Instant) {
        let quiet_window_over = self.cooldown_until.is_some_and(|until| {
            until.checked_add(Self::TRANSIENT_COOLDOWN_MAX).is_some_and(|restart_after| now >= restart_after)
        });
        self.transient_failures = if quiet_window_over { 1 } else { self.transient_failures.saturating_add(1) };
        let shift = self.transient_failures.saturating_sub(1).min(16);
        let delay =
            Self::TRANSIENT_COOLDOWN_BASE.saturating_mul(1_u32 << shift.min(31)).min(Self::TRANSIENT_COOLDOWN_MAX);
        self.cooldown_until = Some(now + delay);
    }

    pub fn clear_transient_failures(&mut self) {
        self.transient_failures = 0;
        self.cooldown_until = None;
    }
}

#[derive(Debug, Clone)]
pub struct ProviderAccountObservation {
    pub name: Arc<str>,
    pub identity: ProviderAccountIdentity,
    pub status: Option<ProxyUserStatus>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u16>,
    pub active_connections: Option<u32>,
    pub source: Option<ProviderAccountInfoSource>,
}

impl ProviderAccountObservation {
    /// Excludes the account from allocation at runtime.
    pub fn is_blocked(&self) -> bool {
        self.status.is_some_and(|status| !status.is_usable()) || is_input_expired(self.exp_date)
    }

    /// Confirmed exclusion that is written to the source files.
    pub fn is_persistent_block(&self) -> bool {
        self.status.is_some_and(ProxyUserStatus::is_terminal) || is_input_expired(self.exp_date)
    }

    /// Same account and same reported state, ignoring the account name.
    pub fn same_state(&self, other: &Self) -> bool {
        self.identity == other.identity && self.status == other.status && self.exp_date == other.exp_date
    }
}

/// Clamps configured connection limit downward when `auto_lower` is enabled and the provider
/// reports a positive limit. Never raises above `configured` (for `configured >= 1`) and never
/// clamps to `0`.
pub fn clamp_max_connections(configured: u16, provider: Option<u16>, auto_lower: bool) -> u16 {
    if !auto_lower {
        return configured;
    }
    let Some(provider_max) = provider.filter(|&max| max >= 1) else {
        return configured;
    };
    if configured == 0 {
        provider_max
    } else {
        configured.min(provider_max)
    }
}

/// This struct represents an individual provider configuration with fields like:
///
/// `id`, `name`, `url`, `username`, `password`
/// `input_type`: Determines the type of input the provider supports.
/// `max_connections`: Maximum allowed concurrent connections.
/// `priority`: Priority level for selecting providers.
/// `current_connections`: A `RwLock` to safely track the number of active connections.
pub struct ProviderConfig {
    pub id: u16,
    pub name: Arc<str>,
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub input_type: InputType,
    max_connections: usize,
    priority: i16,
    exp_date: Option<i64>,
    account_identity: ProviderAccountIdentity,
    account_disabled: bool,
    connection: Arc<RwLock<ProviderConfigConnection>>,
    on_connection_change: ProviderConnectionChangeCallback,
}

impl fmt::Display for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ProviderConfig {{")?;
        write!(f, "  id: {}", self.id)?;
        write!(f, ", name: {}", self.name)?;
        write!(f, ", url: {}", self.url)?;
        write!(f, ", input_type: {:?}", self.input_type)?;
        write!(f, ", max_connections: {}", self.max_connections)?;
        write!(f, ", priority: {}", self.priority)?;
        write_if_some!(f, self,
            ", username: " => username,
            ", password: " => password,
            ", exp_date: " => exp_date
        );
        write!(f, "}}")?;
        Ok(())
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{self}") }
}

impl PartialEq for ProviderConfig {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.url == other.url
            && self.username == other.username
            && self.password == other.password
            && self.input_type == other.input_type
            && self.max_connections == other.max_connections
            && self.priority == other.priority
            && self.exp_date == other.exp_date
        // Note: self.connection is skipped
    }
}

macro_rules! modify_connections {
    ($self:ident, $guard:ident, +1) => {{
        $guard.current_connections += 1;
        let count = $guard.current_connections;
        drop($guard);
        $self.notify_connection_change(count);
    }};
    ($self:ident, $guard:ident, -1) => {{
        $guard.current_connections = $guard.current_connections.saturating_sub(1);
        let count = $guard.current_connections;
        drop($guard);
        $self.notify_connection_change(count);
    }};
}

impl ProviderConfig {
    pub fn account_identity(&self) -> ProviderAccountIdentity { self.account_identity }

    /// Whether this account cannot take or keep a stream: disabled, expired or health-blocked. A cooldown
    /// is not part of this; it only steers new allocations, so a running session keeps its account.
    pub fn is_account_blocked(&self) -> bool { self.is_account_blocked_with_connection(&self.read_connection()) }

    /// Puts this account into a growing cooldown after a stream open was refused for a transient reason.
    pub fn report_transient_failure(&self) {
        let mut guard = self.write_connection();
        guard.record_transient_failure(Instant::now());
    }

    /// Whether the account carries cooldown state that a successful stream open must clear.
    pub fn has_transient_failures(&self) -> bool {
        let connection = self.read_connection();
        connection.transient_failures != 0 || connection.cooldown_until.is_some()
    }

    /// Ends any cooldown after a stream opened successfully on this account.
    pub fn clear_transient_failures(&self) {
        if self.has_transient_failures() {
            self.write_connection().clear_transient_failures();
        }
    }

    /// Whether a new stream may not pick this account: blocked, or cooling down when the caller honors it.
    fn rejects_new_stream(&self, connection: &ProviderConfigConnection, honor_cooldown: bool) -> bool {
        self.is_account_blocked_with_connection(connection)
            || (honor_cooldown && connection.is_in_cooldown(Instant::now()))
    }

    fn is_account_blocked_with_connection(&self, connection: &ProviderConfigConnection) -> bool {
        self.account_disabled
            || is_input_expired(self.exp_date)
            || connection
                .health_status
                .as_ref()
                .is_some_and(|health| health.identity == self.account_identity && health.is_blocked())
    }

    fn read_connection(&self) -> RwLockReadGuard<'_, ProviderConfigConnection> {
        match self.connection.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Recovering poisoned provider connection read lock for {}", self.name);
                poisoned.into_inner()
            }
        }
    }

    fn write_connection(&self) -> RwLockWriteGuard<'_, ProviderConfigConnection> {
        match self.connection.write() {
            Ok(guard) => guard,
            Err(poisoned) => {
                log::warn!("Recovering poisoned provider connection write lock for {}", self.name);
                poisoned.into_inner()
            }
        }
    }

    fn grace_is_active(connection: &ProviderConfigConnection, now: Instant, grace_period_timeout_secs: u64) -> bool {
        connection.grace_started_at.is_some_and(|started_at| {
            now.checked_duration_since(started_at).unwrap_or_default() <= Duration::from_secs(grace_period_timeout_secs)
        })
    }

    pub fn effective_max_connections(
        account_name: &str,
        configured: u16,
        provider: Option<u16>,
        auto_lower: bool,
        panel_api_enabled: bool,
    ) -> usize {
        let clamped = clamp_max_connections(configured, provider, auto_lower);
        // Panel API accounts are never treated as unlimited when configured with 0.
        if panel_api_enabled && clamped == 0 {
            debug_if_enabled!(
                "panel_api: account '{}' has max_connections=0; defaulting effective max_connections to 1 for pool accounting",
                account_name
            );
            1usize
        } else {
            usize::from(clamped)
        }
    }

    pub fn new(
        cfg: &ConfigInput,
        connection: Arc<RwLock<ProviderConfigConnection>>,
        on_connection_change: ProviderConnectionChangeCallback,
    ) -> Self {
        Self::new_with_provider_max(cfg, connection, on_connection_change, None)
    }

    pub fn new_with_provider_max(
        cfg: &ConfigInput,
        connection: Arc<RwLock<ProviderConfigConnection>>,
        on_connection_change: ProviderConnectionChangeCallback,
        provider_max_connections: Option<u16>,
    ) -> Self {
        let panel_api_enabled = cfg.panel_api.as_ref().is_some_and(|panel_api| panel_api.enabled);
        let auto_lower =
            cfg.options.as_ref().is_some_and(|opts| opts.flags.contains(ConfigInputFlags::AutoLowerMaxConnections));
        let effective_max_connections = Self::effective_max_connections(
            &cfg.name,
            cfg.max_connections,
            provider_max_connections,
            auto_lower,
            panel_api_enabled,
        );
        Self {
            id: cfg.id,
            name: cfg.name.clone(),
            url: cfg.url.clone(),
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            input_type: cfg.input_type,
            max_connections: effective_max_connections,
            priority: cfg.priority,
            exp_date: cfg.exp_date,
            account_disabled: cfg.account_disabled,
            account_identity: cfg.account_identity(),
            connection,
            on_connection_change,
        }
    }

    pub fn new_alias(
        cfg: &ConfigInput,
        alias: &ConfigInputAlias,
        connection: Arc<RwLock<ProviderConfigConnection>>,
        on_connection_change: ProviderConnectionChangeCallback,
    ) -> Self {
        Self::new_alias_with_provider_max(cfg, alias, connection, on_connection_change, None)
    }

    pub fn new_alias_with_provider_max(
        cfg: &ConfigInput,
        alias: &ConfigInputAlias,
        connection: Arc<RwLock<ProviderConfigConnection>>,
        on_connection_change: ProviderConnectionChangeCallback,
        provider_max_connections: Option<u16>,
    ) -> Self {
        let panel_api_enabled = cfg.panel_api.as_ref().is_some_and(|panel_api| panel_api.enabled);
        let auto_lower =
            cfg.options.as_ref().is_some_and(|opts| opts.flags.contains(ConfigInputFlags::AutoLowerMaxConnections));
        let effective_max_connections = Self::effective_max_connections(
            &alias.name,
            alias.max_connections,
            provider_max_connections,
            auto_lower,
            panel_api_enabled,
        );
        Self {
            id: alias.id,
            name: alias.name.clone(),
            url: alias.url.clone(),
            username: alias.username.clone(),
            password: alias.password.clone(),
            input_type: cfg.input_type,
            max_connections: effective_max_connections,
            priority: alias.priority,
            exp_date: alias.exp_date,
            account_disabled: !alias.enabled,
            account_identity: alias.account_identity(),
            connection,
            on_connection_change,
        }
    }

    #[inline]
    pub fn max_connections(&self) -> usize { self.max_connections }

    #[inline]
    pub fn is_unlimited(&self) -> bool { self.max_connections == 0 }

    /// Whether the account itself can take streams: not disabled and not expired. Cooldowns and health
    /// are transient and not part of this.
    pub fn is_usable(&self) -> bool { !self.account_disabled && !is_input_expired(self.exp_date) }

    #[inline]
    pub fn exp_date(&self) -> Option<i64> { self.exp_date }

    pub fn get_user_info(&self) -> Option<InputUserInfo> {
        InputUserInfo::new(self.input_type, self.username.as_deref(), self.password.as_deref(), &self.url)
    }

    fn notify_connection_change(&self, new_connections: usize) {
        (self.on_connection_change)(&self.name, new_connections);
    }

    #[inline]
    pub fn is_exhausted(&self) -> bool {
        let max = self.max_connections;
        if max == 0 {
            return false;
        }
        self.read_connection().current_connections >= max
    }

    #[inline]
    pub fn is_over_limit(&self, grace_period_timeout_secs: u64) -> bool {
        let max = self.max_connections;
        if max == 0 {
            return false;
        }
        let guard = self.read_connection();
        if guard.current_connections > max {
            if Self::grace_is_active(&guard, Instant::now(), grace_period_timeout_secs) {
                // Grace timeout still active, deny connection
                debug!("Provider access denied, grace exhausted, too many connections, over limit: {}", self.name);
            }
            return true;
        }
        if guard.current_connections < max && guard.grace_started_at.is_some() {
            drop(guard);
            let mut write_guard = self.write_connection();
            if write_guard.current_connections < max {
                write_guard.grace_started_at = None;
            }
        }
        false
    }

    //
    // #[inline]
    // pub fn has_capacity(&self) -> bool {
    //     !self.is_exhausted()
    // }

    fn try_allocate(
        &self,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
    ) -> ProviderConfigAllocation {
        let mut guard = self.write_connection();
        if self.rejects_new_stream(&guard, honor_cooldown) {
            return ProviderConfigAllocation::Exhausted;
        }

        if self.max_connections == 0 {
            modify_connections!(self, guard, +1);
            return ProviderConfigAllocation::Available;
        }
        let connections = guard.current_connections;
        if connections < self.max_connections {
            guard.grace_started_at = None;
            modify_connections!(self, guard, +1);
            return ProviderConfigAllocation::Available;
        }
        if !grace || connections > self.max_connections {
            return ProviderConfigAllocation::Exhausted;
        }

        let now = Instant::now();
        if Self::grace_is_active(&guard, now, grace_period_timeout_secs) {
            debug!("Provider access denied, grace exhausted, too many connections: {}", self.name);
            return ProviderConfigAllocation::Exhausted;
        }
        debug_if_enabled!(
            "Provider {} granting grace allocation (current_connections={}, max_connections={})",
            sanitize_sensitive_info(&self.name),
            connections,
            self.max_connections
        );
        guard.grace_started_at = Some(now);
        modify_connections!(self, guard, +1);
        ProviderConfigAllocation::GracePeriod
    }

    // is intended to use with redirects, to cycle through provider
    // do not increment and connection counter!
    fn get_next(&self, grace: bool, grace_period_timeout_secs: u64, honor_cooldown: bool) -> bool {
        if self.max_connections == 0 {
            // The unlimited redirect path never touches the counter, so a read lock suffices.
            let guard = self.read_connection();
            return !self.rejects_new_stream(&guard, honor_cooldown);
        }
        let mut guard = self.write_connection();
        if self.rejects_new_stream(&guard, honor_cooldown) {
            return false;
        }
        let connections = guard.current_connections;
        if connections < self.max_connections {
            guard.grace_started_at = None;
            return true;
        }
        if !grace || connections > self.max_connections {
            return false;
        }

        if Self::grace_is_active(&guard, Instant::now(), grace_period_timeout_secs) {
            debug!(
                "Provider access denied, grace exhausted, too many connections, no connection available: {}",
                self.name
            );
            return false;
        }
        guard.grace_started_at = None;
        true
    }

    pub fn probe_capacity(
        &self,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
    ) -> ProviderConfigAllocation {
        let guard = self.read_connection();
        if self.rejects_new_stream(&guard, honor_cooldown) {
            return ProviderConfigAllocation::Exhausted;
        }

        if self.max_connections == 0 {
            return ProviderConfigAllocation::Available;
        }
        let connections = guard.current_connections;
        if connections < self.max_connections {
            return ProviderConfigAllocation::Available;
        }
        if !grace || connections > self.max_connections {
            return ProviderConfigAllocation::Exhausted;
        }

        let now = Instant::now();
        if Self::grace_is_active(&guard, now, grace_period_timeout_secs) {
            return ProviderConfigAllocation::Exhausted;
        }
        ProviderConfigAllocation::GracePeriod
    }

    pub fn release(&self) {
        let mut guard = self.write_connection();
        // Releasing while over capacity ends the single outstanding grace grant.
        // Unlimited providers do not use grace tracking.
        if self.max_connections > 0 && guard.current_connections > self.max_connections {
            guard.grace_started_at = None;
        }
        if guard.current_connections > 0 {
            modify_connections!(self, guard, -1);
        }
    }

    #[inline]
    pub fn get_current_connections(&self) -> usize { self.read_connection().current_connections }

    #[inline]
    pub fn get_priority(&self) -> i16 { self.priority }
}

#[derive(Clone, Debug)]
pub struct ProviderConfigWrapper {
    inner: Arc<ProviderConfig>,
}

impl fmt::Display for ProviderConfigWrapper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.inner) }
}

impl ProviderConfigWrapper {
    pub fn new(cfg: ProviderConfig) -> Self { Self { inner: Arc::new(cfg) } }

    pub fn config(&self) -> Arc<ProviderConfig> { Arc::clone(&self.inner) }

    pub fn try_allocate(
        &self,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
    ) -> ProviderAllocation {
        match self.inner.try_allocate(grace, grace_period_timeout_secs, honor_cooldown) {
            ProviderConfigAllocation::Available => ProviderAllocation::new_available(Arc::clone(&self.inner)),
            ProviderConfigAllocation::GracePeriod => ProviderAllocation::new_grace_period(Arc::clone(&self.inner)),
            ProviderConfigAllocation::Exhausted => ProviderAllocation::Exhausted,
        }
    }

    pub fn probe_capacity(
        &self,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
    ) -> ProviderAllocation {
        match self.inner.probe_capacity(grace, grace_period_timeout_secs, honor_cooldown) {
            ProviderConfigAllocation::Available => ProviderAllocation::new_available(Arc::clone(&self.inner)),
            ProviderConfigAllocation::GracePeriod => ProviderAllocation::new_grace_period(Arc::clone(&self.inner)),
            ProviderConfigAllocation::Exhausted => ProviderAllocation::Exhausted,
        }
    }

    pub fn get_next(
        &self,
        grace: bool,
        grace_period_timeout_secs: u64,
        honor_cooldown: bool,
    ) -> Option<Arc<ProviderConfig>> {
        if self.inner.get_next(grace, grace_period_timeout_secs, honor_cooldown) {
            return Some(Arc::clone(&self.inner));
        }
        None
    }
}
impl Deref for ProviderConfigWrapper {
    type Target = ProviderConfig;

    fn deref(&self) -> &Self::Target { &self.inner }
}

impl PartialEq for ProviderAllocation {
    fn eq(&self, other: &Self) -> bool {
        // Note: released flag ignored
        match (self, other) {
            (ProviderAllocation::Exhausted, ProviderAllocation::Exhausted) => true,
            (ProviderAllocation::Available(cfg1), ProviderAllocation::Available(cfg2))
            | (ProviderAllocation::GracePeriod(cfg1), ProviderAllocation::GracePeriod(cfg2)) => cfg1 == cfg2,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{InputFetchMethod, InputType, StagedInputType};
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn build_test_config(max_connections: u16) -> ProviderConfig {
        let input = ConfigInput {
            id: 1,
            name: Arc::from("test-provider"),
            url: "http://test".to_string(),
            username: Some("u".to_string()),
            password: Some("p".to_string()),
            max_connections,
            priority: 0,
            input_type: InputType::Xtream,
            headers: HashMap::new(),
            epg: None,
            persist: None,
            enabled: true,
            account_disabled: false,
            sequential_group: None,
            options: None,
            media_server: None,
            aliases: None,
            method: InputFetchMethod::default(),
            staged_type: StagedInputType::default(),
            staged: None,
            exp_date: None,
            t_batch_url: None,
            inline_batch: false,
            batch_promoted_alias: None,
            batch_stalker_parent: None,
            panel_api: None,
            provider_configs: None,
            playback_provider: None,
            cache_duration_seconds: 0,
            stalker: None,
            plugin: None,
            plugin_options: Vec::new(),
            managed_channels: Vec::new(),
            directories: Vec::new(),
            radio: None,
            channels: None,
            clip_detection: None,
            origin: crate::model::InputOrigin::Configured,
            account_disabled_reason: None,
            disabled_by_expiry: false,
        };
        let conn = Arc::new(RwLock::new(ProviderConfigConnection::default()));
        let counter = Arc::new(AtomicUsize::new(0));
        let cb_counter = Arc::clone(&counter);
        let cb: ProviderConnectionChangeCallback = Arc::new(move |_name, count| {
            cb_counter.store(count, Ordering::SeqCst);
        });
        ProviderConfig::new(&input, conn, cb)
    }

    #[tokio::test]
    async fn release_does_not_touch_grace_for_unlimited_provider() {
        // For unlimited providers (max_connections == 0) the grace-reset branch in
        // `release` must be a no-op even if the fields contain non-default values.
        // This is stronger than checking defaults and catches regressions where the
        // old `current > max` branch would clear grace state for unlimited inputs.
        let provider = build_test_config(0);
        assert!(provider.is_unlimited());

        // Drive connection count up so `release` executes its normal path.
        assert!(matches!(provider.try_allocate(false, 0, true), ProviderConfigAllocation::Available));
        assert!(matches!(provider.try_allocate(false, 0, true), ProviderConfigAllocation::Available));
        assert_eq!(provider.get_current_connections(), 2);

        {
            let mut guard = provider.write_connection();
            guard.grace_started_at = Some(Instant::now());
        }

        provider.release();

        let guard = provider.read_connection();
        assert_eq!(guard.current_connections, 1, "release must still decrement connection count");
        assert!(guard.grace_started_at.is_some(), "release must not clear grace state for unlimited provider");
    }

    #[tokio::test]
    async fn concurrent_allocations_grant_only_one_grace_connection() {
        let provider = Arc::new(build_test_config(1));
        assert!(matches!(provider.try_allocate(false, 10, true), ProviderConfigAllocation::Available));

        let barrier = Arc::new(std::sync::Barrier::new(3));
        let first_provider = Arc::clone(&provider);
        let first_barrier = Arc::clone(&barrier);
        let first = std::thread::spawn(move || {
            first_barrier.wait();
            first_provider.try_allocate(true, 10, true)
        });
        let second_provider = Arc::clone(&provider);
        let second_barrier = Arc::clone(&barrier);
        let second = std::thread::spawn(move || {
            second_barrier.wait();
            second_provider.try_allocate(true, 10, true)
        });
        barrier.wait();
        let allocations = [first.join().ok(), second.join().ok()];
        assert!(allocations.iter().all(Option::is_some));
        let grace_count = allocations
            .iter()
            .flatten()
            .filter(|allocation| matches!(allocation, ProviderConfigAllocation::GracePeriod))
            .count();
        let exhausted_count = allocations
            .iter()
            .flatten()
            .filter(|allocation| matches!(allocation, ProviderConfigAllocation::Exhausted))
            .count();

        assert_eq!(grace_count, 1);
        assert_eq!(exhausted_count, 1);
        assert_eq!(provider.get_current_connections(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn active_grace_at_limit_blocks_another_grant_until_timeout() {
        let provider = build_test_config(1);
        {
            let mut guard = provider.write_connection();
            guard.current_connections = 1;
            guard.grace_started_at = Some(Instant::now());
        }

        assert!(matches!(provider.try_allocate(true, 10, true), ProviderConfigAllocation::Exhausted));
        assert!(!provider.get_next(true, 10, true));
        assert!(provider.read_connection().grace_started_at.is_some());

        tokio::time::advance(Duration::from_secs(11)).await;

        assert!(provider.get_next(true, 10, true));
        assert!(provider.read_connection().grace_started_at.is_none());
        assert!(matches!(provider.try_allocate(true, 10, true), ProviderConfigAllocation::GracePeriod));
    }
    #[test]
    fn transient_failures_back_off_up_to_the_cap_and_clear() {
        use std::time::Duration;
        let mut conn = ProviderConfigConnection::default();
        let now = Instant::now();

        conn.record_transient_failure(now);
        assert!(conn.is_in_cooldown(now + Duration::from_secs(14)));
        assert!(!conn.is_in_cooldown(now + Duration::from_secs(15)));

        conn.record_transient_failure(now);
        assert!(conn.is_in_cooldown(now + Duration::from_secs(29)));
        assert!(!conn.is_in_cooldown(now + Duration::from_secs(30)));

        for _ in 0..20 {
            conn.record_transient_failure(now);
        }
        assert!(conn.is_in_cooldown(now + Duration::from_secs(299)));
        assert!(!conn.is_in_cooldown(now + Duration::from_secs(300)), "cooldown is capped at 300s");

        conn.clear_transient_failures();
        assert_eq!(conn.transient_failures, 0);
        assert!(!conn.is_in_cooldown(now));
    }

    #[test]
    fn transient_failures_restart_after_a_long_quiet_window() {
        use std::time::Duration;
        let mut conn = ProviderConfigConnection::default();
        let start = Instant::now();

        conn.record_transient_failure(start);
        assert_eq!(conn.transient_failures, 1);
        conn.record_transient_failure(start);
        assert_eq!(conn.transient_failures, 2);

        // The second cooldown ends 30s after the start. A refusal right after it still escalates.
        let after_cooldown = start + Duration::from_secs(31);
        conn.record_transient_failure(after_cooldown);
        assert_eq!(conn.transient_failures, 3);
        assert!(conn.is_in_cooldown(after_cooldown + Duration::from_secs(59)));
        assert!(!conn.is_in_cooldown(after_cooldown + Duration::from_secs(60)));

        // That cooldown ends 60s later. A refusal exactly one max cooldown after its end restarts the count.
        let restart_at = after_cooldown + Duration::from_mins(1) + ProviderConfigConnection::TRANSIENT_COOLDOWN_MAX;
        conn.record_transient_failure(restart_at);
        assert_eq!(conn.transient_failures, 1, "a refusal after a long quiet window starts over at the base cooldown");
        assert!(conn.is_in_cooldown(restart_at + Duration::from_secs(14)));
        assert!(!conn.is_in_cooldown(restart_at + Duration::from_secs(15)));
    }

    #[test]
    fn cooldown_does_not_block_a_running_session_check() {
        let provider = build_test_config(1);
        provider.report_transient_failure();

        assert!(provider.read_connection().is_in_cooldown(Instant::now()));
        assert!(!provider.is_account_blocked(), "a running session keeps its account while it cools down");
    }

    #[test]
    fn cooldown_only_skips_new_allocations_when_asked() {
        let provider = build_test_config(1);
        assert!(!provider.has_transient_failures());
        provider.report_transient_failure();

        assert!(matches!(provider.probe_capacity(false, 0, true), ProviderConfigAllocation::Exhausted));
        assert!(!provider.get_next(false, 0, true));
        assert!(matches!(provider.try_allocate(false, 0, true), ProviderConfigAllocation::Exhausted));
        assert_eq!(provider.get_current_connections(), 0);

        assert!(matches!(provider.probe_capacity(false, 0, false), ProviderConfigAllocation::Available));
        assert!(provider.get_next(false, 0, false));
        assert!(matches!(provider.try_allocate(false, 0, false), ProviderConfigAllocation::Available));
        assert!(provider.has_transient_failures());

        provider.clear_transient_failures();
        assert!(!provider.has_transient_failures());
        assert!(!provider.read_connection().is_in_cooldown(Instant::now()));
    }

    #[test]
    fn unlimited_account_is_unavailable_when_banned() {
        let provider = build_test_config(0);
        let identity = provider.account_identity;
        provider.write_connection().health_status = Some(crate::model::ProviderAccountObservation {
            name: Arc::clone(&provider.name),
            identity,
            status: Some(shared::model::ProxyUserStatus::Banned),
            exp_date: None,
            max_connections: None,
            active_connections: None,
            source: None,
        });
        assert!(matches!(provider.try_allocate(true, 10, true), ProviderConfigAllocation::Exhausted));
        assert!(!provider.get_next(true, 10, true));
        assert_eq!(provider.get_current_connections(), 0);
    }

    #[test]
    fn clamp_max_connections_matrix() {
        let cases = [
            (5, Some(2), true, 2),
            (1, Some(5), true, 1),
            (0, Some(3), true, 3),
            (5, Some(0), true, 5),
            (5, None, true, 5),
            (0, Some(0), true, 0),
            (0, None, true, 0),
            (5, Some(2), false, 5),
            (0, Some(3), false, 0),
        ];
        for (configured, provider, auto_lower, expected) in cases {
            assert_eq!(
                super::clamp_max_connections(configured, provider, auto_lower),
                expected,
                "configured={configured}, provider={provider:?}, auto_lower={auto_lower}"
            );
        }
    }

    #[test]
    fn provider_config_applies_downward_clamp_for_input_and_alias() {
        let conn = || Arc::new(RwLock::new(ProviderConfigConnection::default()));
        let cb: ProviderConnectionChangeCallback = Arc::new(|_, _| {});
        let mut input = build_test_config(5);
        // Build a ConfigInput directly via Default + options to verify new_with_provider_max and new_alias_with_provider_max.
        let mut options = crate::model::ConfigInputOptions::defaults().clone();
        options.flags.set(crate::model::ConfigInputFlags::AutoLowerMaxConnections);
        let cfg = ConfigInput {
            name: Arc::from("root"),
            url: "http://example.com".to_string(),
            max_connections: 5,
            options: Some(options.clone()),
            enabled: true,
            ..ConfigInput::default()
        };
        let alias = crate::model::ConfigInputAlias {
            id: 2,
            name: Arc::from("alias-1"),
            url: "http://example.com".to_string(),
            username: Some("u".to_string()),
            password: Some("p".to_string()),
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled: true,
            account_disabled_reason: None,
            stalker: None,
        };
        let _ = &mut input;

        let p_root = ProviderConfig::new_with_provider_max(&cfg, conn(), Arc::clone(&cb), Some(2));
        assert_eq!(p_root.max_connections(), 2);

        let p_alias = ProviderConfig::new_alias_with_provider_max(&cfg, &alias, conn(), Arc::clone(&cb), Some(3));
        assert_eq!(p_alias.max_connections(), 3);

        let p_root_zero = ProviderConfig::new_with_provider_max(&cfg, conn(), Arc::clone(&cb), Some(0));
        assert_eq!(p_root_zero.max_connections(), 5);

        let mut cfg_off = cfg.clone();
        cfg_off.options = None;
        let p_off = ProviderConfig::new_with_provider_max(&cfg_off, conn(), cb, Some(2));
        assert_eq!(p_off.max_connections(), 5);
    }
}
