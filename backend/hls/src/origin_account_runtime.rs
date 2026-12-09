use crate::{
    manifest_fetch::LiveHlsOriginEntry, HlsBoundAccountAcquireErrorKind, HlsOriginIoContext, HlsOriginWorkClass,
    HlsSessionHandle,
};
use std::{fmt, future::Future, pin::Pin};
use tuliprox_core::model::ProxySelection;
use tuliprox_session::failover_group::FailureClass;

/// Why the bound group member was reported unhealthy. The HLS workers call
/// [`HlsOriginAccountRuntime::notify_member_unhealthy`] with one of these once the corresponding
/// trigger (see `member_health`) fires.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HlsMemberUnhealthyReason {
    ManifestFailure,
    SegmentFailure,
    Stall,
    SlowDelivery,
    /// The guaranteed playback reserve of the controlling lease reached the startup window on a
    /// failover-enabled session: switch member before the player runs out of ready media.
    ReservePressure,
}

/// Errors that can occur during a manual HLS member handoff request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsManualSwitchError {
    Unsupported,
    InProgress,
    Cooldown { retry_after: std::time::Duration },
    MemberNotFound,
    Failed(String),
}

impl fmt::Display for HlsManualSwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(f, "Manual member switch is not supported by this runtime"),
            Self::InProgress => write!(f, "Member handoff already in progress"),
            Self::Cooldown { .. } => write!(f, "Switch cooldown active"),
            Self::MemberNotFound => write!(f, "Target member not found in group"),
            Self::Failed(msg) => write!(f, "Manual member switch failed: {msg}"),
        }
    }
}

impl std::error::Error for HlsManualSwitchError {}

impl HlsMemberUnhealthyReason {
    /// Member-circuit/QoS failure class used for the failing member. All member-health
    /// triggers are stream-level signals, not account or capacity errors.
    pub const fn failure_class(self) -> FailureClass {
        match self {
            Self::ManifestFailure | Self::SegmentFailure | Self::Stall | Self::SlowDelivery | Self::ReservePressure => {
                FailureClass::Stream
            }
        }
    }
}

/// Member-health thresholds of a failover-group runtime, derived from `FailoverGroupRuntimeConfig`
/// by the app adapter. The HLS crate classifies signals; these values only decide when a signal
/// becomes a [`HlsOriginAccountRuntime::notify_member_unhealthy`] call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HlsMemberHealthPolicy {
    /// Time without a successful refresh or new media before the member is reported; 0 disables it.
    pub no_data_timeout_ms: u64,
    /// Segment download rate, in percent of real time, below which delivery counts as slow; 0 disables it.
    pub slow_source_pct: u8,
    /// Sliding window over which the download rate is measured.
    pub slow_source_window_ms: u64,
}

/// Origin operation being prepared; media work must first qualify an account handoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HlsOriginAccountWork {
    Manifest,
    Media,
}

/// Account preparation result resolved against the current source configuration.
pub struct HlsPreparedOriginAccount {
    pub entry: LiveHlsOriginEntry,
    pub snapshot: HlsOriginAccountSnapshot,
}

/// Outgoing HTTP clients, redirect setting and proxy route for an HLS origin account.
#[derive(Clone)]
pub struct HlsOriginHttpClients {
    pub client: reqwest::Client,
    pub no_redirect_client: reqwest::Client,
    pub use_manual_redirects: bool,
    pub proxy_selection: ProxySelection,
    /// The route the clients were taken from. A caller that builds an origin entry keeps it, so a
    /// request derived from this one rebuilds its client from the same configuration.
    pub proxy_route: Option<std::sync::Arc<tuliprox_core::model::ProxyRoute>>,
}

/// Account identity, work generation and provider headers captured together with a resolved entry URL.
#[derive(Clone)]
pub struct HlsOriginAccountSnapshot {
    pub binding: Option<crate::HlsOriginAccountBinding>,
    pub generation: u64,
    pub provider_session_headers: axum::http::HeaderMap,
}

impl HlsOriginAccountSnapshot {
    pub fn from_session(session: &crate::HlsSession) -> Self {
        Self {
            binding: session.origin_account_binding.clone(),
            generation: session.activity.origin_work_generation,
            provider_session_headers: session.origin_provider_session_headers.clone(),
        }
    }

    pub fn matches_session(&self, session: &crate::HlsSession) -> bool {
        self.matches_session_identity(session)
            && self.binding.as_ref().and_then(|binding| binding.provider_binding_tag)
                == session.origin_account_binding.as_ref().and_then(|binding| binding.provider_binding_tag)
    }

    /// Allocation may install a fresh binding tag without changing the account generation.
    pub(crate) fn matches_session_identity(&self, session: &crate::HlsSession) -> bool {
        self.generation == session.activity.origin_work_generation
            && match (&self.binding, &session.origin_account_binding) {
                (Some(expected), Some(current)) => {
                    expected.input_name == current.input_name
                        && expected.account_name == current.account_name
                        && expected.session_owner == current.session_owner
                        && expected.generation == current.generation
                        && expected.is_active() == current.is_active()
                }
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            }
    }
}

/// App-owned account allocation/URL adapter used by existing HLS workers.
pub trait HlsOriginAccountRuntime: Send + Sync + fmt::Debug {
    fn prepare<'a>(
        &'a self,
        session: &'a HlsSessionHandle,
        work: HlsOriginAccountWork,
        class: HlsOriginWorkClass,
    ) -> Pin<Box<dyn Future<Output = Result<HlsPreparedOriginAccount, HlsBoundAccountAcquireErrorKind>> + Send + 'a>>;

    /// Raw origin request URL captured when this runtime was installed, when the app stores one.
    fn raw_request_url(&self) -> Option<String> { None }

    /// Origin entry URL captured when this runtime was installed, when the app stores one.
    fn entry_url(&self) -> Option<String> { None }

    /// Resolves the outgoing HTTP clients for the account currently bound to `session`.
    fn origin_clients(
        &self,
        _session: &crate::HlsSession,
    ) -> Option<Result<HlsOriginHttpClients, HlsBoundAccountAcquireErrorKind>> {
        None
    }

    /// Reports that the currently bound group member is unhealthy and should be handed off.
    ///
    /// The default implementation is a no-op so single-item sessions and runtimes without a
    /// group member binding are unaffected. Implementations must stay cheap and non-blocking:
    /// spawn the handoff, keep at most one handoff per session in flight, and coalesce
    /// concurrent notifications.
    fn notify_member_unhealthy(&self, _session: &HlsSessionHandle, _reason: HlsMemberUnhealthyReason) {}

    /// True while a member handoff started by `notify_member_unhealthy` is running.
    fn member_handoff_pending(&self) -> bool { false }

    /// Thresholds for the member-health triggers. `None` (the default) turns every trigger off, which
    /// is the case for single-item sessions and for groups with runtime failover disabled.
    fn member_health_policy(&self, _session: &crate::HlsSession) -> Option<HlsMemberHealthPolicy> { None }

    /// Reports that the bound member delivered media (a segment became ready), so the runtime can end
    /// an incident after a healthy period. Called under the session lock: it must be cheap and
    /// non-blocking.
    fn notify_member_progress(&self, _session: &crate::HlsSession) {}

    /// Requests a manual member handoff of a running failover-group session to the target member index.
    fn request_member_handoff(
        &self,
        _session: &HlsSessionHandle,
        _target_member_index: usize,
    ) -> Pin<Box<dyn Future<Output = Result<(), HlsManualSwitchError>> + Send + '_>> {
        Box::pin(std::future::ready(Err(HlsManualSwitchError::Unsupported)))
    }
}

pub(crate) async fn prepare_media_origin(
    origin_io: Option<&HlsOriginIoContext>,
    session: &HlsSessionHandle,
) -> Result<(), HlsBoundAccountAcquireErrorKind> {
    let Some(io) = origin_io else {
        return Ok(());
    };
    let Some(runtime) = io.account_runtime.as_ref() else {
        return Ok(());
    };
    let class = if io.allow_grace { HlsOriginWorkClass::Demand } else { HlsOriginWorkClass::Background };
    let budget = io.ctx.hls_proxy.segment_fetch_policy().demand_wait_timeout_for_session(
        crate::segment_fetcher::HlsSegmentFetchWorkload::Clear,
        session.read().await.target_duration,
    );
    let now = tokio::time::Instant::now();
    let deadline = now.checked_add(budget).unwrap_or(now);
    tokio::time::timeout_at(deadline, async {
        loop {
            match runtime.prepare(session, HlsOriginAccountWork::Media, class).await {
                Ok(_) => return Ok(()),
                Err(error) => {
                    if class != HlsOriginWorkClass::Background {
                        return Err(error);
                    }
                    let now_ms = tuliprox_core::utils::current_time_millis();
                    let retry_at = session.read().await.origin_account_rebind.next_rebind_allowed_at_ms;
                    let Some(wait_ms) =
                        retry_at.and_then(|retry_at| retry_at.checked_sub(now_ms)).filter(|wait| *wait > 0)
                    else {
                        return Err(error);
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                }
            }
        }
    })
    .await
    .map_err(|_| HlsBoundAccountAcquireErrorKind::WaitTimedOut)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HlsCtx, HlsSession, HlsSessionKey};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tuliprox_core::model::{Config, PlaybackKind};
    use tuliprox_session::ConnectionKind;

    #[derive(Clone, Copy, Debug)]
    enum PrepareBehavior {
        RetryOnce,
        Stall,
    }

    #[derive(Debug)]
    struct TestRuntime {
        attempts: AtomicUsize,
        behavior: PrepareBehavior,
    }

    impl HlsOriginAccountRuntime for TestRuntime {
        fn prepare<'a>(
            &'a self,
            session: &'a HlsSessionHandle,
            _work: HlsOriginAccountWork,
            _class: HlsOriginWorkClass,
        ) -> Pin<Box<dyn Future<Output = Result<HlsPreparedOriginAccount, HlsBoundAccountAcquireErrorKind>> + Send + 'a>>
        {
            Box::pin(async move {
                let attempt = self.attempts.fetch_add(1, Ordering::AcqRel);
                match self.behavior {
                    PrepareBehavior::Stall => std::future::pending().await,
                    PrepareBehavior::RetryOnce if attempt == 0 => {
                        session.write().await.origin_account_rebind.mark_attempt_started(
                            Arc::from("unavailable"),
                            tuliprox_core::utils::current_time_millis(),
                        );
                        Err(HlsBoundAccountAcquireErrorKind::Unavailable)
                    }
                    PrepareBehavior::RetryOnce => Ok(HlsPreparedOriginAccount {
                        entry: LiveHlsOriginEntry::parse("https://origin.example/index.m3u8").unwrap(),
                        snapshot: HlsOriginAccountSnapshot::from_session(&*session.read().await),
                    }),
                }
            })
        }
    }

    fn fixture(behavior: PrepareBehavior) -> (HlsOriginIoContext, HlsSessionHandle, Arc<TestRuntime>) {
        let runtime = Arc::new(TestRuntime { attempts: AtomicUsize::new(0), behavior });
        let io = HlsOriginIoContext {
            ctx: HlsCtx::for_test(Config::default()),
            client_addr: "127.0.0.1:12345".parse().unwrap(),
            allow_grace: false,
            priority: 0,
            connection_kind: ConnectionKind::Normal,
            reservation_ttl_secs: 1,
            preacquired_provider_handle: None,
            started_generation: None,
            prepared_account: None,
            playback_kind: PlaybackKind::LiveHls,
            account_runtime: Some(runtime.clone()),
        };
        let session =
            Arc::new(tokio::sync::RwLock::new(HlsSession::new(HlsSessionKey::new(1, "runtime-backoff"), b"secret", 0)));
        (io, session, runtime)
    }

    #[tokio::test(start_paused = true)]
    async fn background_prepare_waits_for_rebind_backoff_before_retrying() {
        let (io, session, runtime) = fixture(PrepareBehavior::RetryOnce);
        let mut prepare = Box::pin(prepare_media_origin(Some(&io), &session));
        assert!(futures::poll!(prepare.as_mut()).is_pending());
        assert_eq!(runtime.attempts.load(Ordering::Acquire), 1);
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        assert!(futures::poll!(prepare.as_mut()).is_pending());
        assert_eq!(runtime.attempts.load(Ordering::Acquire), 1);
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        prepare.await.unwrap();
        assert_eq!(runtime.attempts.load(Ordering::Acquire), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_background_prepare_is_bounded_by_the_existing_object_budget() {
        let (io, session, runtime) = fixture(PrepareBehavior::Stall);
        let budget = io.ctx.hls_proxy.segment_fetch_policy().demand_wait_timeout_for_session(
            crate::segment_fetcher::HlsSegmentFetchWorkload::Clear,
            session.read().await.target_duration,
        );
        let mut prepare = Box::pin(prepare_media_origin(Some(&io), &session));
        assert!(futures::poll!(prepare.as_mut()).is_pending());
        tokio::time::advance(budget).await;
        assert_eq!(prepare.await, Err(HlsBoundAccountAcquireErrorKind::WaitTimedOut));
        assert_eq!(runtime.attempts.load(Ordering::Acquire), 1);
        assert_eq!(io.ctx.active_provider.get_provider_connections_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_prepare_returns_temporary_failure_without_background_waiting() {
        let (io, session, runtime) = fixture(PrepareBehavior::RetryOnce);
        let io = io.with_grace(true);
        assert_eq!(prepare_media_origin(Some(&io), &session).await, Err(HlsBoundAccountAcquireErrorKind::Unavailable));
        assert_eq!(runtime.attempts.load(Ordering::Acquire), 1);
        assert!(session.read().await.origin_account_rebind.next_rebind_allowed_at_ms.is_some());
    }
}
