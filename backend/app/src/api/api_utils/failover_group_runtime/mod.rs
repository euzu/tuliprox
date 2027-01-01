//! Runtime failover of failover group playback: the provider body behind an open client response
//! is replaced by another member when it fails, stalls or delivers slower than real time.

mod registry;
#[cfg(test)]
mod tests;

use super::{
    connection_priority_for_kind,
    failover_group::{
        acquire_group_member, effective_client_ip, end_fixed_member_streams, excluded_members, fix_switched_member,
        fix_switched_viewers, fixed_member_index_for, open_group_member, record_member_failure, AcquiredMember,
        GroupOpenRequest, GroupSelectionFailure, GroupSelectionRequest, OpenedGroupMember, ProbedPayload,
    },
    get_stream_options, StreamResponseMode,
};
use crate::{
    api::model::{AppState, BoxedProviderStream, StreamError},
    auth::Fingerprint,
    model::{ConfigTarget, ProxyUserCredentials},
    utils::debug_if_enabled,
};
use axum::http::HeaderMap;
use bytes::Bytes;
use futures::Future;
#[cfg(test)]
pub(crate) use registry::ManualSwitchCommand;
pub(crate) use registry::{DirectSwitchGuard, SharedSwitchGuard, SwitchReceiver, SwitchSender};
pub use registry::{FailoverSwitchRegistry, SwitchError};
use shared::model::{
    EventMessage, FailoverGroupPlayback, StreamChannel, StreamMemberInfo, SwitchReason, UserConnectionPermission,
    VideoCodec, VideoResolution,
};
use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{atomic::AtomicU8, Arc},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::time::Sleep;
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::AllocationId;
use tuliprox_mpegts::{
    packet::ts_null_packet_bytes,
    splice::{RealtimeMeter, SpliceOutput, TsSpliceAligner},
};
use tuliprox_repository::failover_group_repository::FailoverGroupRecord;
pub(crate) use tuliprox_session::failover_group::{BudgetDecision, FailoverBudget};
use tuliprox_session::{
    active_provider_manager::{ConnectionKind, ManagedProviderHandle},
    failover_group::{AudioSignature, FailureClass, SelectionMode},
    stream_options::StreamOptions,
    MemberBinding,
};

/// While a switch runs, a null packet this often keeps players and proxies from timing out.
const KEEPALIVE_INTERVAL: Duration = Duration::from_millis(500);
/// Longest stretch of a new member held back while waiting for its splice point (PAT/PMT and a
/// keyframe); beyond it the member starts at its first PAT.
const SPLICE_BUDGET_BYTES: usize = 8 * 1024 * 1024;
const SPLICE_BUDGET: Duration = Duration::from_secs(4);
/// Re-check interval while every candidate is busy during a switch.
const EXHAUSTED_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// Pause before a new round over members that all failed within one switch; it doubles per
/// round up to the maximum.
const NO_CANDIDATE_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const NO_CANDIDATE_RETRY_MAX_INTERVAL: Duration = Duration::from_secs(4);
/// Upper bound for the first bytes of a member opened at runtime.
const RUNTIME_OPEN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a switch away from a slow member waits for a free slot before that member may play on.
const SLOW_MEMBER_RETURN_DELAY: Duration = Duration::from_secs(3);

/// Everything a running group stream needs to open another member for its client.
pub(crate) struct GroupFailoverContext {
    pub app_state: Arc<AppState>,
    pub target: Arc<ConfigTarget>,
    /// `target.name` as the health and selection key, allocated once per stream.
    pub target_name: Arc<str>,
    pub group: Arc<FailoverGroupRecord>,
    pub playback: FailoverGroupPlayback,
    pub user: ProxyUserCredentials,
    pub fingerprint: Fingerprint,
    pub req_headers: HeaderMap,
    pub session_token: Arc<str>,
    pub connection_kind: ConnectionKind,
    pub connection_permission: UserConnectionPermission,
    pub share_stream: bool,
    pub base_channel: StreamChannel,
    /// Key of the shared stream this group stream feeds; its provider allocation moves with the
    /// member.
    pub shared_key: Option<Arc<str>>,
    /// Close reason of the slot a recording reserved; its worker reads it to tell a preemption from
    /// the end of the stream, also after the recording moved to another member.
    pub recording_slot: Option<Arc<AtomicU8>>,
}

/// The member a switch opened: its provider body and the slot it holds.
pub(crate) struct RuntimeMember {
    pub index: usize,
    pub stream: BoxedProviderStream,
    pub handle: Option<ManagedProviderHandle>,
    /// Cancelled when the provider manager preempts the member's slot.
    pub cancel: Option<CancellationToken>,
    /// The member's provider allocation; a shared stream owns it now.
    pub allocation_id: Option<AllocationId>,
}

pub(crate) type SwitchFuture = Pin<Box<dyn Future<Output = Option<RuntimeMember>> + Send>>;

/// Decides about and prepares member switches of one running group stream. The owner of the
/// provider handle (direct client stream or shared producer) executes them.
pub(crate) struct GroupFailoverDriver {
    ctx: Arc<GroupFailoverContext>,
    current: usize,
    budget: FailoverBudget,
    aligner: TsSpliceAligner,
    meter: RealtimeMeter,
    stall_timeout: Option<Duration>,
    stall: Pin<Box<Sleep>>,
    stall_armed: bool,
    hold_sleep: Pin<Box<Sleep>>,
    hold_deadline: Option<Instant>,
    keepalive: Pin<Box<Sleep>>,
    pending_since: Option<Instant>,
    underrun: bool,
    /// Queued output pieces sent before the provider body is polled again.
    pending_output: VecDeque<Bytes>,
    /// Provider allocation of the current member while a shared stream owns it.
    shared_allocation: Option<AllocationId>,
    /// Numeric stream uid for direct playbacks, used in switch diagnostics.
    stream_uid: Option<u32>,
    /// True once a switch replaced the member the driver started with.
    has_switched: bool,
}

impl GroupFailoverDriver {
    /// `burst_secs` is the resolved `shared_burst_secs` of the member the stream starts with.
    pub(crate) fn new(ctx: Arc<GroupFailoverContext>, current: usize, burst_secs: u64) -> Self {
        let failover = ctx.playback.failover;
        let trim_target = Duration::from_secs(burst_secs);
        let hold_limit = if failover.no_data_timeout_secs > 0 {
            SPLICE_BUDGET.min(Duration::from_secs(failover.no_data_timeout_secs) / 2)
        } else {
            SPLICE_BUDGET
        };
        // The first member starts at its first RAP even with a zero trim target; its budget is the
        // group hold limit, so the hold ends before the stall detector can fire.
        let mut aligner = TsSpliceAligner::new(SPLICE_BUDGET_BYTES, hold_limit, hold_limit, trim_target);
        aligner.begin_first_rap();
        Self {
            budget: FailoverBudget::new(&failover),
            aligner,
            meter: RealtimeMeter::new(failover.slow_source_pct, Duration::from_secs(failover.slow_source_secs)),
            stall_timeout: (failover.no_data_timeout_secs > 0)
                .then(|| Duration::from_secs(failover.no_data_timeout_secs)),
            stall: Box::pin(tokio::time::sleep(Duration::ZERO)),
            stall_armed: false,
            hold_sleep: Box::pin(tokio::time::sleep(Duration::ZERO)),
            hold_deadline: None,
            keepalive: Box::pin(tokio::time::sleep(Duration::ZERO)),
            pending_since: None,
            underrun: false,
            pending_output: VecDeque::new(),
            shared_allocation: None,
            stream_uid: None,
            has_switched: false,
            ctx,
            current,
        }
    }

    pub(crate) fn set_stream_uid(&mut self, stream_uid: u32) { self.stream_uid = Some(stream_uid); }

    pub(crate) fn group_vid(&self) -> u32 { self.ctx.group.group_vid.get() }

    fn record_emit(&mut self, first: &[u8], second: Option<&[u8]>, now: Instant) {
        let waited = self.pending_since.take().map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        self.stall_armed = false;
        self.budget.on_data(now);
        let mut slow = self.meter.observe(first, waited, now);
        if let Some(second) = second {
            slow |= self.meter.observe(second, Duration::ZERO, now);
        }
        if slow {
            self.underrun = true;
            self.meter.reset(now);
        }
        if !self.aligner.is_aligning() {
            self.hold_deadline = None;
        }
    }

    /// Hot path: aligns the chunk and does the per-chunk bookkeeping. `None` while the aligner
    /// holds packets back.
    pub(crate) fn process_chunk(&mut self, chunk: Bytes) -> Option<Bytes> {
        let now = clock_now();
        let prev_pes_hold = self.aligner.pes_hold_len();
        let (first, second) = match self.aligner.push(chunk, now) {
            SpliceOutput::Hold => {
                if self.aligner.pes_hold_len() > prev_pes_hold {
                    self.stall_armed = false;
                }
                return None;
            }
            SpliceOutput::Emit(packets) => (packets, None),
            SpliceOutput::EmitTwo(first, second) => (first, Some(second)),
        };
        self.record_emit(&first, second.as_deref(), now);
        if let Some(second) = second {
            self.queue_pending_output(second);
        }
        Some(first)
    }

    fn queue_pending_output(&mut self, bytes: Bytes) {
        if !bytes.is_empty() {
            self.pending_output.push_back(bytes);
        }
    }

    /// Next queued output piece, to send before polling the provider again.
    pub(crate) fn take_pending_output(&mut self) -> Option<Bytes> { self.pending_output.pop_front() }

    pub(crate) fn flush_held(&mut self) -> Option<Bytes> {
        self.hold_deadline = None;
        let now = clock_now();
        // The first member keeps its held packets without a PAT; a switched member ends without them.
        if self.has_switched {
            self.aligner.finish_at(now)
        } else {
            self.aligner.finish_first_rap_at(now)
        }
    }

    #[cfg(test)]
    pub(crate) fn is_aligning(&self) -> bool { self.aligner.is_aligning() }

    /// Flushes held bytes when the hold deadline expires while the member body is pending.
    pub(crate) fn poll_hold_flushed(&mut self, cx: &mut Context<'_>) -> Option<Bytes> {
        loop {
            let now = clock_now();
            // A wake instant that has come is evaluated before the next one is computed: the trimmer no longer
            // reports a passed wake instant, so recomputing first would skip it.
            let deadline = match self.hold_deadline {
                Some(deadline) if deadline <= now => deadline,
                _ => self.aligner.hold_deadline(now)?,
            };
            if self.hold_deadline != Some(deadline) {
                self.hold_sleep.as_mut().reset(tokio::time::Instant::from_std(deadline));
                self.hold_deadline = Some(deadline);
            }
            if self.hold_sleep.as_mut().poll(cx).is_pending() {
                return None;
            }
            let now = clock_now();
            if let Some(bytes) = self.aligner.poll_hold(now) {
                self.record_emit(&bytes, None, now);
                self.pending_since = Some(now);
                return Some(bytes);
            }
            if !self.aligner.is_aligning() {
                self.hold_deadline = None;
                return None;
            }
            self.hold_deadline = None;
        }
    }

    /// Called while the provider body is pending; true once it stayed silent for the stall timeout.
    pub(crate) fn poll_stalled(&mut self, cx: &mut Context<'_>) -> bool {
        let now = clock_now();
        // The wait also feeds the underrun meter, with or without a stall timeout.
        self.pending_since.get_or_insert(now);
        let Some(timeout) = self.stall_timeout else {
            return false;
        };
        if !self.stall_armed {
            self.stall.as_mut().reset(tokio::time::Instant::from_std(now + timeout));
            self.stall_armed = true;
        }
        self.stall.as_mut().poll(cx).is_ready()
    }

    /// True once the realtime meter detected an underrun; consumes the signal.
    pub(crate) fn take_underrun(&mut self) -> bool { std::mem::take(&mut self.underrun) }

    /// Records the failure of the current member and returns the future that opens the next one,
    /// or `None` when the budget is spent. The caller releases the current provider slot before
    /// it polls the future, so a retry on the same account finds its slot free.
    pub(crate) fn begin_switch(&mut self, reason: SwitchReason, status: Option<u16>) -> Option<SwitchFuture> {
        let now = clock_now();
        // A slow member still plays: when no switch is allowed it keeps playing, and the check
        // leaves the incident untouched.
        if reason == SwitchReason::Underrun && self.budget.would_give_up(now) {
            return None;
        }
        let group = &self.ctx.group;
        if reason != SwitchReason::Manual {
            // The member failed whether or not another one may take over.
            record_member_failure(
                &self.ctx.app_state.member_health,
                &group.members[self.current],
                None,
                failure_class_for(reason, status),
            );
        }
        let decision = self.budget.on_trigger(self.current, group.members.len(), now);
        let (exclude, prefer) = match decision {
            BudgetDecision::GiveUp => return None,
            BudgetDecision::RetrySame => (Vec::new(), Some(self.current)),
            BudgetDecision::Next { exclude } => (exclude, None),
        };
        let deadline = self.budget.deadline().unwrap_or(now);
        self.stall_armed = false;
        self.pending_since = None;
        self.keepalive.as_mut().reset(tokio::time::Instant::now() + KEEPALIVE_INTERVAL);
        Some(Box::pin(switch_member(
            Arc::clone(&self.ctx),
            SwitchRequest {
                shared_allocation: self.shared_allocation,
                stream_uid: self.stream_uid,
                previous: self.current,
                exclude,
                prefer,
                deadline: tokio::time::Instant::from_std(deadline),
                reason,
            },
        )))
    }

    /// Queues packets held by the outgoing member before a switch is polled or the next member
    /// is installed: the first member keeps its pre-RAP hold even without a PAT, while a later
    /// member drains only its post-alignment split-PES hold and keeps its drop policy when still
    /// aligning.
    pub(crate) fn release_member_held(&mut self) {
        let now = clock_now();
        if !self.has_switched {
            self.has_switched = true;
            self.hold_deadline = None;
            if let Some(held) = self.aligner.finish_first_rap_at(now) {
                self.queue_pending_output(held);
            }
            return;
        }
        if let Some(held) = self.aligner.flush_pes_hold(now) {
            self.queue_pending_output(held);
        }
    }

    /// Continues on the member a switch opened.
    pub(crate) fn on_switched(&mut self, index: usize) {
        let now = clock_now();
        self.release_member_held();
        self.budget.on_switched(index, self.current, now);
        self.current = index;
        self.aligner.begin_member(now);
        self.hold_deadline = None;
        self.meter.begin_member(now);
        self.stall_armed = false;
        self.pending_since = None;
        self.underrun = false;
    }

    /// While a switch runs: a null packet every `KEEPALIVE_INTERVAL`.
    pub(crate) fn poll_keepalive(&mut self, cx: &mut Context<'_>) -> Poll<Bytes> {
        if self.keepalive.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.keepalive.as_mut().reset(tokio::time::Instant::now() + KEEPALIVE_INTERVAL);
        Poll::Ready(ts_null_packet_bytes())
    }
}

/// Driver instants follow the Tokio clock, so the hold, stall and meter instants agree with the sleeps that
/// wake the driver (also under paused test time).
fn clock_now() -> Instant { tokio::time::Instant::now().into_std() }

/// How a member failure counts in the health index: an upstream error by its HTTP status, a
/// transport error without one; an ended, stalled or slow body as a stream failure.
pub(crate) fn failure_class_for(reason: SwitchReason, status: Option<u16>) -> FailureClass {
    match (reason, status.and_then(|status| axum::http::StatusCode::from_u16(status).ok())) {
        (SwitchReason::UpstreamError, Some(status)) => FailureClass::from_status(status),
        (SwitchReason::UpstreamError, None) => FailureClass::Transport,
        (SwitchReason::UpstreamEof | SwitchReason::Stall | SwitchReason::Underrun | SwitchReason::Manual, _) => {
            FailureClass::Stream
        }
    }
}

/// The token the provider manager cancels when it preempts the slot of `handle`.
pub(crate) fn member_cancel_token(handle: Option<&ManagedProviderHandle>) -> Option<CancellationToken> {
    handle.and_then(ManagedProviderHandle::handle).and_then(|handle| handle.cancel_token.clone())
}

struct SwitchRequest {
    /// Provider allocation of the replaced member, when a shared stream owns it.
    shared_allocation: Option<AllocationId>,
    stream_uid: Option<u32>,
    previous: usize,
    exclude: Vec<usize>,
    prefer: Option<usize>,
    deadline: tokio::time::Instant,
    reason: SwitchReason,
}

/// Selection mode of a runtime switch: prefer members like the one that played.
fn runtime_mode(ctx: &GroupFailoverContext, previous: usize) -> SelectionMode {
    let probe = ctx
        .app_state
        .member_health
        .health(&ctx.target_name, &ctx.group.members[previous], std::time::Instant::now())
        .probe;
    SelectionMode::Runtime {
        current_codec: probe.as_ref().map(|p| p.codec.clone()).unwrap_or_default(),
        current_resolution: probe.as_ref().map(|p| p.resolution.clone()).unwrap_or_default(),
        current_audio: probe.as_ref().map(|p| AudioSignature {
            codec: p.audio_codec.clone(),
            channels: p.audio_channels.clone(),
            language: p.audio_language.clone(),
        }),
        audio_language: ctx.playback.failover.audio_language,
    }
}

/// A manual switch is the reconnect preference of the viewer; an automatic
/// switch ends it. A restored previous member records nothing.
async fn sync_manual_switch_preference(
    ctx: &GroupFailoverContext,
    previous: usize,
    opened_index: usize,
    reason: SwitchReason,
    member_vid: u32,
) {
    let app_state = &ctx.app_state;
    let client_ip = effective_client_ip(&ctx.fingerprint.client_ip, &ctx.fingerprint.addr);
    let record = reason == SwitchReason::Manual && opened_index != previous;
    if ctx.shared_key.is_some() {
        if record || reason != SwitchReason::Manual {
            app_state
                .active_users
                .sync_shared_manual_switch_preference(
                    ctx.target.id,
                    ctx.group.group_vid.get(),
                    record.then_some(member_vid),
                )
                .await;
        }
    } else if record {
        app_state
            .active_users
            .record_manual_switch_preference(
                &ctx.user.username,
                &client_ip,
                ctx.target.id,
                ctx.group.group_vid.get(),
                member_vid,
            )
            .await;
    } else if reason != SwitchReason::Manual {
        app_state
            .active_users
            .clear_manual_switch_preference(&ctx.user.username, &client_ip, ctx.target.id, ctx.group.group_vid.get())
            .await;
    }
}

fn probe_codec_label(probe: Option<&tuliprox_session::failover_group::ProbePart>) -> String {
    match probe.map(|p| &p.codec) {
        Some(codec) if *codec != VideoCodec::Other => codec.to_string(),
        _ => "unknown".to_string(),
    }
}

fn probe_resolution_label(probe: Option<&tuliprox_session::failover_group::ProbePart>) -> String {
    match probe.map(|p| &p.resolution) {
        Some(resolution) if *resolution != VideoResolution::Unknown => resolution.to_string(),
        _ => "unknown".to_string(),
    }
}

fn log_member_switch(
    ctx: &GroupFailoverContext,
    stream_uid: Option<u32>,
    previous: usize,
    opened_member: &tuliprox_repository::failover_group_repository::GroupMember,
    reason: SwitchReason,
) {
    let now = std::time::Instant::now();
    let from_member = &ctx.group.members[previous];
    let from_member_vid = from_member.member_vid.get();
    let to_member_vid = opened_member.member_vid.get();
    let from_probe = ctx.app_state.member_health.health(&ctx.target_name, from_member, now).probe;
    let to_probe = ctx.app_state.member_health.health(&ctx.target_name, opened_member, now).probe;
    let from_codec = probe_codec_label(from_probe.as_ref());
    let to_codec = probe_codec_label(to_probe.as_ref());
    let from_res = probe_resolution_label(from_probe.as_ref());
    let to_res = probe_resolution_label(to_probe.as_ref());
    let format_changed = match (from_probe.as_ref(), to_probe.as_ref()) {
        (Some(from), Some(to)) => {
            (from.codec != VideoCodec::Other && to.codec != VideoCodec::Other && from.codec != to.codec)
                || (from.resolution != VideoResolution::Unknown
                    && to.resolution != VideoResolution::Unknown
                    && from.resolution != to.resolution)
        }
        _ => false,
    };
    let is_shared = ctx.shared_key.is_some();
    let uid_label = match stream_uid {
        Some(uid) => uid.to_string(),
        None if is_shared => "shared".to_string(),
        None => "none".to_string(),
    };
    log::info!(
        "Failover group switch: stream_uid={uid_label} group_vid={} from_member_vid={from_member_vid} to_member_vid={to_member_vid} reason={reason:?} shared={is_shared} from_codec=\"{from_codec}\" to_codec=\"{to_codec}\" from_resolution=\"{from_res}\" to_resolution=\"{to_res}\" format_changed={format_changed}",
        ctx.group.group_vid.get(),
    );
}

/// Takes over the opened member: a shared stream receives its provider slot, the session is bound
/// to it and the switch is announced.
async fn adopt_member(
    ctx: &GroupFailoverContext,
    detached: Option<AllocationId>,
    stream_uid: Option<u32>,
    previous: usize,
    reason: SwitchReason,
    opened: OpenedGroupMember,
    stream: BoxedProviderStream,
) -> Option<RuntimeMember> {
    let app_state = &ctx.app_state;
    let mut handle = opened.details.provider_handle;
    let cancel = member_cancel_token(handle.as_ref());
    let slot = handle.as_ref().and_then(ManagedProviderHandle::handle);
    if let (Some(reason), Some(slot)) = (&ctx.recording_slot, slot) {
        app_state.active_provider.report_close_reason_to(slot, reason);
    }
    let allocation_id = slot.map(|handle| handle.allocation_id);
    let provider = slot
        .and_then(|handle| handle.allocation.get_provider_name())
        .unwrap_or_else(|| Arc::clone(&opened.member.input_name));
    if let (Some(key), Some(detached)) = (&ctx.shared_key, detached) {
        let attached = match handle.take() {
            Some(handle) => app_state.shared_stream_manager.attach_provider(key, detached, handle).await,
            None => true,
        };
        if !attached {
            // The shared stream ended meanwhile; the dropped handle released its slot.
            return None;
        }
    }
    let member_vid = opened.member.member_vid.get();
    let member_info = StreamMemberInfo {
        title: Arc::clone(&opened.member.title),
        input_name: Arc::clone(&opened.member.input_name),
        provider: Arc::clone(&provider),
        member_vid: Some(member_vid),
    };
    app_state
        .active_users
        .bind_member(
            &ctx.user.username,
            &ctx.session_token,
            MemberBinding {
                group_vid: ctx.group.group_vid.get(),
                member_vid,
                member_index: opened.index,
                input_name: Arc::clone(&opened.member.input_name),
                member_title: Arc::clone(&opened.member.title),
                provider: Arc::clone(&provider),
            },
        )
        .await;
    sync_manual_switch_preference(ctx, previous, opened.index, reason, member_vid).await;
    if ctx.shared_key.is_some() {
        // Every viewer of the shared stream plays the new member, not only the one that started it.
        app_state
            .active_users
            .update_shared_group_provider(
                ctx.target.id,
                ctx.group.group_vid.get(),
                Arc::clone(&provider),
                Some(member_info),
            )
            .await;
        if reason == SwitchReason::Manual {
            fix_switched_viewers(app_state, ctx.target.id, &ctx.group, member_vid).await;
        } else {
            // Web player sessions fixed to another member end instead of going on with the new one.
            end_fixed_member_streams(app_state, ctx.target.id, &ctx.group, member_vid).await;
        }
    } else if reason == SwitchReason::Manual {
        // Before the new member can fail, so that a retry already knows it.
        fix_switched_member(app_state, &ctx.group, &ctx.session_token, member_vid);
    }
    app_state
        .active_users
        .update_session_provider_binding(&ctx.user.username, &ctx.session_token, provider, Arc::clone(&opened.url))
        .await;
    log_member_switch(ctx, stream_uid, previous, &opened.member, reason);
    app_state.event_manager.send_event(EventMessage::FailoverGroupMemberSwitched {
        target_id: ctx.target.id,
        group_vid: ctx.group.group_vid.get(),
        from_member_vid: ctx.group.members[previous].member_vid.get(),
        to_member_vid: member_vid,
        reason,
    });
    Some(RuntimeMember { index: opened.index, stream, handle, cancel, allocation_id })
}

fn make_selection_request<'a>(
    ctx: &'a GroupFailoverContext,
    mode: SelectionMode,
    priority: i8,
    exclude: &'a [usize],
    demoted_inputs: &'a [Arc<str>],
    prefer: Option<usize>,
    only: Option<usize>,
) -> GroupSelectionRequest<'a> {
    GroupSelectionRequest {
        mode,
        allow_provider_grace: false,
        exclude,
        demoted_inputs,
        prefer,
        only,
        allow_preempt: false,
        ..GroupSelectionRequest::new(
            &ctx.target_name,
            &ctx.group,
            ctx.playback.start,
            &ctx.fingerprint.addr,
            &ctx.user.username,
            priority,
            ctx.connection_kind,
        )
    }
}

fn make_open_request<'a>(
    ctx: &'a GroupFailoverContext,
    stream_options: &'a StreamOptions,
    priority: i8,
    deadline: tokio::time::Instant,
) -> GroupOpenRequest<'a> {
    GroupOpenRequest {
        app_state: &ctx.app_state,
        user: &ctx.user,
        fingerprint: &ctx.fingerprint,
        req_headers: &ctx.req_headers,
        group: &ctx.group,
        base_channel: &ctx.base_channel,
        stream_options,
        share_stream: ctx.share_stream,
        connection_permission: ctx.connection_permission,
        connection_kind: ctx.connection_kind,
        priority,
        session_token: &ctx.session_token,
        is_reopen: true,
        deadline,
    }
}

async fn restore_previous_member(
    ctx: &GroupFailoverContext,
    stream_options: &StreamOptions,
    mode: SelectionMode,
    priority: i8,
    shared_allocation: Option<AllocationId>,
    stream_uid: Option<u32>,
    previous: usize,
) -> Option<RuntimeMember> {
    let app_state = &ctx.app_state;
    let all_others: Vec<usize> = (0..ctx.group.members.len()).filter(|&i| i != previous).collect();
    let restore_req = make_selection_request(ctx, mode, priority, &all_others, &[], Some(previous), None);
    let mut acquired = acquire_group_member(app_state, restore_req).await.ok()?;
    if acquired.index != previous {
        app_state.connection_manager.release_provider_handle(acquired.handle.disarm());
        return None;
    }
    let open_deadline = tokio::time::Instant::now() + RUNTIME_OPEN_TIMEOUT;
    let open_req = make_open_request(ctx, stream_options, priority, open_deadline);
    let mut opened = open_group_member(&open_req, acquired).await.ok()?;
    let (Some(stream), ProbedPayload::Ts) = (opened.details.stream.take(), opened.payload) else {
        app_state.connection_manager.release_managed_provider_handle(opened.details.provider_handle);
        return None;
    };
    adopt_member(ctx, shared_allocation, stream_uid, previous, SwitchReason::Manual, opened, stream).await
}

/// Asks for the slow member alone, so it never wins against another member and its own paused circuit
/// does not hold it back.
async fn acquire_slow_member(
    ctx: &GroupFailoverContext,
    mode: SelectionMode,
    priority: i8,
    hard_exclude: &[usize],
    demoted_inputs: &[Arc<str>],
    previous: usize,
    deadline: tokio::time::Instant,
) -> Option<AcquiredMember> {
    let app_state = &ctx.app_state;
    let excluded = excluded_members(app_state, &ctx.group, &ctx.user, priority, hard_exclude);
    let req = make_selection_request(ctx, mode, priority, &excluded, demoted_inputs, None, Some(previous));
    tokio::time::timeout_at(deadline, acquire_group_member(app_state, req)).await.ok().and_then(Result::ok)
}

#[allow(clippy::too_many_lines)]
async fn switch_member(ctx: Arc<GroupFailoverContext>, request: SwitchRequest) -> Option<RuntimeMember> {
    let SwitchRequest { previous, mut exclude, mut prefer, deadline, reason, shared_allocation, stream_uid } = request;
    let app_state = &ctx.app_state;
    let priority = connection_priority_for_kind(&ctx.user, ctx.connection_kind);
    let stream_options = get_stream_options(&app_state.app_config, StreamResponseMode::Stream);
    let mode = runtime_mode(&ctx, previous);
    let mut demoted_inputs: Vec<Arc<str>> = Vec::new();
    // Members a new round must not try again within this switch: their provider refused the
    // account (auth, capacity) or delivers nothing that can be spliced.
    let mut hard_exclude: Vec<usize> = Vec::new();
    let mut round_pause = NO_CANDIDATE_RETRY_INTERVAL;
    let mut retried_others = false;
    // A shared producer keeps its failover for every viewer. A direct stream of a web player
    // session fixed to one member only ever reopens that member, and a manual switch is exempt.
    let only = if reason == SwitchReason::Manual || ctx.shared_key.is_some() {
        None
    } else {
        fixed_member_index_for(app_state, &ctx.group, Some(&ctx.fingerprint), Some(&ctx.session_token))
    };
    // A slow member still plays: it may be opened again once no other member can take over.
    let slow = reason == SwitchReason::Underrun;
    let now = tokio::time::Instant::now();
    let mut slow_return_at = now + SLOW_MEMBER_RETURN_DELAY.min(deadline.saturating_duration_since(now) / 2);
    if slow && only == Some(previous) {
        exclude.retain(|index| *index != previous);
    }
    if let Some(key) = &ctx.shared_key {
        // Subscribers stay while the failed member's slot is given back. Without the expected
        // allocation the shared stream is no longer this one's and nothing may be switched.
        let detached = match shared_allocation {
            Some(allocation_id) => app_state.shared_stream_manager.detach_provider(key, allocation_id).await,
            None => false,
        };
        if !detached {
            return None;
        }
    }
    loop {
        if tokio::time::Instant::now() >= deadline || only.is_some_and(|only| exclude.contains(&only)) {
            break;
        }
        let wanted = prefer.take();
        let excluded = excluded_members(app_state, &ctx.group, &ctx.user, priority, &exclude);
        let req = make_selection_request(&ctx, mode.clone(), priority, &excluded, &demoted_inputs, wanted, only);
        let mut slow_returned = false;
        let acquired = match tokio::time::timeout_at(deadline, acquire_group_member(app_state, req)).await {
            Ok(Ok(acquired)) => acquired,
            Ok(Err(GroupSelectionFailure::Exhausted)) => {
                // A released slot frees once its provider body has ended, which happens
                // asynchronously; the slot this stream just gave back is worth waiting for.
                prefer = wanted;
                let now = tokio::time::Instant::now();
                // No other member has a free slot: the slow member may return.
                let returned = if slow && only.is_none() && now >= slow_return_at {
                    acquire_slow_member(
                        &ctx,
                        mode.clone(),
                        priority,
                        &hard_exclude,
                        &demoted_inputs,
                        previous,
                        deadline,
                    )
                    .await
                } else {
                    None
                };
                let Some(acquired) = returned else {
                    tokio::time::sleep_until(deadline.min(now + EXHAUSTED_RETRY_INTERVAL)).await;
                    continue;
                };
                slow_return_at = now + NO_CANDIDATE_RETRY_INTERVAL;
                slow_returned = true;
                acquired
            }
            Ok(Err(failure @ (GroupSelectionFailure::NoCandidate | GroupSelectionFailure::Maintenance))) => {
                if reason == SwitchReason::Manual || only.is_some() {
                    break;
                }
                let maintenance = failure == GroupSelectionFailure::Maintenance;
                let slow_may_return = slow && !hard_exclude.contains(&previous);
                if maintenance && !slow_may_return {
                    break;
                }
                // The slow member returns only after a new round over the others found none: a stuttering
                // picture is better than none. Each return needs its own round, so a slow member that fails
                // to open again is not retried without a pause and recovered members get their turn.
                let returned = if slow_may_return && retried_others {
                    acquire_slow_member(
                        &ctx,
                        mode.clone(),
                        priority,
                        &hard_exclude,
                        &demoted_inputs,
                        previous,
                        deadline,
                    )
                    .await
                } else {
                    None
                };
                let Some(acquired) = returned else {
                    // Every other member failed in this switch: start a new round over them after a
                    // pause, still bounded by the budget. The replaced member stays out.
                    exclude.retain(|index| *index == previous || hard_exclude.contains(index));
                    retried_others = true;
                    tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + round_pause)).await;
                    round_pause = (round_pause * 2).min(NO_CANDIDATE_RETRY_MAX_INTERVAL);
                    continue;
                };
                retried_others = false;
                slow_returned = true;
                acquired
            }
            Err(_) => break,
        };
        let open_deadline = deadline.min(tokio::time::Instant::now() + RUNTIME_OPEN_TIMEOUT);
        let open_req = make_open_request(&ctx, &stream_options, priority, open_deadline);
        match open_group_member(&open_req, acquired).await {
            Ok(mut opened) => {
                let stream = opened.details.stream.take();
                let (Some(stream), ProbedPayload::Ts) = (stream, opened.payload) else {
                    // Only MPEG-TS can be spliced into the running response.
                    app_state.connection_manager.release_managed_provider_handle(opened.details.provider_handle);
                    if reason == SwitchReason::Manual {
                        break;
                    }
                    exclude.push(opened.index);
                    hard_exclude.push(opened.index);
                    continue;
                };
                return adopt_member(&ctx, shared_allocation, stream_uid, previous, reason, opened, stream).await;
            }
            Err(failure) => {
                if reason == SwitchReason::Manual {
                    break;
                }
                if matches!(failure.class, FailureClass::Auth | FailureClass::Capacity) {
                    if !demoted_inputs.contains(&failure.input_name) {
                        demoted_inputs.push(failure.input_name);
                    }
                    hard_exclude.push(failure.index);
                }
                exclude.push(failure.index);
                if slow_returned {
                    // The slow member failed to open again: the others get a new round first, after a pause.
                    exclude.retain(|index| *index == previous || hard_exclude.contains(index));
                    tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + round_pause)).await;
                    round_pause = (round_pause * 2).min(NO_CANDIDATE_RETRY_MAX_INTERVAL);
                }
            }
        }
    }
    if reason == SwitchReason::Manual {
        return restore_previous_member(&ctx, &stream_options, mode, priority, shared_allocation, stream_uid, previous)
            .await;
    }
    None
}

/// How a group playback's member body ended for good: no member could take over.
#[derive(Debug)]
pub(crate) enum GroupEnd {
    Eof,
    Error(StreamError),
    Stalled,
    /// A switch was started for `reason` but no member could be opened within the budget.
    SwitchFailed {
        reason: SwitchReason,
    },
}

#[derive(Debug)]
pub(crate) enum GroupPoll {
    Data(Bytes),
    /// A null packet sent while a switch runs: keeps the connection alive, carries no media.
    Keepalive(Bytes),
    Pending,
    Ended(GroupEnd),
}

/// Owner of a group playback's provider slot and body: the direct client stream or the producer
/// of a shared stream.
pub(crate) trait MemberHost {
    fn member_body(&mut self) -> Option<&mut BoxedProviderStream>;
    /// True when the provider manager preempted the current member's slot: no failover then.
    fn member_preempted(&self) -> bool;
    /// Gives up the failed member's body and slot before the next member is acquired, so the
    /// same account can be reused.
    fn release_member(&mut self);
    fn install_member(&mut self, member: RuntimeMember);
}

/// The cooldown window between accepted manual failover switch commands.
pub(crate) const MANUAL_SWITCH_COOLDOWN: std::time::Duration = tuliprox_session::MANUAL_SWITCH_COOLDOWN;

/// The switch state machine of a group playback, shared by its direct and shared hosts.
pub(crate) struct GroupSwitcher {
    driver: GroupFailoverDriver,
    /// The switch in flight and the failure that started it.
    switch: Option<(SwitchFuture, SwitchReason)>,
    deferred_end: Option<GroupEnd>,
    manual_switch_rx: SwitchReceiver,
    manual_switch_tx: SwitchSender,
    manual_respondent: Option<tokio::sync::oneshot::Sender<Result<(), SwitchError>>>,
    manual_target_index: Option<usize>,
    last_manual_switch: Option<tokio::time::Instant>,
}

impl GroupSwitcher {
    pub(crate) fn new(driver: GroupFailoverDriver) -> Self {
        let (manual_switch_tx, manual_switch_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            driver,
            switch: None,
            deferred_end: None,
            manual_switch_rx,
            manual_switch_tx,
            manual_respondent: None,
            manual_target_index: None,
            last_manual_switch: None,
        }
    }

    pub(crate) fn switch_sender(&self) -> SwitchSender { self.manual_switch_tx.clone() }

    /// True while another member is being opened.
    pub(crate) fn is_switching(&self) -> bool { self.switch.is_some() }

    /// Polls the member body of `host`, switching members underneath it when it fails.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn poll_member(&mut self, host: &mut impl MemberHost, cx: &mut Context<'_>) -> GroupPoll {
        while let Poll::Ready(Some(cmd)) = self.manual_switch_rx.poll_recv(cx) {
            if self.is_switching() {
                let _ = cmd.respondent.send(Err(SwitchError::InProgress));
                continue;
            }
            let target_member_vid = cmd.target_member_vid;
            let target_index =
                self.driver.ctx.group.members.iter().position(|m| m.member_vid.get() == target_member_vid);
            let Some(target_index) = target_index else {
                let _ = cmd.respondent.send(Err(SwitchError::MemberNotFound));
                continue;
            };
            if target_index == self.driver.current {
                let _ = cmd.respondent.send(Ok(()));
                continue;
            }
            let now = tokio::time::Instant::now();
            if let Some(last) = self.last_manual_switch {
                let elapsed = now.saturating_duration_since(last);
                if elapsed < MANUAL_SWITCH_COOLDOWN {
                    let retry_after = MANUAL_SWITCH_COOLDOWN.saturating_sub(elapsed);
                    let _ = cmd.respondent.send(Err(SwitchError::Cooldown { retry_after }));
                    continue;
                }
            }
            let _ = self.start_manual_switch(host, target_index, cmd.respondent);
        }

        loop {
            if let Some(packets) = self.driver.take_pending_output() {
                return GroupPoll::Data(packets);
            }
            if let Some(end) = self.deferred_end.take() {
                return GroupPoll::Ended(end);
            }
            if let Some((switch, reason)) = self.switch.as_mut() {
                let reason = *reason;
                match switch.as_mut().poll(cx) {
                    Poll::Ready(Some(member)) => {
                        self.switch = None;
                        let is_manual = reason == SwitchReason::Manual;
                        let target_index = self.manual_target_index.take();
                        let respondent = self.manual_respondent.take();

                        self.driver.on_switched(member.index);
                        self.driver.shared_allocation = member.allocation_id;
                        host.install_member(member);

                        if is_manual {
                            if let Some(resp) = respondent {
                                if Some(self.driver.current) == target_index {
                                    let _ = resp.send(Ok(()));
                                } else {
                                    let _ = resp.send(Err(SwitchError::TargetFailedRestored));
                                }
                            }
                        }
                        continue;
                    }
                    Poll::Ready(None) => {
                        self.switch = None;
                        if reason == SwitchReason::Manual {
                            if let Some(resp) = self.manual_respondent.take() {
                                let _ = resp.send(Err(SwitchError::TargetFailedUnrestored));
                            }
                        }
                        return self.end_with_flush(GroupEnd::SwitchFailed { reason });
                    }
                    Poll::Pending => {
                        return match self.driver.poll_keepalive(cx) {
                            Poll::Ready(keepalive) => GroupPoll::Keepalive(keepalive),
                            Poll::Pending => GroupPoll::Pending,
                        };
                    }
                }
            }
            let Some(body) = host.member_body() else {
                return GroupPoll::Ended(GroupEnd::Eof);
            };
            match body.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    let packets = self.driver.process_chunk(chunk);
                    if self.driver.take_underrun() {
                        // The packets already read still go out; the next poll switches.
                        self.start_switch(host, SwitchReason::Underrun, None);
                    }
                    if let Some(packets) = packets {
                        return GroupPoll::Data(packets);
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    if !self.start_switch(host, SwitchReason::UpstreamError, err.provider_http_status()) {
                        return self.end_with_flush(GroupEnd::Error(err));
                    }
                }
                Poll::Ready(None) => {
                    if !self.start_switch(host, SwitchReason::UpstreamEof, None) {
                        return self.end_with_flush(GroupEnd::Eof);
                    }
                }
                Poll::Pending => {
                    if let Some(packets) = self.driver.poll_hold_flushed(cx) {
                        return GroupPoll::Data(packets);
                    }
                    if !self.driver.poll_stalled(cx) {
                        return GroupPoll::Pending;
                    }
                    if !self.start_switch(host, SwitchReason::Stall, None) {
                        return self.end_with_flush(GroupEnd::Stalled);
                    }
                }
            }
        }
    }

    fn end_with_flush(&mut self, end: GroupEnd) -> GroupPoll {
        if let Some(bytes) = self.driver.flush_held() {
            self.deferred_end = Some(end);
            GroupPoll::Data(bytes)
        } else {
            GroupPoll::Ended(end)
        }
    }

    fn start_switch(&mut self, host: &mut impl MemberHost, reason: SwitchReason, status: Option<u16>) -> bool {
        if host.member_preempted() {
            return false;
        }
        let Some(switch) = self.driver.begin_switch(reason, status) else {
            return false;
        };
        debug_if_enabled!("Group stream {} lost its member ({reason:?}); switching", self.driver.group_vid());
        self.driver.release_member_held();
        host.release_member();
        self.switch = Some((switch, reason));
        true
    }

    fn start_manual_switch(
        &mut self,
        host: &mut impl MemberHost,
        target_index: usize,
        respondent: tokio::sync::oneshot::Sender<Result<(), SwitchError>>,
    ) -> bool {
        if host.member_preempted() {
            let _ = respondent.send(Err(SwitchError::Preempted));
            return false;
        }
        let now = clock_now();
        let deadline = now + RUNTIME_OPEN_TIMEOUT;
        let previous = self.driver.current;
        let exclude: Vec<usize> = (0..self.driver.ctx.group.members.len()).filter(|&i| i != target_index).collect();
        self.driver.stall_armed = false;
        self.driver.pending_since = None;
        self.driver.keepalive.as_mut().reset(tokio::time::Instant::now() + KEEPALIVE_INTERVAL);

        let shared_allocation = self.driver.shared_allocation;
        self.driver.release_member_held();
        host.release_member();

        let ctx = Arc::clone(&self.driver.ctx);
        let future = Box::pin(switch_member(
            ctx,
            SwitchRequest {
                shared_allocation,
                stream_uid: self.driver.stream_uid,
                previous,
                exclude,
                prefer: Some(target_index),
                deadline: tokio::time::Instant::from_std(deadline),
                reason: SwitchReason::Manual,
            },
        ));
        self.switch = Some((future, SwitchReason::Manual));
        self.manual_target_index = Some(target_index);
        self.manual_respondent = Some(respondent);
        self.last_manual_switch = Some(tokio::time::Instant::now());
        true
    }
}

/// The producer of a shared group stream: forwards the member body to the shared stream and
/// replaces the member underneath it when it fails. The shared stream owns the provider slot.
pub(crate) struct GroupFailoverStream {
    switcher: GroupSwitcher,
    host: SharedMemberHost,
    _switch_guard: Option<SharedSwitchGuard>,
}

struct SharedMemberHost {
    body: Option<BoxedProviderStream>,
    /// Preemption of the current member's slot.
    member_cancel: Option<CancellationToken>,
}

impl MemberHost for SharedMemberHost {
    fn member_body(&mut self) -> Option<&mut BoxedProviderStream> { self.body.as_mut() }

    fn member_preempted(&self) -> bool { self.member_cancel.as_ref().is_some_and(CancellationToken::is_cancelled) }

    fn release_member(&mut self) { self.body = None; }

    fn install_member(&mut self, member: RuntimeMember) {
        self.member_cancel = member.cancel;
        self.body = Some(member.stream);
    }
}

impl GroupFailoverStream {
    /// `slot` is the provider handle of the first member, which the shared stream takes over.
    pub(crate) fn new(
        mut driver: GroupFailoverDriver,
        inner: BoxedProviderStream,
        slot: Option<&ManagedProviderHandle>,
    ) -> Self {
        driver.shared_allocation = slot.and_then(ManagedProviderHandle::handle).map(|handle| handle.allocation_id);
        let target_id = driver.ctx.target.id;
        let group_vid = driver.ctx.group.group_vid.get();
        let switcher = GroupSwitcher::new(driver);
        let switch_guard = switcher.driver.ctx.app_state.failover_switch_registry.register_shared(
            target_id,
            group_vid,
            switcher.switch_sender(),
        );
        Self {
            switcher,
            host: SharedMemberHost { body: Some(inner), member_cancel: member_cancel_token(slot) },
            _switch_guard: Some(switch_guard),
        }
    }
}

impl futures::Stream for GroupFailoverStream {
    type Item = Result<Bytes, StreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.switcher.poll_member(&mut this.host, cx) {
            GroupPoll::Data(packets) | GroupPoll::Keepalive(packets) => Poll::Ready(Some(Ok(packets))),
            GroupPoll::Pending => Poll::Pending,
            GroupPoll::Ended(GroupEnd::Error(err)) => Poll::Ready(Some(Err(err))),
            GroupPoll::Ended(GroupEnd::Eof | GroupEnd::Stalled | GroupEnd::SwitchFailed { .. }) => Poll::Ready(None),
        }
    }
}
