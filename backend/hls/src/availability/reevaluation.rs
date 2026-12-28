//! The availability reevaluation worker.
//!
//! One owner per session re-asks "is this session playable?" until the answer
//! settles or the deadline passes: schedule an attempt, evaluate the acceptance
//! directive it produces, hand off to the next owner or finish the cycle. The
//! backoff and the attempt/deadline caps that bound the loop live here too.

use super::{
    hls_manifest_acceptance_directive_for_reevaluation, terminal_cutover::member_failover_reserve_evidence,
    HlsManifestAcceptanceDirective, HlsTerminalFailedClosedReason, HLS_AVAILABILITY_REEVALUATION_DEADLINE_MS,
    HLS_AVAILABILITY_REEVALUATION_MAX_ATTEMPTS, HLS_AVAILABILITY_REEVALUATION_MAX_BACKOFF_MS,
    HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS,
};
use crate::{
    availability_reevaluation::{
        HlsAvailabilityOwnerHandoffDecision, HlsAvailabilityOwnerWait, HlsAvailabilityReevaluationFinishDecision,
        HlsAvailabilityReevaluationFinishReason, HlsAvailabilityReevaluationMode, HlsAvailabilityReevaluationOwnerKey,
        HlsAvailabilityReevaluationOwnership, HlsAvailabilityReevaluationRegistration,
    },
    hls_ctx::HlsCtx,
    origin_account_runtime::HlsMemberUnhealthyReason,
    post_refresh_availability::{
        evaluate_active_terminal_leases_for_reevaluation, evaluate_owner_failure_fallback, wait_for_owner_resolution,
        HlsLiveReserveDeadline, HlsPostRefreshOwnerResolution, HlsPostRefreshTerminalEvaluation,
    },
    refresh::{
        maybe_trigger_origin_refresh_with_outcome, HlsOriginRefreshTriggerOutcome, HlsPostRefreshAvailabilityAction,
        OriginRefreshRequest,
    },
    session_store::HlsSessionHandle,
};
use log::warn;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HlsAvailabilityReevaluationAttempt {
    Evaluated(Box<HlsManifestAcceptanceDirective>),
    StateContention,
    Superseded,
}

fn availability_reevaluation_backoff_ms(attempts_completed: u8) -> u64 {
    let exponent = u32::from(attempts_completed.saturating_sub(1)).min(31);
    1_u64.checked_shl(exponent).unwrap_or(u64::MAX).min(HLS_AVAILABILITY_REEVALUATION_MAX_BACKOFF_MS)
}

enum HlsAvailabilityWorkerHandoff {
    Continue { session: HlsSessionHandle, owner_key: HlsAvailabilityReevaluationOwnerKey },
    NoCurrentSession,
    Superseded,
}

async fn handoff_to_current_availability_reevaluation(
    ctx: &HlsCtx,
    stale_owner_key: &HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
) -> HlsAvailabilityWorkerHandoff {
    let Some(current_session) =
        ctx.hls_proxy.sessions().get_by_proxy_session_id(&stale_owner_key.proxy_session_id).await
    else {
        return HlsAvailabilityWorkerHandoff::NoCurrentSession;
    };
    let Some(current_owner_key) =
        ctx.hls_proxy.availability_reevaluation_owner_key(&current_session, &stale_owner_key.proxy_session_id).await
    else {
        return HlsAvailabilityWorkerHandoff::NoCurrentSession;
    };
    match ownership.handoff_to(stale_owner_key, current_owner_key.clone()) {
        HlsAvailabilityOwnerHandoffDecision::Continue { owner_key } => {
            HlsAvailabilityWorkerHandoff::Continue { session: current_session, owner_key }
        }
        HlsAvailabilityOwnerHandoffDecision::AlreadyCurrent => {
            HlsAvailabilityWorkerHandoff::Continue { session: current_session, owner_key: current_owner_key }
        }
        HlsAvailabilityOwnerHandoffDecision::Superseded => HlsAvailabilityWorkerHandoff::Superseded,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HlsAvailabilityAttemptSchedule {
    Backoff,
    EvidenceOrDeadline,
    RefreshCompletion,
    DebouncedUntil { retry_at_ms: u64 },
}

impl HlsAvailabilityAttemptSchedule {
    pub(super) fn wake_at_ms(self, now_ms: u64, attempts_completed: u8, cycle_deadline_ms: u64) -> Option<u64> {
        match self {
            Self::EvidenceOrDeadline => None,
            Self::Backoff => {
                let retry_at_ms = now_ms.saturating_add(availability_reevaluation_backoff_ms(attempts_completed));
                (retry_at_ms <= cycle_deadline_ms).then_some(retry_at_ms)
            }
            Self::RefreshCompletion => Some(cycle_deadline_ms),
            Self::DebouncedUntil { retry_at_ms } => Some(retry_at_ms.min(cycle_deadline_ms)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HlsAvailabilityRefreshTriggerDecision {
    FinishCycle,
    Wait(HlsAvailabilityAttemptSchedule),
    Handoff,
}

pub(super) const fn availability_refresh_trigger_decision(
    outcome: HlsOriginRefreshTriggerOutcome,
    terminal_evaluation_pending: bool,
) -> HlsAvailabilityRefreshTriggerDecision {
    match outcome {
        HlsOriginRefreshTriggerOutcome::AttemptCompleted if terminal_evaluation_pending => {
            HlsAvailabilityRefreshTriggerDecision::Wait(HlsAvailabilityAttemptSchedule::EvidenceOrDeadline)
        }
        HlsOriginRefreshTriggerOutcome::Started if terminal_evaluation_pending => {
            HlsAvailabilityRefreshTriggerDecision::Wait(HlsAvailabilityAttemptSchedule::RefreshCompletion)
        }
        HlsOriginRefreshTriggerOutcome::AttemptCompleted | HlsOriginRefreshTriggerOutcome::Started => {
            HlsAvailabilityRefreshTriggerDecision::FinishCycle
        }
        HlsOriginRefreshTriggerOutcome::InFlight => {
            HlsAvailabilityRefreshTriggerDecision::Wait(HlsAvailabilityAttemptSchedule::RefreshCompletion)
        }
        HlsOriginRefreshTriggerOutcome::DebouncedUntil { retry_at_ms } => {
            HlsAvailabilityRefreshTriggerDecision::Wait(HlsAvailabilityAttemptSchedule::DebouncedUntil { retry_at_ms })
        }
        HlsOriginRefreshTriggerOutcome::RecoveryPressureSuperseded => HlsAvailabilityRefreshTriggerDecision::Handoff,
        HlsOriginRefreshTriggerOutcome::RecoveryPressureStateContention
        | HlsOriginRefreshTriggerOutcome::SessionUnavailable => {
            HlsAvailabilityRefreshTriggerDecision::Wait(HlsAvailabilityAttemptSchedule::Backoff)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HlsAvailabilityWorkerDecision {
    ContinueAttempts(HlsAvailabilityAttemptSchedule),
    RestartCycle,
    Stop,
}

fn finish_availability_reevaluation_cycle(
    ownership: &HlsAvailabilityReevaluationOwnership,
    owner_key: &HlsAvailabilityReevaluationOwnerKey,
    reason: HlsAvailabilityReevaluationFinishReason,
) -> HlsAvailabilityWorkerDecision {
    match ownership.finish_cycle(owner_key, reason) {
        HlsAvailabilityReevaluationFinishDecision::StartSuccessor => HlsAvailabilityWorkerDecision::RestartCycle,
        HlsAvailabilityReevaluationFinishDecision::Complete | HlsAvailabilityReevaluationFinishDecision::Superseded => {
            HlsAvailabilityWorkerDecision::Stop
        }
    }
}

async fn handoff_availability_reevaluation_worker(
    ctx: &HlsCtx,
    session: &mut HlsSessionHandle,
    owner_key: &mut HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
    refresh_request: &mut OriginRefreshRequest,
) -> HlsAvailabilityWorkerDecision {
    match handoff_to_current_availability_reevaluation(ctx, owner_key, ownership).await {
        HlsAvailabilityWorkerHandoff::Continue { session: current_session, owner_key: current_owner_key } => {
            *session = current_session;
            *owner_key = current_owner_key;
            refresh_request.session = Arc::clone(session);
            HlsAvailabilityWorkerDecision::RestartCycle
        }
        HlsAvailabilityWorkerHandoff::NoCurrentSession | HlsAvailabilityWorkerHandoff::Superseded => {
            ownership.discard_superseded(owner_key);
            HlsAvailabilityWorkerDecision::Stop
        }
    }
}

async fn handle_evaluated_availability_directive(
    ctx: &HlsCtx,
    session: &mut HlsSessionHandle,
    owner_key: &mut HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
    refresh_request: &mut OriginRefreshRequest,
    directive: HlsManifestAcceptanceDirective,
    terminal_evaluation_pending: bool,
) -> HlsAvailabilityWorkerDecision {
    if refresh_request.attempt.is_none() {
        refresh_request.attempt = ctx.hls_proxy.prepare_manifest_attempt(refresh_request).await;
        if refresh_request.attempt.is_none() {
            return HlsAvailabilityWorkerDecision::ContinueAttempts(HlsAvailabilityAttemptSchedule::Backoff);
        }
    }
    if !directive.trigger.starts_episode() {
        if terminal_evaluation_pending {
            return HlsAvailabilityWorkerDecision::ContinueAttempts(HlsAvailabilityAttemptSchedule::EvidenceOrDeadline);
        }
        return finish_availability_reevaluation_cycle(
            ownership,
            owner_key,
            HlsAvailabilityReevaluationFinishReason::Evaluated,
        );
    }
    if !ownership.is_current(owner_key) {
        ownership.discard_superseded(owner_key);
        return HlsAvailabilityWorkerDecision::Stop;
    }
    if !ctx.hls_proxy.availability_reevaluation_session_is_current(session, owner_key).await {
        return handoff_availability_reevaluation_worker(ctx, session, owner_key, ownership, refresh_request).await;
    }
    refresh_request.acceptance_directive = directive;
    refresh_request.now_ms = ctx.hls_proxy.now_ms();
    let trigger_decision = availability_refresh_trigger_decision(
        maybe_trigger_origin_refresh_with_outcome(refresh_request.clone()).await,
        terminal_evaluation_pending,
    );
    match trigger_decision {
        HlsAvailabilityRefreshTriggerDecision::FinishCycle => finish_availability_reevaluation_cycle(
            ownership,
            owner_key,
            HlsAvailabilityReevaluationFinishReason::Evaluated,
        ),
        HlsAvailabilityRefreshTriggerDecision::Wait(schedule) => {
            HlsAvailabilityWorkerDecision::ContinueAttempts(schedule)
        }
        HlsAvailabilityRefreshTriggerDecision::Handoff => {
            handoff_availability_reevaluation_worker(ctx, session, owner_key, ownership, refresh_request).await
        }
    }
}

pub(crate) struct HlsAvailabilityReevaluationCycle {
    pub(crate) deadline_ms: u64,
    pub(crate) attempts_completed: u8,
    pub(crate) live_reserve_deadline: Option<HlsLiveReserveDeadline>,
    pub(crate) retain_post_refresh_owner: bool,
    pub(crate) failed_closed_retry: Option<HlsTerminalFailedClosedReason>,
    pub(crate) awaiting_evidence: bool,
    pub(crate) handoff_defer_until_ms: Option<u64>,
    /// Binding generation of the handoff the deferral belongs to. A deferral keyed to a
    /// finished handoff does not block a switch request for a later failure.
    pub(crate) handoff_defer_binding_generation: Option<u64>,
}

impl HlsAvailabilityReevaluationCycle {
    pub(crate) fn new(now_ms: u64) -> Self {
        Self {
            deadline_ms: now_ms.saturating_add(HLS_AVAILABILITY_REEVALUATION_DEADLINE_MS),
            attempts_completed: 0,
            live_reserve_deadline: None,
            retain_post_refresh_owner: false,
            failed_closed_retry: None,
            awaiting_evidence: false,
            handoff_defer_until_ms: None,
            handoff_defer_binding_generation: None,
        }
    }

    pub(crate) fn effective_deadline_ms(&self) -> u64 {
        self.handoff_defer_until_ms.map_or(self.deadline_ms, |defer| defer.max(self.deadline_ms))
    }

    /// Starts the next cycle of the same worker. A member-handoff deferral belongs to one handoff,
    /// so the next cycle starts without it when that handoff is over.
    pub(crate) fn successor(&self, now_ms: u64, same_handoff: bool) -> Self {
        if same_handoff {
            self.restart(now_ms)
        } else {
            Self::new(now_ms)
        }
    }

    pub(crate) fn restart(&self, now_ms: u64) -> Self {
        let mut cycle = Self::new(now_ms);
        cycle.handoff_defer_until_ms = self.handoff_defer_until_ms;
        cycle.handoff_defer_binding_generation = self.handoff_defer_binding_generation;
        if self.handoff_defer_until_ms.is_some() {
            cycle.attempts_completed = self.attempts_completed;
        }
        cycle
    }

    /// How the retained owner continues after this cycle: the same mapping
    /// `wait_for_owner_resolution` turns into a wait.
    pub(crate) fn retained_owner_resolution(&self, now_ms: u64) -> Option<HlsPostRefreshOwnerResolution> {
        if !self.retain_post_refresh_owner {
            return None;
        }
        let resolution = if let Some(reason) = self.failed_closed_retry {
            match self.live_reserve_deadline {
                Some(deadline) if now_ms < deadline.latest_safe_terminal_commit_at_ms.saturating_sub(1) => {
                    HlsPostRefreshOwnerResolution::RetryAfter {
                        at_ms: now_ms
                            .saturating_add(HLS_AVAILABILITY_REEVALUATION_MAX_BACKOFF_MS)
                            .min(deadline.next_reevaluation_at_ms),
                        reason,
                    }
                }
                Some(_) => HlsPostRefreshOwnerResolution::WaitForEvidence { reason },
                None => HlsPostRefreshOwnerResolution::RetryAfter {
                    at_ms: now_ms.saturating_add(HLS_AVAILABILITY_REEVALUATION_MAX_BACKOFF_MS),
                    reason,
                },
            }
        } else if let Some(deadline) = self.live_reserve_deadline {
            HlsPostRefreshOwnerResolution::WaitUntil(deadline)
        } else {
            HlsPostRefreshOwnerResolution::RetryAt {
                at_ms: now_ms.saturating_add(HLS_AVAILABILITY_REEVALUATION_MAX_BACKOFF_MS),
            }
        };
        Some(resolution)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HlsAvailabilityCycleDecision {
    ContinueAttempts(HlsAvailabilityAttemptSchedule),
    RestartCycle,
    FinishCycle,
    Stop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HlsTerminalReevaluationDecision {
    Continue { terminal_evaluation_pending: bool },
    RestartCycle,
    Stop,
}

async fn handle_failed_closed_terminal_reevaluation(
    ctx: &HlsCtx,
    session: &HlsSessionHandle,
    owner_key: &HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
    cycle: &mut HlsAvailabilityReevaluationCycle,
    reason: HlsTerminalFailedClosedReason,
    now_ms: u64,
) -> HlsTerminalReevaluationDecision {
    let fallback = evaluate_owner_failure_fallback(ctx, session, &owner_key.proxy_session_id, now_ms).await;
    if fallback.is_complete() {
        return match finish_availability_reevaluation_cycle(
            ownership,
            owner_key,
            HlsAvailabilityReevaluationFinishReason::Evaluated,
        ) {
            HlsAvailabilityWorkerDecision::RestartCycle => HlsTerminalReevaluationDecision::RestartCycle,
            HlsAvailabilityWorkerDecision::Stop | HlsAvailabilityWorkerDecision::ContinueAttempts(_) => {
                HlsTerminalReevaluationDecision::Stop
            }
        };
    }
    log::error!(
        "HLS post-refresh terminal evaluation retained: proxy_session={} reason={} leases={} terminal_committed={} pending_owned={} recovered_live={} superseded={} unresolved={}",
        crate::safe_proxy_session_id(&owner_key.proxy_session_id),
        reason.as_label(),
        fallback.total,
        fallback.terminal_committed,
        fallback.pending_owned,
        fallback.recovered_live,
        fallback.superseded,
        fallback.unresolved.len()
    );
    cycle.live_reserve_deadline = fallback.earliest_deadline;
    cycle.failed_closed_retry = Some(reason);
    cycle.retain_post_refresh_owner = true;
    HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true }
}

fn defer_post_refresh_terminal_for_handoff(
    owner_key: &HlsAvailabilityReevaluationOwnerKey,
    cycle: &mut HlsAvailabilityReevaluationCycle,
    defer_until_ms: u64,
    now_ms: u64,
) -> HlsTerminalReevaluationDecision {
    log::debug!(
        "HLS post-refresh terminal deferred for member handoff: proxy_session={}",
        crate::safe_proxy_session_id(&owner_key.proxy_session_id)
    );
    let retry_at_ms =
        now_ms.saturating_add(availability_reevaluation_backoff_ms(cycle.attempts_completed)).min(defer_until_ms);
    cycle.live_reserve_deadline = Some(HlsLiveReserveDeadline {
        next_reevaluation_at_ms: retry_at_ms,
        latest_safe_terminal_commit_at_ms: defer_until_ms,
    });
    cycle.retain_post_refresh_owner = true;
    HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true }
}

/// Ends the cycle deferral of a finished handoff once an evaluation observes the reserve
/// restored above the failover target, so a later independent failure may ask for a switch
/// again. The first rendered segment alone can leave the reserve at the target; asking
/// again then would switch away from a filling member. An expired marker keeps the
/// deferral either way, so that evaluation commits the terminal instead. Returns whether
/// a controlling lease currently requires a switch.
async fn finish_handoff_episode_if_recovered(
    ctx: &HlsCtx,
    session: &HlsSessionHandle,
    owner_key: &HlsAvailabilityReevaluationOwnerKey,
    cycle: &mut HlsAvailabilityReevaluationCycle,
    policy_present: bool,
    marker_state: (Option<&crate::session::HlsHandoffFirstWindow>, bool),
    now_ms: u64,
) -> bool {
    let (marker, recovered) = marker_state;
    let defer_finished = cycle
        .handoff_defer_binding_generation
        .is_some_and(|generation| recovered || marker.is_none_or(|marker| marker.binding_generation != generation));
    let evidence = if policy_present && (defer_finished || cycle.handoff_defer_until_ms.is_none()) {
        member_failover_reserve_evidence(ctx, session, &owner_key.proxy_session_id, now_ms).await
    } else {
        None
    };
    if defer_finished && evidence.as_ref().is_some_and(|evidence| evidence.reserve_ms > evidence.target_ms) {
        cycle.handoff_defer_until_ms = None;
        cycle.handoff_defer_binding_generation = None;
    }
    evidence.as_ref().is_some_and(|evidence| evidence.required)
}

/// Ends a finished handoff deferral and, while the reserve still covers it, asks the
/// runtime for the member switch. Decided before the terminal decision so an exhausted
/// reserve cannot commit the terminal tail first. Returns whether a switch was requested.
fn request_reserve_pressure_switch(
    session: &HlsSessionHandle,
    cycle: &mut HlsAvailabilityReevaluationCycle,
    policy_runtime: Option<&Arc<dyn crate::origin_account_runtime::HlsOriginAccountRuntime>>,
    marker: Option<&crate::session::HlsHandoffFirstWindow>,
    controlling_required: bool,
    now_ms: u64,
) -> bool {
    if cycle.handoff_defer_until_ms.is_some() || !controlling_required {
        return false;
    }
    let Some(runtime) = policy_runtime else { return false };
    runtime.notify_member_unhealthy(session, HlsMemberUnhealthyReason::ReservePressure);
    cycle.handoff_defer_until_ms = Some(now_ms.saturating_add(HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    cycle.handoff_defer_binding_generation = marker.map(|marker| marker.binding_generation);
    true
}

/// Reads the handoff decision state in one lock scope.
async fn read_handoff_state(
    session: &HlsSessionHandle,
    now_ms: u64,
) -> (
    bool,
    Option<crate::session::HlsHandoffFirstWindow>,
    bool,
    bool,
    Option<Arc<dyn crate::origin_account_runtime::HlsOriginAccountRuntime>>,
) {
    let guard = session.read().await;
    let handoff_pending = guard.origin_account_runtime.as_ref().is_some_and(|runtime| runtime.member_handoff_pending());
    let marker = guard.handoff_first_window_marker();
    let filling = guard.handoff_first_window_filling(now_ms);
    let recovered = guard.handoff_first_window_recovered();
    let policy_runtime =
        guard.origin_account_runtime.as_ref().filter(|runtime| runtime.member_health_policy(&guard).is_some()).cloned();
    (handoff_pending, marker, filling, recovered, policy_runtime)
}

pub(crate) async fn evaluate_post_refresh_terminal_attempt(
    ctx: &HlsCtx,
    session: &HlsSessionHandle,
    owner_key: &HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
    mode: HlsAvailabilityReevaluationMode,
    cycle: &mut HlsAvailabilityReevaluationCycle,
    now_ms: u64,
) -> HlsTerminalReevaluationDecision {
    if matches!(mode, HlsAvailabilityReevaluationMode::RecoveryPressure) {
        return HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: false };
    }
    cycle.awaiting_evidence = false;
    let (handoff_pending, marker, filling, recovered, policy_runtime) = read_handoff_state(session, now_ms).await;
    if handoff_pending {
        let defer_until_ms = *cycle
            .handoff_defer_until_ms
            .get_or_insert_with(|| now_ms.saturating_add(HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
        if let Some(marker) = marker {
            cycle.handoff_defer_binding_generation = Some(marker.binding_generation);
        }
        if now_ms < defer_until_ms {
            return defer_post_refresh_terminal_for_handoff(owner_key, cycle, defer_until_ms, now_ms);
        }
    } else if filling {
        if let Some(marker) = marker {
            cycle.handoff_defer_until_ms = Some(marker.deadline_ms);
            cycle.handoff_defer_binding_generation = Some(marker.binding_generation);
            return defer_post_refresh_terminal_for_handoff(owner_key, cycle, marker.deadline_ms, now_ms);
        }
    } else {
        let controlling_required = finish_handoff_episode_if_recovered(
            ctx,
            session,
            owner_key,
            cycle,
            policy_runtime.is_some(),
            (marker.as_ref(), recovered),
            now_ms,
        )
        .await;
        if request_reserve_pressure_switch(
            session,
            cycle,
            policy_runtime.as_ref(),
            marker.as_ref(),
            controlling_required,
            now_ms,
        ) {
            if let Some(defer_until_ms) = cycle.handoff_defer_until_ms {
                return defer_post_refresh_terminal_for_handoff(owner_key, cycle, defer_until_ms, now_ms);
            }
        }
    }
    match evaluate_active_terminal_leases_for_reevaluation(ctx, session, &owner_key.proxy_session_id, now_ms).await {
        HlsPostRefreshTerminalEvaluation::AwaitingEvidence => {
            cycle.live_reserve_deadline = None;
            cycle.retain_post_refresh_owner = true;
            cycle.awaiting_evidence = true;
            HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true }
        }
        HlsPostRefreshTerminalEvaluation::ReevaluateNow => {
            cycle.live_reserve_deadline = None;
            cycle.retain_post_refresh_owner = true;
            HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true }
        }
        HlsPostRefreshTerminalEvaluation::LiveReserveRemains(deadline) => {
            cycle.live_reserve_deadline = Some(deadline);
            cycle.retain_post_refresh_owner = true;
            HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true }
        }
        HlsPostRefreshTerminalEvaluation::FailedClosed(reason) => {
            handle_failed_closed_terminal_reevaluation(ctx, session, owner_key, ownership, cycle, reason, now_ms).await
        }
        HlsPostRefreshTerminalEvaluation::NoLiveLease
        | HlsPostRefreshTerminalEvaluation::RecoveredLive
        | HlsPostRefreshTerminalEvaluation::PendingOwnerRegistered => {
            match finish_availability_reevaluation_cycle(
                ownership,
                owner_key,
                HlsAvailabilityReevaluationFinishReason::Evaluated,
            ) {
                HlsAvailabilityWorkerDecision::RestartCycle => HlsTerminalReevaluationDecision::RestartCycle,
                HlsAvailabilityWorkerDecision::Stop | HlsAvailabilityWorkerDecision::ContinueAttempts(_) => {
                    HlsTerminalReevaluationDecision::Stop
                }
            }
        }
        HlsPostRefreshTerminalEvaluation::TerminalCommitted => {
            log::debug!(
                "HLS post-refresh terminal evaluation completed: proxy_session={} outcome=terminal_committed",
                crate::safe_proxy_session_id(&owner_key.proxy_session_id)
            );
            match finish_availability_reevaluation_cycle(
                ownership,
                owner_key,
                HlsAvailabilityReevaluationFinishReason::Evaluated,
            ) {
                HlsAvailabilityWorkerDecision::RestartCycle => HlsTerminalReevaluationDecision::RestartCycle,
                HlsAvailabilityWorkerDecision::Stop | HlsAvailabilityWorkerDecision::ContinueAttempts(_) => {
                    HlsTerminalReevaluationDecision::Stop
                }
            }
        }
    }
}

async fn evaluate_availability_refresh_attempt(
    ctx: &HlsCtx,
    session: &mut HlsSessionHandle,
    owner_key: &mut HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
    refresh_request: &mut OriginRefreshRequest,
    terminal_evaluation_pending: bool,
) -> HlsAvailabilityCycleDecision {
    let decision = match hls_manifest_acceptance_directive_for_reevaluation(ctx, session, owner_key).await {
        HlsAvailabilityReevaluationAttempt::Evaluated(directive) => {
            handle_evaluated_availability_directive(
                ctx,
                session,
                owner_key,
                ownership,
                refresh_request,
                *directive,
                terminal_evaluation_pending,
            )
            .await
        }
        HlsAvailabilityReevaluationAttempt::Superseded => {
            handoff_availability_reevaluation_worker(ctx, session, owner_key, ownership, refresh_request).await
        }
        HlsAvailabilityReevaluationAttempt::StateContention => {
            HlsAvailabilityWorkerDecision::ContinueAttempts(HlsAvailabilityAttemptSchedule::Backoff)
        }
    };
    match decision {
        HlsAvailabilityWorkerDecision::ContinueAttempts(schedule) => {
            HlsAvailabilityCycleDecision::ContinueAttempts(schedule)
        }
        HlsAvailabilityWorkerDecision::RestartCycle => HlsAvailabilityCycleDecision::RestartCycle,
        HlsAvailabilityWorkerDecision::Stop => HlsAvailabilityCycleDecision::Stop,
    }
}

pub(super) async fn run_hls_availability_reevaluation_attempt(
    ctx: &HlsCtx,
    session: &mut HlsSessionHandle,
    owner_key: &mut HlsAvailabilityReevaluationOwnerKey,
    ownership: &HlsAvailabilityReevaluationOwnership,
    refresh_request: &mut Option<OriginRefreshRequest>,
    cycle: &mut HlsAvailabilityReevaluationCycle,
) -> HlsAvailabilityCycleDecision {
    if !ownership.is_current(owner_key) {
        ownership.discard_superseded(owner_key);
        return HlsAvailabilityCycleDecision::Stop;
    }
    let Some(mode) = ownership.current_mode(owner_key) else {
        ownership.discard_superseded(owner_key);
        return HlsAvailabilityCycleDecision::Stop;
    };
    let attempt_now_ms = ctx.hls_proxy.now_ms();
    let effective_deadline_ms = cycle.effective_deadline_ms();
    if attempt_now_ms > effective_deadline_ms {
        warn!("HLS availability reevaluation cycle stopped: reason=deadline_elapsed");
        return HlsAvailabilityCycleDecision::FinishCycle;
    }
    let terminal_evaluation_pending =
        match evaluate_post_refresh_terminal_attempt(ctx, session, owner_key, ownership, mode, cycle, attempt_now_ms)
            .await
        {
            HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending } => terminal_evaluation_pending,
            HlsTerminalReevaluationDecision::RestartCycle => return HlsAvailabilityCycleDecision::RestartCycle,
            HlsTerminalReevaluationDecision::Stop => return HlsAvailabilityCycleDecision::Stop,
        };
    let schedule = if let Some(refresh_request) = refresh_request.as_mut() {
        match evaluate_availability_refresh_attempt(
            ctx,
            session,
            owner_key,
            ownership,
            refresh_request,
            terminal_evaluation_pending,
        )
        .await
        {
            HlsAvailabilityCycleDecision::ContinueAttempts(schedule) => schedule,
            decision => return decision,
        }
    } else if cycle.awaiting_evidence {
        // No playback position or READY evidence supplies a future deadline.
        // Keep this reserve-only owner parked until that evidence changes.
        HlsAvailabilityAttemptSchedule::EvidenceOrDeadline
    } else {
        // Inside a member-handoff deferral every attempt is a completed deferral even without a
        // refresh request; counting it lets the retained cycle restart with a larger backoff.
        if cycle.handoff_defer_until_ms.is_some_and(|defer_until_ms| attempt_now_ms < defer_until_ms) {
            cycle.attempts_completed = cycle.attempts_completed.saturating_add(1);
        }
        return HlsAvailabilityCycleDecision::FinishCycle;
    };
    let retry_from_ms = ctx.hls_proxy.now_ms();
    if schedule != HlsAvailabilityAttemptSchedule::Backoff {
        let work_at = match schedule {
            HlsAvailabilityAttemptSchedule::DebouncedUntil { retry_at_ms } => Some(retry_at_ms),
            _ => None,
        };
        let wake_at = cycle
            .live_reserve_deadline
            .map(|deadline| deadline.next_reevaluation_at_ms)
            .map_or(work_at, |deadline| Some(work_at.map_or(deadline, |work| work.min(deadline))));
        // The wait itself parks outside the bounded task permit when the instant is a long one, so
        // a session sleeping until its reserve-derived wake instant holds no coordinator capacity.
        if ownership.wait_for_wake(wake_at, retry_from_ms).await == HlsAvailabilityOwnerWait::Cancelled {
            ownership.discard_superseded(owner_key);
            return HlsAvailabilityCycleDecision::Stop;
        }
        if cycle.handoff_defer_until_ms.is_some() {
            cycle.attempts_completed = cycle.attempts_completed.saturating_add(1);
        } else {
            cycle.attempts_completed = 0;
            cycle.deadline_ms = ctx.hls_proxy.now_ms().saturating_add(HLS_AVAILABILITY_REEVALUATION_DEADLINE_MS);
        }
        return HlsAvailabilityCycleDecision::RestartCycle;
    }
    cycle.attempts_completed = cycle.attempts_completed.saturating_add(1);
    if cycle.attempts_completed >= HLS_AVAILABILITY_REEVALUATION_MAX_ATTEMPTS {
        warn!("HLS availability reevaluation cycle stopped: reason=attempts_exhausted");
        return HlsAvailabilityCycleDecision::FinishCycle;
    }
    let Some(mut retry_at_ms) = schedule.wake_at_ms(retry_from_ms, cycle.attempts_completed, effective_deadline_ms)
    else {
        warn!("HLS availability reevaluation cycle stopped: reason=deadline_elapsed");
        return HlsAvailabilityCycleDecision::FinishCycle;
    };
    if let Some(deadline) = cycle.live_reserve_deadline {
        retry_at_ms = retry_at_ms.min(deadline.next_reevaluation_at_ms);
    }
    match ownership.wait_for_wake(Some(retry_at_ms), retry_from_ms).await {
        HlsAvailabilityOwnerWait::Cancelled => {
            ownership.discard_superseded(owner_key);
            HlsAvailabilityCycleDecision::Stop
        }
        HlsAvailabilityOwnerWait::Woken => HlsAvailabilityCycleDecision::RestartCycle,
        HlsAvailabilityOwnerWait::DeadlineReached if retry_at_ms >= effective_deadline_ms => {
            HlsAvailabilityCycleDecision::FinishCycle
        }
        HlsAvailabilityOwnerWait::DeadlineReached => HlsAvailabilityCycleDecision::ContinueAttempts(schedule),
    }
}

/// Whether the next cycle still waits for the member handoff of the previous one. The same
/// evidence keeps it, so a finished handoff still commits the terminal it deferred. New evidence
/// keeps it only while the handoff runs on the same session; after that, a terminal evaluation may
/// request a handoff for the current member.
pub(super) async fn continues_member_handoff(
    session: &HlsSessionHandle,
    prior_owner_key: &HlsAvailabilityReevaluationOwnerKey,
    owner_key: &HlsAvailabilityReevaluationOwnerKey,
    now_ms: u64,
) -> bool {
    if prior_owner_key == owner_key {
        return true;
    }
    if prior_owner_key.session_incarnation != owner_key.session_incarnation {
        return false;
    }
    let guard = session.read().await;
    guard.origin_account_runtime.as_ref().is_some_and(|runtime| runtime.member_handoff_pending())
        || guard.handoff_first_window_filling(now_ms)
}

async fn run_hls_availability_reevaluation(
    ctx: HlsCtx,
    mut session: HlsSessionHandle,
    mut owner_key: HlsAvailabilityReevaluationOwnerKey,
    ownership: HlsAvailabilityReevaluationOwnership,
    mut refresh_request: Option<OriginRefreshRequest>,
) {
    let mut prior_cycle: Option<HlsAvailabilityReevaluationCycle> = None;
    let mut cycle_owner_key = owner_key.clone();
    'cycles: loop {
        let now_ms = ctx.hls_proxy.now_ms();
        let mut cycle = match prior_cycle.as_ref() {
            Some(prior) => {
                let same_handoff = continues_member_handoff(&session, &cycle_owner_key, &owner_key, now_ms).await;
                prior.successor(now_ms, same_handoff)
            }
            None => HlsAvailabilityReevaluationCycle::new(now_ms),
        };
        cycle_owner_key.clone_from(&owner_key);
        loop {
            match run_hls_availability_reevaluation_attempt(
                &ctx,
                &mut session,
                &mut owner_key,
                &ownership,
                &mut refresh_request,
                &mut cycle,
            )
            .await
            {
                HlsAvailabilityCycleDecision::ContinueAttempts(_) => {}
                HlsAvailabilityCycleDecision::RestartCycle => {
                    prior_cycle = Some(cycle);
                    continue 'cycles;
                }
                HlsAvailabilityCycleDecision::FinishCycle => break,
                HlsAvailabilityCycleDecision::Stop => return,
            }
        }
        let retained = cycle.retained_owner_resolution(ctx.hls_proxy.now_ms());
        prior_cycle = Some(cycle);
        if let Some(resolution) = retained {
            match wait_for_owner_resolution(&ownership, resolution, ctx.hls_proxy.now_ms()).await {
                HlsAvailabilityOwnerWait::Cancelled => {
                    ownership.discard_superseded(&owner_key);
                    return;
                }
                HlsAvailabilityOwnerWait::Woken | HlsAvailabilityOwnerWait::DeadlineReached => {}
            }
            continue;
        }
        match ownership.finish_cycle(&owner_key, HlsAvailabilityReevaluationFinishReason::CycleBudgetExhausted) {
            HlsAvailabilityReevaluationFinishDecision::StartSuccessor => {}
            HlsAvailabilityReevaluationFinishDecision::Complete
            | HlsAvailabilityReevaluationFinishDecision::Superseded => return,
        }
    }
}

pub async fn register_post_refresh_availability_reevaluation(
    ctx: HlsCtx,
    session: HlsSessionHandle,
    refresh_request: OriginRefreshRequest,
    action: HlsPostRefreshAvailabilityAction,
) -> HlsAvailabilityReevaluationRegistration {
    let HlsPostRefreshAvailabilityAction::Reevaluate { origin_progress_generation, media_readiness_generation, .. } =
        action
    else {
        return HlsAvailabilityReevaluationRegistration::Superseded;
    };
    let proxy_session_id = session.read().await.proxy_session_id.clone();
    let Some(owner_key) = ctx.hls_proxy.availability_reevaluation_owner_key(&session, &proxy_session_id).await else {
        return HlsAvailabilityReevaluationRegistration::Superseded;
    };
    let path_degraded = session.read().await.origin_control.path_condition.is_degraded();
    // READY materialization may advance after the failure snapshot without
    // superseding the degraded origin evidence. The retained owner binds to
    // the newer readiness generation and recomputes every lease reserve.
    if owner_key.origin_progress_generation != origin_progress_generation
        || owner_key.media_readiness_generation < media_readiness_generation
        || !path_degraded
    {
        return HlsAvailabilityReevaluationRegistration::Superseded;
    }
    let Some(reason) = action.reason() else {
        return HlsAvailabilityReevaluationRegistration::Superseded;
    };
    register_hls_availability_reevaluation_with_mode(
        ctx,
        session,
        owner_key,
        refresh_request,
        HlsAvailabilityReevaluationMode::PostRefresh(reason),
    )
}

pub fn register_hls_availability_reevaluation(
    ctx: HlsCtx,
    session: HlsSessionHandle,
    owner_key: HlsAvailabilityReevaluationOwnerKey,
    refresh_request: OriginRefreshRequest,
) -> HlsAvailabilityReevaluationRegistration {
    register_hls_availability_reevaluation_with_mode(
        ctx,
        session,
        owner_key,
        refresh_request,
        HlsAvailabilityReevaluationMode::RecoveryPressure,
    )
}

pub(super) fn register_hls_availability_reevaluation_with_mode(
    ctx: HlsCtx,
    session: HlsSessionHandle,
    owner_key: HlsAvailabilityReevaluationOwnerKey,
    refresh_request: OriginRefreshRequest,
    mode: HlsAvailabilityReevaluationMode,
) -> HlsAvailabilityReevaluationRegistration {
    let coordinator = ctx.hls_proxy.availability_reevaluations();
    let registration_key = owner_key.clone();
    coordinator.register(registration_key, mode, move |ownership| {
        run_hls_availability_reevaluation(ctx, session, owner_key, ownership, Some(refresh_request))
    })
}

pub(super) fn register_terminal_reserve_reevaluation(
    ctx: HlsCtx,
    session: HlsSessionHandle,
) -> futures::future::BoxFuture<'static, HlsAvailabilityReevaluationRegistration> {
    Box::pin(async move {
        let proxy_session_id = session.read().await.proxy_session_id.clone();
        let Some(owner_key) = ctx.hls_proxy.availability_reevaluation_owner_key(&session, &proxy_session_id).await
        else {
            return HlsAvailabilityReevaluationRegistration::Superseded;
        };
        ctx.hls_proxy.availability_reevaluations().register(
            owner_key.clone(),
            HlsAvailabilityReevaluationMode::TerminalReserve,
            move |ownership| run_hls_availability_reevaluation(ctx, session, owner_key, ownership, None),
        )
    })
}
