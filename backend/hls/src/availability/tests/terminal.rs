use super::*;

#[tokio::test]
async fn disabled_custom_responses_do_not_seed_terminal_media_preparation() {
    let hls_ctx = crate::HlsCtx::for_test(Config { custom_stream_response_enabled: false, ..Config::default() });
    let ctx = &hls_ctx;
    ctx.app_config.custom_stream_response.store(Some(runtime_custom_responses()));

    assert_eq!(terminal_media_timing_seed(ctx, 10_000), (None, HlsTerminalMediaPreparationState::Failed { key: None }));
}

#[test]
fn hls_terminal_commit_outcomes_never_turn_failures_into_live_serving() {
    for (outcome, reason) in [
        (HlsTerminalCommitOutcome::BundleNotReady, HlsTerminalFailedClosedReason::BundleNotReadyWithoutOwner),
        (HlsTerminalCommitOutcome::BundleIncompatible, HlsTerminalFailedClosedReason::BundleIncompatible),
        (HlsTerminalCommitOutcome::SafeCommitDeadlineElapsed, HlsTerminalFailedClosedReason::SafeCommitDeadlineElapsed),
        (HlsTerminalCommitOutcome::RetryCapacityExceeded, HlsTerminalFailedClosedReason::RetryCapacityExceeded),
        (HlsTerminalCommitOutcome::RetryAttemptsExhausted, HlsTerminalFailedClosedReason::RetryAttemptsExhausted),
        (HlsTerminalCommitOutcome::RetryWorkerUnavailable, HlsTerminalFailedClosedReason::RuntimeUnavailable),
    ] {
        assert_eq!(
            terminal_resolution_for_commit_outcome(outcome, 1_000),
            HlsTerminalResolution::FailedClosed { reason }
        );
    }
    assert_eq!(
        terminal_resolution_for_commit_outcome(HlsTerminalCommitOutcome::LockBusy { retry_before_ms: 1_025 }, 1_000,),
        HlsTerminalResolution::Pending { retry_after_ms: 25 }
    );
}

#[test]
fn autonomous_terminal_live_allowed_means_no_cutover_is_required() {
    assert_eq!(
        classify_autonomous_terminal_resolution(HlsTerminalResolution::LiveAllowed),
        HlsAutonomousTerminalObservation::NoCutoverRequired,
    );
}

#[test]
fn live_reserve_wake_is_the_earlier_of_the_member_failover_window_and_exhaustion() {
    let now_ms = 1_000;
    let mut reserve = terminal_pending_commit_reserve();
    reserve.guaranteed_reserve_ms = reserve.guaranteed_reserve_ms.saturating_add(5_000);
    reserve.guaranteed_media_horizon_ms = reserve.guaranteed_reserve_ms;
    let cutover_timing =
        HlsLeaseCutoverTiming::from_reserve(now_ms, reserve.guaranteed_reserve_ms, reserve.transition_margin, None);

    // The member switch is requested when the reserve reaches the startup window, two seconds of
    // ready media before the lease is exhausted.
    let member_failover_target_ms = reserve.guaranteed_reserve_ms.saturating_sub(2_000);
    let deadline = live_reserve_deadline(now_ms, reserve, cutover_timing, Some(member_failover_target_ms))
        .expect("future acquisition wake");
    assert_eq!(deadline.next_reevaluation_at_ms, now_ms.saturating_add(2_000));
    assert_eq!(deadline.latest_safe_terminal_commit_at_ms, now_ms.saturating_add(5_000));

    // A reserve at or below the target has already crossed the member trigger. The evaluation
    // requests the switch itself, so the owner waits for exhaustion instead of polling the due
    // trigger: never a wake instant of its own for a trigger that cannot ripen again.
    let deadline = live_reserve_deadline(now_ms, reserve, cutover_timing, Some(reserve.guaranteed_reserve_ms))
        .expect("future acquisition wake");
    assert_eq!(deadline.next_reevaluation_at_ms, now_ms.saturating_add(5_000));
    assert_eq!(deadline.next_reevaluation_at_ms, deadline.latest_safe_terminal_commit_at_ms);

    // A session without a member watch keeps the exhaustion wake at every reserve: its member
    // trigger has no consumer, so it must not shorten the deadline at all.
    let deadline = live_reserve_deadline(now_ms, reserve, cutover_timing, None).expect("future acquisition wake");
    assert_eq!(deadline.next_reevaluation_at_ms, now_ms.saturating_add(5_000));
}

#[tokio::test]
async fn hls_terminal_commit_pending_owner_store_ready_completion_commits_terminal_tail() {
    let fixture = terminal_pending_commit_fixture("pending-owner-ready-store").await;
    let bundle = fixture.ready_bundle();
    let (ticket, publisher) = prepared_terminal_bundle_completion_channel_for_test(fixture.bundle_key);
    let completed = fixture.register_owner(ticket);

    publisher.publish(HlsPreparedTerminalBundleCompletion::Ready { bundle });
    completed.await.expect("productive pending owner completes");

    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(matches!(
        lease.playback_mode,
        HlsLeasePlaybackMode::TerminalTail(ref plan)
            if plan.generation.0 == fixture.preparation.decision_generation
    ));
    assert_eq!(fixture.ctx.hls_proxy.terminal_pending().owner_count(), 0);
}

#[tokio::test]
async fn missing_terminal_base_timestamp_profile_commits_terminal_unavailable() {
    let base_bytes = terminal_base_without_timestamps();
    let fixture = terminal_pending_commit_fixture_with_base("pending-owner-missing-timestamp", &base_bytes).await;
    let bundle = fixture.ready_bundle();
    let (ticket, publisher) = prepared_terminal_bundle_completion_channel_for_test(fixture.bundle_key);
    let completed = fixture.register_owner(ticket);

    publisher.publish(HlsPreparedTerminalBundleCompletion::Ready { bundle });
    completed.await.expect("terminal owner completes fail-closed decision");

    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal unavailable lease remains stored");
    assert!(matches!(
        lease.playback_mode,
        HlsLeasePlaybackMode::TerminalUnavailable { reason: HlsTerminalTailCompatibility::MissingTimestampAnchor, .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn hls_terminal_commit_pending_owner_store_fallback_commits_terminal_unavailable() {
    let fixture = terminal_pending_commit_fixture("pending-owner-fallback-store").await;
    let (ticket, _publisher) = prepared_terminal_bundle_completion_channel_for_test(fixture.bundle_key);
    let completed = fixture.register_owner(ticket);

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(HlsTerminalCommitAcquisitionBudgetMs::from_retry_policy().as_millis()))
        .await;
    completed.await.expect("productive fallback owner completes");

    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(matches!(
        lease.playback_mode,
        HlsLeasePlaybackMode::TerminalUnavailable {
            decision_generation,
            reason: HlsTerminalTailCompatibility::TerminalMediaNotReady,
        } if decision_generation == fixture.preparation.decision_generation
    ));
    assert_eq!(fixture.ctx.hls_proxy.terminal_pending().owner_count(), 0);
}

#[tokio::test]
async fn hls_terminal_commit_pending_owner_store_progress_supersession_keeps_lease_live() {
    let fixture = terminal_pending_commit_fixture("pending-owner-progress-store").await;
    let bundle = fixture.ready_bundle();
    let (ticket, publisher) = prepared_terminal_bundle_completion_channel_for_test(fixture.bundle_key);
    let completed = fixture.register_owner(ticket);
    tokio::task::yield_now().await;

    {
        let mut session = fixture.session.write().await;
        session.origin_control.progress_generation = session.origin_control.progress_generation.saturating_add(1);
        session.origin_control.last_media_progress_at_ms = Some(fixture.now_ms.saturating_add(1));
    }
    fixture.ctx.hls_proxy.cancel_superseded_terminal_work_for_session(&fixture.proxy_session_id);
    publisher.publish(HlsPreparedTerminalBundleCompletion::Ready { bundle });
    completed.await.expect("cancelled pending owner completes");

    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("superseded lease remains stored");
    assert_eq!(lease.playback_mode, HlsLeasePlaybackMode::Live);
    assert!(!fixture.session.read().await.has_terminal_tail_protections());
    assert_eq!(fixture.ctx.hls_proxy.terminal_pending().owner_count(), 0);
}

#[tokio::test]
async fn terminal_pending_runtime_failure_commits_terminal_unavailable() {
    assert_terminal_pending_registration_failure_commits_unavailable(
        HlsTerminalPendingRegistration::RuntimeUnavailable,
        "pending-runtime-failure",
    )
    .await;
}

#[tokio::test]
async fn active_hls_preemption_commits_low_priority_preempted_tail_without_redirect() {
    let fixture = post_refresh_terminal_fixture("runtime-preemption", true).await;

    let (_, plan) =
        commit_runtime_custom_reason(&fixture, HlsRuntimeCustomTailReason::LowPriorityPreempted, true).await;
    let manifest = terminal_tail_manifest_body(&plan, &fixture.proxy_session_id, &fixture.lease_id)
        .expect("preemption plan route binding");

    assert_eq!(plan.reason, HlsRuntimeCustomTailReason::LowPriorityPreempted);
    assert!(manifest.ends_with("#EXT-X-ENDLIST\n"));
    assert!(!manifest.contains("/cvs/hls/"));
    assert!(matches!(
        fixture
            .ctx
            .hls_proxy
            .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
            .await
            .expect("committed preemption lease")
            .playback_mode,
        HlsLeasePlaybackMode::TerminalTail(_)
    ));
}

#[tokio::test]
async fn unsafe_live_transport_evidence_commits_unavailable_without_terminal_bytes() {
    let fixture = post_refresh_terminal_fixture("runtime-unsafe-live-splice", true).await;
    prepare_runtime_custom_bundle(&fixture, HlsRuntimeCustomTailReason::LowPriorityPreempted).await;
    let cache_key = fixture.session.read().await.segments.get(&0).expect("terminal-base segment").cache_key.clone();
    let metadata = fixture
        .ctx
        .hls_proxy
        .segment_cache()
        .metadata(&cache_key)
        .await
        .expect("cache metadata lookup")
        .expect("terminal-base metadata");
    tokio::fs::write(&metadata.path, with_internal_payload_continuity_jump(TERMINAL_ASSET_BYTES))
        .await
        .expect("replace test fixture with same-size unsafe bytes");

    let outcome = commit_hls_runtime_custom_tail(
        fixture.ctx.clone(),
        HlsRuntimeCustomTailRequest {
            session: Arc::clone(&fixture.session),
            proxy_session_id: fixture.proxy_session_id.clone(),
            lease_id: fixture.lease_id.clone(),
            reason: HlsRuntimeCustomTailReason::LowPriorityPreempted,
            now_ms: fixture.now_ms,
        },
    )
    .await;
    wait_for_terminal_pending_owners(&fixture, 0).await;
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("unsafe splice lease remains stored");

    assert_eq!(outcome, HlsRuntimeCustomTailOutcome::PendingOwnerRegistered);
    assert!(matches!(
        lease.playback_mode,
        HlsLeasePlaybackMode::TerminalUnavailable {
            reason: HlsTerminalTailCompatibility::SpliceTransportFailure(
                super::super::super::HlsTsSpliceIncompatibility::ContinuityFailure { .. }
            ),
            ..
        }
    ));
    assert!(fixture.session.read().await.terminal_tail_protection(&fixture.lease_id).is_none());
}

#[tokio::test]
async fn preemption_tail_uses_low_priority_asset_not_channel_unavailable_asset() {
    let fixture = post_refresh_terminal_fixture("runtime-preemption-asset", true).await;
    let low_priority =
        snapshot_hls_runtime_custom_tail_asset(&fixture.ctx, HlsRuntimeCustomTailReason::LowPriorityPreempted)
            .expect("low-priority asset");
    let channel = snapshot_hls_runtime_custom_tail_asset(&fixture.ctx, HlsRuntimeCustomTailReason::ChannelUnavailable)
        .expect("channel-unavailable asset");

    let (_, plan) =
        commit_runtime_custom_reason(&fixture, HlsRuntimeCustomTailReason::LowPriorityPreempted, true).await;

    assert_eq!(plan.asset_identity, HlsRuntimeCustomTailAssetIdentity::from_asset(&low_priority));
    assert_ne!(plan.asset_identity.media, HlsRuntimeCustomTailAssetIdentity::from_asset(&channel).media);
}

#[tokio::test]
async fn preemption_tail_preserves_live_to_custom_pts_dts_pcr_and_cc() {
    let fixture = post_refresh_terminal_fixture("runtime-preemption-splice", true).await;
    let low_priority = configured_runtime_custom_buffer(&fixture, HlsRuntimeCustomTailReason::LowPriorityPreempted);
    let live = TransportStreamBuffer::new(TERMINAL_ASSET_BYTES.to_vec());
    let expected_anchor = HlsTsSpliceAnchor::between(
        live.finite_hls_timestamp_profile().expect("live timestamp profile"),
        low_priority.finite_hls_timestamp_profile().expect("custom timestamp profile"),
    )
    .expect("compatible live-to-custom splice");

    let (_, plan) =
        commit_runtime_custom_reason(&fixture, HlsRuntimeCustomTailReason::LowPriorityPreempted, true).await;
    let first = segment_bytes(&plan, 0);
    let second = segment_bytes(&plan, 1);
    let first_profile = TransportStreamBuffer::new(first.to_vec())
        .finite_hls_timestamp_profile()
        .expect("first anchored custom profile");
    let second_profile = TransportStreamBuffer::new(second.to_vec())
        .finite_hls_timestamp_profile()
        .expect("second anchored custom profile");
    assert_eq!(first_profile.first_clock_90khz, expected_anchor.terminal_first_clock);
    assert!(first_profile.observed_pts_or_dts && first_profile.observed_pcr);
    assert!(second_profile.observed_pts_or_dts && second_profile.observed_pcr);
    assert_eq!(
        second_profile.first_clock_90khz.wrapping_add(1_u64 << 33).wrapping_sub(first_profile.first_clock_90khz)
            % (1_u64 << 33),
        902_400
    );
    let first_cc = payload_continuity_bounds(&first);
    let second_cc = payload_continuity_bounds(&second);
    assert!(!first_cc.is_empty());
    assert!(first_cc.iter().all(|(pid, (_, _, discontinuity))| *pid == 0x1fff || *discontinuity), "{first_cc:?}");
    for (pid, (_, last, _)) in first_cc {
        let (next, _, _) = second_cc.get(&pid).expect("PID continues into second custom segment");
        assert_eq!(*next, last.wrapping_add(1) & 0x0f, "PID {pid} continuity");
    }
}

#[tokio::test]
async fn preemption_tail_is_committed_at_safe_segment_boundary_without_waiting_for_reserve_cutover() {
    let fixture = post_refresh_terminal_fixture_with_progress("runtime-preemption-immediate", true, false).await;
    let lease_before = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("live lease before immediate cutover");
    assert_eq!(lease_before.playback_mode, HlsLeasePlaybackMode::Live);

    let (outcome, plan) =
        commit_runtime_custom_reason(&fixture, HlsRuntimeCustomTailReason::LowPriorityPreempted, true).await;

    assert!(matches!(
        outcome,
        HlsRuntimeCustomTailOutcome::Committed | HlsRuntimeCustomTailOutcome::PendingOwnerRegistered
    ));
    assert_eq!(plan.base_manifest.last_proxy_seq, lease_before.last_manifest_snapshot.unwrap().last_proxy_seq);
}

#[tokio::test]
async fn active_provider_exhaustion_commits_provider_exhausted_tail_after_grace() {
    assert_active_policy_reason_commits(
        "runtime-provider-exhausted",
        HlsRuntimeCustomTailReason::ProviderConnectionsExhausted,
    )
    .await;
}

#[tokio::test]
async fn active_user_exhaustion_commits_user_exhausted_tail() {
    assert_active_policy_reason_commits("runtime-user-exhausted", HlsRuntimeCustomTailReason::UserConnectionsExhausted)
        .await;
}

#[tokio::test]
async fn active_user_account_expiry_commits_account_expired_tail() {
    assert_active_policy_reason_commits("runtime-account-expired", HlsRuntimeCustomTailReason::UserAccountExpired)
        .await;
}

#[tokio::test]
async fn replay_conflict_commits_prepared_terminal_tail_before_safe_deadline() {
    let fixture = post_refresh_terminal_fixture("post-refresh-terminal", true).await;
    let safe_deadline =
        HlsLeaseCutoverTiming::from_reserve(fixture.now_ms, 12_900, HlsTransitionMarginMs::from_millis(12_000), None)
            .latest_safe_terminal_commit_at
            .as_millis_since_epoch();

    let evaluation = evaluate_active_terminal_leases_for_reevaluation(
        &fixture.ctx,
        &fixture.session,
        &fixture.proxy_session_id,
        fixture.now_ms,
    )
    .await;

    assert_eq!(evaluation, HlsPostRefreshTerminalEvaluation::TerminalCommitted);
    assert!(fixture.now_ms < safe_deadline);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal lease remains available");
    assert!(
        matches!(lease.playback_mode, HlsLeasePlaybackMode::TerminalTail(_)),
        "prepared compatible asset must commit a terminal tail: {:?}",
        lease.playback_mode
    );
    assert_eq!(
        commit_terminal_tail_if_lease_reserve_requires_cutover(
            &fixture.ctx,
            &fixture.session,
            &fixture.proxy_session_id,
            &lease,
            safe_deadline.saturating_add(1),
        )
        .await,
        HlsTerminalResolution::Committed,
        "a later client observation sees the immutable terminal decision"
    );
}

#[tokio::test]
async fn incompatible_terminal_asset_commits_terminal_unavailable_without_client_request() {
    let fixture = post_refresh_terminal_fixture("post-refresh-unavailable", false).await;

    let evaluation = evaluate_active_terminal_leases_for_reevaluation(
        &fixture.ctx,
        &fixture.session,
        &fixture.proxy_session_id,
        fixture.now_ms,
    )
    .await;

    assert_eq!(evaluation, HlsPostRefreshTerminalEvaluation::TerminalCommitted);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal-unavailable lease remains available");
    assert!(matches!(
        lease.playback_mode,
        HlsLeasePlaybackMode::TerminalUnavailable { reason: HlsTerminalTailCompatibility::MissingAsset, .. }
    ));
    assert_eq!(
        commit_terminal_tail_if_lease_reserve_requires_cutover(
            &fixture.ctx,
            &fixture.session,
            &fixture.proxy_session_id,
            &lease,
            fixture.now_ms.saturating_add(60_000),
        )
        .await,
        HlsTerminalResolution::Committed,
        "a later client observation cannot reopen safe-deadline failure"
    );
}

#[tokio::test]
async fn post_refresh_terminal_deferred_while_member_handoff_pending() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-handoff", true).await;
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(Some(
        crate::member_health::test_support::RecordingMemberRuntime::default_policy(),
    ));
    runtime.set_member_handoff_pending(true);
    fixture.session.write().await.origin_account_runtime = Some(runtime.clone());

    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    // 1. Initial deferral sets the 15 s defer bound
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        fixture.now_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert!(cycle.retain_post_refresh_owner);
    assert_eq!(cycle.handoff_defer_until_ms, Some(fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));

    // 2. Deferral still active after 2_000 ms past cycle start while pending (e.g. at +2_500 ms)
    let past_cycle_deadline_ms = fixture.now_ms + 2_500;
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        past_cycle_deadline_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, past_cycle_deadline_ms)
        .await
        .expect("live lease remains stored");
    assert!(
        matches!(lease.playback_mode, HlsLeasePlaybackMode::Live),
        "terminal tail must not be committed past 2_000 ms while handoff is pending: {:?}",
        lease.playback_mode
    );

    // 3. Commits right after pending turns false
    runtime.set_member_handoff_pending(false);
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        past_cycle_deadline_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    assert_eq!(cycle.handoff_defer_until_ms, None);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, past_cycle_deadline_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(
        matches!(lease.playback_mode, HlsLeasePlaybackMode::TerminalTail(_)),
        "terminal tail must be committed once handoff is no longer pending: {:?}",
        lease.playback_mode
    );
}

#[tokio::test]
async fn post_refresh_terminal_committed_at_defer_bound_despite_pending_handoff() {
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(Some(
        crate::member_health::test_support::RecordingMemberRuntime::default_policy(),
    ));
    runtime.set_member_handoff_pending(true);

    let fixture = post_refresh_terminal_fixture("post-refresh-defer-15s-bound", true).await;
    fixture.session.write().await.origin_account_runtime = Some(runtime.clone());
    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    // Initial deferral sets the 15 s bound
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        fixture.now_ms,
    )
    .await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });

    let defer_bound_ms = cycle.handoff_defer_until_ms.expect("defer bound set");
    assert_eq!(defer_bound_ms, fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS);

    // Terminal commits once the 15 s defer bound is reached even while pending
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        defer_bound_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, defer_bound_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(
        matches!(lease.playback_mode, HlsLeasePlaybackMode::TerminalTail(_)),
        "terminal tail must be committed when 15 s defer bound is reached: {:?}",
        lease.playback_mode
    );
}

/// Builds the real state after a member switch: the session hands off through
/// `handoff_origin_member`, the new member manifest commits through the refresh
/// commit, and the caller then marks the new segments fetching. Returns the
/// first proxy sequence of the new member.
async fn handoff_and_commit_new_member(fixture: &PostRefreshTerminalFixture) -> u64 {
    let mut request = post_refresh_owner_request(fixture);
    let first_new_proxy_seq = {
        let mut session = fixture.session.write().await;
        let source = crate::HlsOriginSource::new(
            2,
            Arc::from("input-b"),
            "input-b-stream",
            crate::origin::HlsOriginSourceKind::DirectMediaPlaylist,
        );
        let mut binding = crate::HlsOriginAccountBinding::new(
            Arc::from("input-b"),
            Arc::from("account-b"),
            &fixture.proxy_session_id,
            fixture.now_ms,
        );
        binding.generation = 7;
        session.handoff_origin_member(source, binding, fixture.now_ms);
        request.manifest_commit_requirement = crate::refresh::HlsManifestCommitRequirement::FreshCommitRequired {
            reason: crate::HlsFreshManifestRequiredReason::ProvisioningHandoff,
        };
        request.fresh_manifest_requirement_generation = session
            .fresh_manifest_commit_requirement_generation(crate::HlsFreshManifestRequiredReason::ProvisioningHandoff);
        let fetched = new_member_fetched_manifest();
        crate::refresh::commit_fetched_manifest_for_test(&mut session, &fetched, &request, fixture.now_ms)
            .expect("new member manifest commits");
        session
            .origin_window_proxy_seqs
            .as_ref()
            .expect("committed origin window")
            .first()
            .copied()
            .expect("first new segment")
    };
    assert_eq!(first_new_proxy_seq, 3);
    first_new_proxy_seq
}

fn new_member_fetched_manifest() -> crate::manifest_fetch::FetchedOriginManifest {
    crate::manifest_fetch::FetchedOriginManifest {
        body: "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-TARGETDURATION:12\n\
               #EXTINF:12.0,\nnew0.ts\n#EXTINF:12.0,\nnew1.ts\n#EXTINF:12.0,\nnew2.ts\n"
            .to_string(),
        final_manifest_url: "http://origin.example/live/index.m3u8".to_string(),
        resolved_request_url: "http://origin.example/live/index.m3u8".to_string(),
        redirect_host: Some("origin.example".to_string()),
        provider_url_index: None,
        provider_session_headers: axum::http::HeaderMap::new(),
        status: axum::http::StatusCode::OK,
        attempts: 1,
        candidate_requests: 1,
        selection: crate::manifest_fetch::HlsManifestFetchSelection::Initial,
    }
}

async fn mark_new_segments_fetching(fixture: &PostRefreshTerminalFixture, first_new_proxy_seq: u64) {
    let mut session = fixture.session.write().await;
    for seq in first_new_proxy_seq..first_new_proxy_seq + 3 {
        let segment = session.segments.get_mut(&seq).unwrap_or_else(|| panic!("new segment {seq} exists"));
        segment.status = SegmentCacheStatus::Fetching {
            priority: SegmentFetchPriority::RenderWindow,
            started_at_ms: fixture.now_ms,
            gateway_timeout: false,
        };
    }
    session.active_segment_fetches = 3;
}

async fn install_recording_runtime(
    fixture: &PostRefreshTerminalFixture,
    policy: bool,
) -> Arc<crate::member_health::test_support::RecordingMemberRuntime> {
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(
        policy.then(crate::member_health::test_support::RecordingMemberRuntime::default_policy),
    );
    fixture.session.write().await.origin_account_runtime = Some(runtime.clone());
    runtime
}

/// Records a current media request on the fixture lease clock, so the lease is
/// in reserve pressure and not paused for the member failover gate.
async fn arm_reserve_pressure_lease(fixture: &PostRefreshTerminalFixture, at_ms: u64) {
    let identity = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, at_ms)
        .await
        .and_then(|lease| lease.media_identity())
        .expect("live fixture lease identity");
    assert!(fixture
        .ctx
        .hls_proxy
        .record_access_lease_segment_request_started_if_identity_matches(
            &fixture.lease_id,
            &fixture.proxy_session_id,
            identity,
            1,
            at_ms,
        )
        .await
        .is_some());
}

async fn attempt_post_refresh_terminal(
    fixture: &PostRefreshTerminalFixture,
    cycle: &mut HlsAvailabilityReevaluationCycle,
    now_ms: u64,
) -> HlsTerminalReevaluationDecision {
    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );
    evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        cycle,
        now_ms,
    )
    .await
}

async fn fixture_lease_mode(fixture: &PostRefreshTerminalFixture, now_ms: u64) -> HlsLeasePlaybackMode {
    fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, now_ms)
        .await
        .expect("fixture lease remains stored")
        .playback_mode
}

async fn client_terminal_resolution(fixture: &PostRefreshTerminalFixture, at_ms: u64) -> HlsTerminalResolution {
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, at_ms)
        .await
        .expect("live fixture lease");
    commit_terminal_tail_if_lease_reserve_requires_cutover(
        &fixture.ctx,
        &fixture.session,
        &fixture.proxy_session_id,
        &lease,
        at_ms,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn handoff_terminal_deferred_until_bound_while_new_segments_fetching() {
    let fixture = post_refresh_terminal_fixture("handoff-bound-fetching", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;
    let marker = fixture.session.read().await.handoff_first_window.clone().expect("handoff marker");
    assert_eq!(marker.handoff_at_ms, fixture.now_ms);
    assert_eq!(marker.deadline_ms, fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS);
    assert_eq!(marker.first_new_proxy_seq, first_new);
    assert!(!marker.delivered);

    let bound_ms = fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    let attempt_ms = fixture.now_ms + 2_000;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, attempt_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(cycle.handoff_defer_until_ms, Some(bound_ms));
    assert_eq!(fixture_lease_mode(&fixture, attempt_ms).await, HlsLeasePlaybackMode::Live);

    // At the bound the marker has expired and the lease still requires the
    // switch: the worker asks for the next member instead of ending the stream.
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, bound_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(fixture_lease_mode(&fixture, bound_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn handoff_no_reserve_pressure_request_while_first_window_fills() {
    let fixture = post_refresh_terminal_fixture("handoff-no-second-switch", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    // The switch is published; the refresh has not started yet.
    let first_new = handoff_and_commit_new_member(&fixture).await;
    let attempt_ms = fixture.now_ms + 500;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, attempt_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), Vec::new());

    // The manifest committed but no segment fetch started yet.
    mark_new_segments_fetching(&fixture, first_new).await;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, attempt_ms + 500).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), Vec::new());
    assert_eq!(fixture_lease_mode(&fixture, attempt_ms + 500).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn handoff_old_ready_media_does_not_end_wait_new_ready_does() {
    let fixture = post_refresh_terminal_fixture("handoff-old-vs-new-ready", true).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;

    // The old member READY segments are retained and reserve is empty: the
    // client decision still defers while the new window fills.
    let attempt_ms = fixture.now_ms + 2_000;
    assert_eq!(client_terminal_resolution(&fixture, attempt_ms).await, HlsTerminalResolution::LiveAllowed);
    assert_eq!(fixture_lease_mode(&fixture, attempt_ms).await, HlsLeasePlaybackMode::Live);

    // The first READY segment of the new member renders with its window.
    let rendered_ms = fixture.now_ms + 3_000;
    {
        let mut session = fixture.session.write().await;
        session.segments.get_mut(&first_new).expect("first new segment").status =
            SegmentCacheStatus::Ready { content_length: 1, ready_at_ms: rendered_ms };
        let rendered = session.render_and_store_manifest(rendered_ms).expect("new window renders");
        assert!(rendered.segment_proxy_seqs.contains(&first_new));
    }
    let marker = fixture.session.read().await.handoff_first_window.clone().expect("handoff marker stays");
    assert!(marker.delivered);
    assert!(!fixture.session.read().await.handoff_first_window_filling(rendered_ms));
    assert_eq!(client_terminal_resolution(&fixture, rendered_ms).await, HlsTerminalResolution::LiveAllowed);
    assert_eq!(fixture_lease_mode(&fixture, rendered_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn segment_failure_work_generation_without_handoff_does_not_delay_terminal() {
    let fixture = post_refresh_terminal_fixture("work-gen-no-handoff", true).await;
    {
        let mut session = fixture.session.write().await;
        let mut binding = crate::HlsOriginAccountBinding::new(
            Arc::from("input-a"),
            Arc::from("account-a"),
            &fixture.proxy_session_id,
            fixture.now_ms,
        );
        binding.generation = 7;
        session.replace_origin_account_binding(Some(binding));
        session.live_window_origin_work_generation = Some(0);
        session.invalidate_queued_origin_work();
        for seq in [1_u64, 2] {
            let segment = session.segments.get_mut(&seq).expect("fixture segment");
            segment.origin_fetch_ref = Some(crate::OriginSegmentFetchRef {
                resolved_origin_url: format!("http://origin.example/live/{seq}.ts"),
                byte_range: None,
                valid_until_ms: None,
            });
            segment.status = SegmentCacheStatus::Fetching {
                priority: SegmentFetchPriority::RenderWindow,
                started_at_ms: fixture.now_ms,
                gateway_timeout: false,
            };
        }
        session.active_segment_fetches = 2;
    }
    assert_eq!(
        client_terminal_resolution(&fixture, fixture.now_ms).await,
        HlsTerminalResolution::Committed,
        "a raised work generation without a handoff must not defer the terminal"
    );
    assert!(matches!(fixture_lease_mode(&fixture, fixture.now_ms).await, HlsLeasePlaybackMode::TerminalTail(_)));
}

#[tokio::test(start_paused = true)]
async fn client_terminal_deferred_while_filling_and_committed_at_deadline() {
    let fixture = post_refresh_terminal_fixture("handoff-client-deadline", true).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;

    tokio::time::advance(Duration::from_millis(2_000)).await;
    let attempt_ms = fixture.now_ms + 2_000;
    assert_eq!(client_terminal_resolution(&fixture, attempt_ms).await, HlsTerminalResolution::LiveAllowed);
    assert_eq!(fixture_lease_mode(&fixture, attempt_ms).await, HlsLeasePlaybackMode::Live);
    assert_eq!(fixture.ctx.hls_proxy.availability_reevaluations().owner_count(), 1);

    // No further client request: the registered evaluation commits at the bound.
    tokio::time::advance(Duration::from_millis(HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS - 2_000 - 1)).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let before_bound_ms = fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS - 1;
    assert_eq!(fixture_lease_mode(&fixture, before_bound_ms).await, HlsLeasePlaybackMode::Live);

    tokio::time::advance(Duration::from_millis(1)).await;
    wait_for_availability_owner_completion(&fixture).await;
    let now_ms = fixture.ctx.hls_proxy.now_ms();
    assert!(matches!(fixture_lease_mode(&fixture, now_ms).await, HlsLeasePlaybackMode::TerminalTail(_)));
}

#[tokio::test(start_paused = true)]
async fn second_failure_after_recovered_handoff_requests_switch_again() {
    let fixture = post_refresh_terminal_fixture("handoff-second-failure", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    // First failure asks for the switch and sets the cycle deferral.
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, fixture.now_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);

    // The switch publishes and commits; its first window fills without a new request.
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;
    let filling_ms = fixture.now_ms + 2_000;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, filling_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);

    // The first new segment renders. The marker shows the switch the first request
    // asked for, so the cycle deferral ends there, but no new request fires while
    // the marker deadline stands.
    let rendered_ms = fixture.now_ms + 3_000;
    {
        let mut session = fixture.session.write().await;
        session.segments.get_mut(&first_new).expect("first new segment").status =
            SegmentCacheStatus::Ready { content_length: 1, ready_at_ms: rendered_ms };
        session.render_and_store_manifest(rendered_ms).expect("new window renders");
    }
    let _ = attempt_post_refresh_terminal(&fixture, &mut cycle, rendered_ms).await;
    assert_eq!(cycle.handoff_defer_until_ms, None);
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);

    // The playlist has three segments, so no reserve reading ends the episode. At
    // the marker deadline a still-low reserve asks for a switch again.
    let second_ms = fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS;
    arm_reserve_pressure_lease(&fixture, second_ms).await;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, second_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(
        runtime.reasons(),
        vec![
            crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure,
            crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure,
        ]
    );
    assert_eq!(cycle.handoff_defer_until_ms, Some(second_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(fixture_lease_mode(&fixture, second_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn nothing_on_the_way_after_handoff_terminal_commits_at_once() {
    let fixture = post_refresh_terminal_fixture("handoff-nothing-on-way", true).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    {
        let mut session = fixture.session.write().await;
        for seq in first_new..first_new + 3 {
            session.segments.get_mut(&seq).expect("new segment").status = SegmentCacheStatus::FailedPermanent {
                failed_at_ms: fixture.now_ms,
                status: Some(axum::http::StatusCode::NOT_FOUND),
            };
        }
        session.active_segment_fetches = 0;
    }
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    let attempt_ms = fixture.now_ms + 2_000;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, attempt_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    assert!(matches!(fixture_lease_mode(&fixture, attempt_ms).await, HlsLeasePlaybackMode::TerminalTail(_)));
}

#[tokio::test(start_paused = true)]
async fn first_manifest_failure_of_new_member_requests_switch_at_next_evaluation() {
    let fixture = post_refresh_terminal_fixture("handoff-first-manifest-fails", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    {
        let mut session = fixture.session.write().await;
        let source = crate::HlsOriginSource::new(
            2,
            Arc::from("input-b"),
            "input-b-stream",
            crate::origin::HlsOriginSourceKind::DirectMediaPlaylist,
        );
        let mut binding = crate::HlsOriginAccountBinding::new(
            Arc::from("input-b"),
            Arc::from("account-b"),
            &fixture.proxy_session_id,
            fixture.now_ms,
        );
        binding.generation = 7;
        session.handoff_origin_member(source, binding, fixture.now_ms);
        // The first manifest fetch of the new member fails.
        session.origin_refresh.mark_failure(fixture.now_ms + 400);
    }
    let attempt_ms = fixture.now_ms + 500;
    assert!(!fixture.session.read().await.handoff_first_window_filling(attempt_ms));
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, attempt_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(cycle.handoff_defer_until_ms, Some(attempt_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(fixture_lease_mode(&fixture, attempt_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn first_segment_failure_of_new_member_requests_switch_at_next_evaluation() {
    let fixture = post_refresh_terminal_fixture("handoff-first-segment-fails", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;
    let failed_ms = fixture.now_ms + 1_000;
    {
        let mut session = fixture.session.write().await;
        session.segments.get_mut(&first_new).expect("first new segment").status =
            SegmentCacheStatus::FailedRetryable { failed_at_ms: failed_ms, retry_after_ms: failed_ms + 1_000 };
    }
    assert!(!fixture.session.read().await.handoff_first_window_filling(failed_ms));
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, failed_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(cycle.handoff_defer_until_ms, Some(failed_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(fixture_lease_mode(&fixture, failed_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn delivered_first_segment_holds_switch_until_marker_deadline() {
    let fixture = post_refresh_terminal_fixture("handoff-delivered-low-reserve", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;

    let rendered_ms = fixture.now_ms + 3_000;
    {
        let mut session = fixture.session.write().await;
        session.segments.get_mut(&first_new).expect("first new segment").status =
            SegmentCacheStatus::Ready { content_length: 1, ready_at_ms: rendered_ms };
        session.render_and_store_manifest(rendered_ms).expect("new window renders");
    }
    assert!(!fixture.session.read().await.handoff_first_window_filling(rendered_ms));

    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    let _ = attempt_post_refresh_terminal(&fixture, &mut cycle, rendered_ms).await;
    assert_eq!(runtime.reasons(), Vec::new());
    assert_eq!(fixture_lease_mode(&fixture, rendered_ms).await, HlsLeasePlaybackMode::Live);

    let bound_ms = fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS;
    arm_reserve_pressure_lease(&fixture, bound_ms).await;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, bound_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(fixture_lease_mode(&fixture, bound_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn delivered_member_at_exhausted_reserve_requests_switch_before_marker_deadline() {
    let fixture = post_refresh_terminal_fixture("handoff-delivered-exhausted", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;

    let rendered_ms = fixture.now_ms + 3_000;
    {
        let mut session = fixture.session.write().await;
        session.segments.get_mut(&first_new).expect("first new segment").status =
            SegmentCacheStatus::Ready { content_length: 1, ready_at_ms: rendered_ms };
        session.render_and_store_manifest(rendered_ms).expect("new window renders");
    }
    assert!(fixture.session.read().await.handoff_first_window.as_ref().expect("marker").delivered);

    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    // Reserve low but not exhausted: no request while the marker deadline stands.
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, rendered_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), Vec::new());
    assert_eq!(fixture_lease_mode(&fixture, rendered_ms).await, HlsLeasePlaybackMode::Live);

    // The manifest stays unchanged until the reserve is exhausted at +12 s, before the deadline.
    let exhausted_ms = fixture.now_ms + 12_000;
    arm_reserve_pressure_lease(&fixture, exhausted_ms).await;
    {
        let lease = fixture
            .ctx
            .hls_proxy
            .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, exhausted_ms)
            .await
            .expect("live fixture lease");
        let manifest = lease.last_manifest_snapshot.clone().expect("published manifest");
        let ready_timeline = fixture.session.read().await.ready_timeline_snapshot(
            lease.playback_cursor.ready_timeline_start_proxy_seq(manifest.first_proxy_seq),
            exhausted_ms,
        );
        let reserve = evaluate_lease_reserve(crate::HlsLeaseReserveInput {
            manifest: &manifest,
            cursor: &lease.playback_cursor,
            ready_timeline: &ready_timeline,
            now_ms: exhausted_ms,
            recovery_trigger_budget: HlsRecoveryTriggerBudgetMs::from_millis(0),
            origin_path_degraded: true,
            recovery_committed: false,
        });
        assert_eq!(reserve.guaranteed_reserve_ms, 0);
        assert!(reserve.playback_position_known);
    }
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, exhausted_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(cycle.handoff_defer_until_ms, Some(exhausted_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(fixture_lease_mode(&fixture, exhausted_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn deferral_from_pending_handoff_does_not_block_switch_after_first_manifest_failure() {
    let fixture = post_refresh_terminal_fixture("handoff-pending-deferral-then-failure", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let handoff_ms = fixture.now_ms + 1_003;
    {
        let mut session = fixture.session.write().await;
        let source = crate::HlsOriginSource::new(
            2,
            Arc::from("input-b"),
            "input-b-stream",
            crate::origin::HlsOriginSourceKind::DirectMediaPlaylist,
        );
        let mut binding = crate::HlsOriginAccountBinding::new(
            Arc::from("input-b"),
            Arc::from("account-b"),
            &fixture.proxy_session_id,
            handoff_ms,
        );
        binding.generation = 7;
        session.handoff_origin_member(source, binding, handoff_ms);
    }
    runtime.set_member_handoff_pending(true);
    let pending_ms = fixture.now_ms + 1_005;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(pending_ms);
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, pending_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(cycle.handoff_defer_until_ms, Some(pending_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(runtime.reasons(), Vec::new());

    runtime.set_member_handoff_pending(false);
    let failed_ms = fixture.now_ms + 1_500;
    fixture.session.write().await.origin_refresh.mark_failure(failed_ms);
    arm_reserve_pressure_lease(&fixture, failed_ms).await;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, failed_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(cycle.handoff_defer_until_ms, Some(failed_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(fixture_lease_mode(&fixture, failed_ms).await, HlsLeasePlaybackMode::Live);
}

#[tokio::test(start_paused = true)]
async fn own_reserve_pressure_request_without_switch_ends_at_bound_without_second_request() {
    let fixture = post_refresh_terminal_fixture("own-request-no-switch-bound", true).await;
    let runtime = install_recording_runtime(&fixture, true).await;
    arm_reserve_pressure_lease(&fixture, fixture.now_ms).await;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, fixture.now_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert_eq!(cycle.handoff_defer_until_ms, Some(fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));

    let bound_ms = fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS;
    arm_reserve_pressure_lease(&fixture, bound_ms).await;
    let decision = attempt_post_refresh_terminal(&fixture, &mut cycle, bound_ms).await;
    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    assert!(matches!(fixture_lease_mode(&fixture, bound_ms).await, HlsLeasePlaybackMode::TerminalTail(_)));
}

#[tokio::test(start_paused = true)]
async fn first_segment_404_at_live_head_keeps_new_member_filling() {
    let fixture = post_refresh_terminal_fixture("handoff-first-segment-404", true).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;
    let failed_ms = fixture.now_ms + 1_000;
    {
        let mut session = fixture.session.write().await;
        session.publishable_origin_head_proxy_seq = Some(first_new);
        session.publishable_origin_tail_proxy_seq = Some(first_new + 2);
        session.segments.get_mut(&first_new).expect("first new segment").status = SegmentCacheStatus::FailedPermanent {
            failed_at_ms: failed_ms,
            status: Some(axum::http::StatusCode::NOT_FOUND),
        };
        crate::segment_fetcher::recompute_unpublished_live_head(&mut session);
        assert_eq!(session.publishable_origin_head_proxy_seq, Some(first_new + 1));
        assert_eq!(session.publishable_origin_tail_proxy_seq, Some(first_new + 2));
        assert!(!session.handoff_first_window_member_failed());
        assert!(session.handoff_first_window_filling(failed_ms + 1_000));
    }
}

#[tokio::test(start_paused = true)]
async fn every_segment_of_new_window_404_counts_as_member_failed() {
    let fixture = post_refresh_terminal_fixture("handoff-all-segments-404", true).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;
    let failed_ms = fixture.now_ms + 1_000;
    {
        let mut session = fixture.session.write().await;
        session.publishable_origin_head_proxy_seq = Some(first_new);
        session.publishable_origin_tail_proxy_seq = Some(first_new + 2);
        for seq in first_new..first_new + 3 {
            session.segments.get_mut(&seq).expect("new segment").status = SegmentCacheStatus::FailedPermanent {
                failed_at_ms: failed_ms,
                status: Some(axum::http::StatusCode::NOT_FOUND),
            };
            crate::segment_fetcher::recompute_unpublished_live_head(&mut session);
        }
        assert_eq!(session.publishable_origin_head_proxy_seq, Some(first_new + 3));
        assert_eq!(session.publishable_origin_tail_proxy_seq, Some(first_new + 2));
        assert!(session.handoff_first_window_member_failed());
        assert!(!session.handoff_first_window_filling(failed_ms + 1_000));
    }
}

#[tokio::test(start_paused = true)]
async fn account_handoff_within_member_keeps_marker_and_alone_creates_none() {
    let fixture = post_refresh_terminal_fixture("handoff-account-same-member", true).await;
    let first_new = handoff_and_commit_new_member(&fixture).await;
    mark_new_segments_fetching(&fixture, first_new).await;
    let before = fixture.session.read().await.handoff_first_window.clone().expect("member handoff marker");
    {
        let mut session = fixture.session.write().await;
        let binding = crate::HlsOriginAccountBinding::new(
            Arc::from("input-b"),
            Arc::from("account-c"),
            &fixture.proxy_session_id,
            fixture.now_ms + 1_000,
        );
        session.handoff_origin_account(binding, fixture.now_ms + 1_000);
    }
    let after = fixture.session.read().await.handoff_first_window.clone().expect("marker survives account handoff");
    assert_eq!(after, before);
    assert!(fixture.session.read().await.handoff_first_window_filling(fixture.now_ms + 2_000));

    let fixture = post_refresh_terminal_fixture("account-handoff-no-marker", true).await;
    {
        let mut session = fixture.session.write().await;
        let binding = crate::HlsOriginAccountBinding::new(
            Arc::from("input-a"),
            Arc::from("account-c"),
            &fixture.proxy_session_id,
            fixture.now_ms,
        );
        session.handoff_origin_account(binding, fixture.now_ms);
    }
    assert_eq!(fixture.session.read().await.handoff_first_window, None);
    assert!(!fixture.session.read().await.handoff_first_window_filling(fixture.now_ms));
}

#[tokio::test]
async fn post_refresh_terminal_commits_without_runtime() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-no-runtime", true).await;
    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        fixture.now_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(
        matches!(lease.playback_mode, HlsLeasePlaybackMode::TerminalTail(_)),
        "terminal tail must commit normally without a runtime: {:?}",
        lease.playback_mode
    );
}

#[tokio::test]
async fn post_refresh_terminal_defers_and_notifies_reserve_pressure_when_policy_present() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-terminal-pending", true).await;
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(Some(
        crate::member_health::test_support::RecordingMemberRuntime::default_policy(),
    ));
    fixture.session.write().await.origin_account_runtime = Some(runtime.clone());
    // The fixture backdates the playback clock by the whole consumed window. A live player keeps
    // requesting media while it consumes, so record one current request on the same playback clock:
    // this lease is in reserve pressure, not paused.
    let identity = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .and_then(|lease| lease.media_identity())
        .expect("live fixture lease identity");
    assert!(fixture
        .ctx
        .hls_proxy
        .record_access_lease_segment_request_started_if_identity_matches(
            &fixture.lease_id,
            &fixture.proxy_session_id,
            identity,
            1,
            fixture.now_ms,
        )
        .await
        .is_some());

    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    // 1. Initial evaluation: policy present, no pending handoff, reserve exhausted -> records the
    // ReservePressure notice and defers the terminal commit
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        fixture.now_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
    assert!(cycle.retain_post_refresh_owner);
    assert_eq!(cycle.handoff_defer_until_ms, Some(fixture.now_ms + HLS_MEMBER_HANDOFF_TERMINAL_DEFER_MAX_MS));
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);

    // 2. Next evaluation after runtime reports pending=false (it already does) commits terminal; no second notice
    let past_ms = fixture.now_ms + 1_000;
    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        past_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    assert_eq!(runtime.reasons(), vec![crate::origin_account_runtime::HlsMemberUnhealthyReason::ReservePressure]);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, past_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(matches!(lease.playback_mode, HlsLeasePlaybackMode::TerminalTail(_)));
}

#[tokio::test]
async fn post_refresh_terminal_commits_immediately_without_policy() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-no-policy", true).await;
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(None);
    fixture.session.write().await.origin_account_runtime = Some(runtime.clone());

    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);

    let decision = evaluate_post_refresh_terminal_attempt(
        &fixture.ctx,
        &fixture.session,
        &owner_key,
        &ownership,
        HlsAvailabilityReevaluationMode::PostRefresh(
            crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
        ),
        &mut cycle,
        fixture.now_ms,
    )
    .await;

    assert_eq!(decision, HlsTerminalReevaluationDecision::Stop);
    assert_eq!(runtime.reasons(), Vec::new());
    assert_eq!(cycle.handoff_defer_until_ms, None);
    let lease = fixture
        .ctx
        .hls_proxy
        .access_lease_response_snapshot(&fixture.lease_id, &fixture.proxy_session_id, fixture.now_ms)
        .await
        .expect("terminal lease remains stored");
    assert!(matches!(lease.playback_mode, HlsLeasePlaybackMode::TerminalTail(_)));
}

#[tokio::test(start_paused = true)]
async fn handoff_deferral_on_the_retained_worker_path_advances_the_backoff() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-retained-worker", true).await;
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(Some(
        crate::member_health::test_support::RecordingMemberRuntime::default_policy(),
    ));
    runtime.set_member_handoff_pending(true);
    fixture.session.write().await.origin_account_runtime = Some(runtime);

    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let now_ms = fixture.ctx.hls_proxy.now_ms();
    let (tx, rx) = oneshot::channel();
    let ctx = fixture.ctx.clone();
    let session = Arc::clone(&fixture.session);
    let key = owner_key.clone();
    assert_eq!(
        ctx.hls_proxy.availability_reevaluations().register(
            owner_key,
            HlsAvailabilityReevaluationMode::PostRefresh(
                crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
            ),
            move |ownership| async move {
                let mut session = session;
                let mut key = key;
                let mut cycle = HlsAvailabilityReevaluationCycle::new(now_ms);
                let mut retry_delays = Vec::new();
                let mut attempts = Vec::new();
                for _ in 0..3 {
                    // The retained owner runs without a refresh request while the handoff defers.
                    let mut refresh_request: Option<OriginRefreshRequest> = None;
                    let decision = run_hls_availability_reevaluation_attempt(
                        &ctx,
                        &mut session,
                        &mut key,
                        &ownership,
                        &mut refresh_request,
                        &mut cycle,
                    )
                    .await;
                    assert_eq!(decision, HlsAvailabilityCycleDecision::FinishCycle);
                    let deadline = cycle.live_reserve_deadline.expect("handoff defer deadline");
                    retry_delays.push(deadline.next_reevaluation_at_ms.saturating_sub(now_ms));
                    attempts.push(cycle.attempts_completed);
                    cycle = cycle.restart(now_ms);
                }
                let _ = tx.send((retry_delays, attempts));
            },
        ),
        HlsAvailabilityReevaluationRegistration::Scheduled
    );

    let (retry_delays, attempts) = rx.await.expect("worker reports its retained-cycle backoff");
    assert_eq!(attempts, vec![1, 2, 3], "each handoff deferral must count as a completed attempt");
    assert_eq!(retry_delays, vec![1, 1, 2], "the deferred retry must keep backing off across restarts");
}

#[tokio::test]
async fn handoff_defer_retry_backoff_grows_across_restarts_and_resets_when_deferral_ends() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-backoff-growth", true).await;
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(Some(
        crate::member_health::test_support::RecordingMemberRuntime::default_policy(),
    ));
    runtime.set_member_handoff_pending(true);
    fixture.session.write().await.origin_account_runtime = Some(runtime);

    let owner_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let ownership = crate::availability_reevaluation::HlsAvailabilityReevaluationOwnership::for_test(
        fixture.ctx.hls_proxy.availability_reevaluations(),
        fixture.proxy_session_id.clone(),
    );

    let defer_until_ms = fixture.now_ms + 10;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(fixture.now_ms);
    cycle.handoff_defer_until_ms = Some(defer_until_ms);

    let mut retry_delays = Vec::new();

    for _ in 0..6 {
        let decision = evaluate_post_refresh_terminal_attempt(
            &fixture.ctx,
            &fixture.session,
            &owner_key,
            &ownership,
            HlsAvailabilityReevaluationMode::PostRefresh(
                crate::refresh::HlsPostRefreshAvailabilityReason::RetryableManifestFailure,
            ),
            &mut cycle,
            fixture.now_ms,
        )
        .await;

        assert_eq!(decision, HlsTerminalReevaluationDecision::Continue { terminal_evaluation_pending: true });
        let deadline = cycle.live_reserve_deadline.expect("defer deadline");
        let retry_delay = deadline.next_reevaluation_at_ms.saturating_sub(fixture.now_ms);
        retry_delays.push(retry_delay);

        cycle.attempts_completed = cycle.attempts_completed.saturating_add(1);
        cycle = cycle.restart(fixture.now_ms);
    }

    assert_eq!(retry_delays, vec![1, 1, 2, 4, 8, 10]);

    cycle.handoff_defer_until_ms = None;
    let restarted = cycle.restart(fixture.now_ms);
    assert_eq!(restarted.attempts_completed, 0);
    assert_eq!(restarted.handoff_defer_until_ms, None);
}

#[tokio::test]
async fn member_handoff_deferral_ends_with_its_handoff_on_new_evidence() {
    let fixture = post_refresh_terminal_fixture("post-refresh-defer-handoff-completed", true).await;
    let runtime = crate::member_health::test_support::RecordingMemberRuntime::new(Some(
        crate::member_health::test_support::RecordingMemberRuntime::default_policy(),
    ));
    runtime.set_member_handoff_pending(true);
    fixture.session.write().await.origin_account_runtime = Some(runtime.clone());
    let prior_key = fixture
        .ctx
        .hls_proxy
        .availability_reevaluation_owner_key(&fixture.session, &fixture.proxy_session_id)
        .await
        .expect("owner key");
    let mut new_evidence_key = prior_key.clone();
    new_evidence_key.origin_progress_generation = new_evidence_key.origin_progress_generation.saturating_add(1);
    let mut other_session_key = new_evidence_key.clone();
    other_session_key.session_incarnation = crate::session_store::HlsSessionIncarnation::for_test(u64::MAX);

    assert!(continues_member_handoff(&fixture.session, &prior_key, &prior_key, fixture.now_ms).await);
    assert!(continues_member_handoff(&fixture.session, &prior_key, &new_evidence_key, fixture.now_ms).await);
    assert!(!continues_member_handoff(&fixture.session, &prior_key, &other_session_key, fixture.now_ms).await);

    // The handoff finished: the same evidence still commits the deferred terminal, new evidence
    // starts a cycle that may request a handoff for the current member.
    runtime.set_member_handoff_pending(false);
    assert!(continues_member_handoff(&fixture.session, &prior_key, &prior_key, fixture.now_ms).await);
    assert!(!continues_member_handoff(&fixture.session, &prior_key, &new_evidence_key, fixture.now_ms).await);
}

#[test]
fn handoff_defer_is_kept_for_the_same_handoff_and_dropped_after_it() {
    let now_ms = 1_000;
    let mut cycle = HlsAvailabilityReevaluationCycle::new(now_ms);
    cycle.handoff_defer_until_ms = Some(now_ms + 10_000);
    cycle.requested_at_ms = Some(now_ms);
    cycle.attempts_completed = 3;

    let same = cycle.successor(now_ms, true);
    assert_eq!(same.handoff_defer_until_ms, Some(now_ms + 10_000));
    assert_eq!(same.requested_at_ms, Some(now_ms));
    assert_eq!(same.attempts_completed, 3);

    let successor = cycle.successor(now_ms, false);
    assert_eq!(successor.handoff_defer_until_ms, None, "a cycle after the handoff must not inherit the deferral");
    assert_eq!(successor.requested_at_ms, None);
    assert_eq!(successor.attempts_completed, 0);
}
