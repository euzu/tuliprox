use super::{
    accepts_requested_stream_url, create_stream_response_details, resolve_stalker_stream_for_account,
    should_refresh_stalker_playback, stalker_stream_kind,
};
use crate::{
    api::model::{AppState, BoxedProviderStream, PlayerTitle, ProviderStreamCustomReason, StreamDetails, StreamError},
    auth::Fingerprint,
    model::{ConfigInput, ConfigTarget, ProxyUserCredentials},
    repository::{m3u_get_item_for_stream_id, xtream_get_item_for_stream_id},
};
use axum::http::HeaderMap;
use bytes::Bytes;
use futures::StreamExt;
use shared::model::{
    ClipPayload, DisconnectReason, FailoverGroupOrigin, FailoverGroupPlayback, FailoverGroupPolicy,
    FailoverGroupStartConfig, M3uPlaylistItem, MemberSelectorDto, PlaylistItemType, StreamChannel,
    UserConnectionPermission, VirtualId, XtreamCluster, XtreamPlaylistItem,
};
use std::{borrow::Cow, collections::VecDeque, future::Future, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::Notify;
use tuliprox_core::model::{is_clip, AppConfig};
use tuliprox_repository::{
    failover_group_repository::{FailoverGroupRecord, GroupMember},
    target_stream_item::ResolvedStreamTarget,
    PlaylistStorageState,
};
pub(crate) use tuliprox_session::failover_group::{member_key, CircuitAdmission, CircuitView, SelectionMode};
use tuliprox_session::{
    active_provider_manager::{CapacityTier, ConnectionKind, ManagedProviderHandle, PlaybackLeaseRef},
    failover_group::{
        effective_order_positions, rank_members, FailureClass, HalfOpenGuard, MemberHealthIndex, RankedCandidate,
    },
    stream_options::StreamOptions,
};

#[derive(Clone)]
pub(crate) enum PlaybackSource<'a> {
    Single {
        input: &'a Arc<ConfigInput>,
        stream_url: &'a str,
    },
    Group {
        group: Arc<FailoverGroupRecord>,
        mode: SelectionMode,
        prefer: Option<usize>,
        /// The client asked for the preferred member itself, not for the group.
        member_requested: bool,
    },
}

/// The client IP a request is keyed by: the forwarded one when present, else the peer IP.
pub(crate) fn effective_client_ip<'a>(client_ip: &'a str, addr: &SocketAddr) -> Cow<'a, str> {
    if client_ip.is_empty() {
        Cow::Owned(addr.ip().to_string())
    } else {
        Cow::Borrowed(client_ip)
    }
}

pub(crate) fn resolve_playback_source<'a>(
    resolved_target: &ResolvedStreamTarget,
    is_live: bool,
    input: &'a Arc<ConfigInput>,
    stream_url: &'a str,
    bound_prefer: Option<usize>,
) -> PlaybackSource<'a> {
    if !is_live {
        return PlaybackSource::Single { input, stream_url };
    }
    match resolved_target {
        ResolvedStreamTarget::Group(group) => PlaybackSource::Group {
            group: Arc::clone(group),
            mode: SelectionMode::Live,
            prefer: bound_prefer,
            member_requested: false,
        },
        ResolvedStreamTarget::Member { group, index } => PlaybackSource::Group {
            group: Arc::clone(group),
            mode: SelectionMode::Live,
            prefer: Some(*index),
            member_requested: true,
        },
        ResolvedStreamTarget::Item => PlaybackSource::Single { input, stream_url },
    }
}

pub(crate) async fn handle_stream_failure_for_group(
    app_state: &AppState,
    username: &str,
    session_key: &str,
    failure_class: Option<FailureClass>,
    group: Option<&FailoverGroupRecord>,
    member_vid: VirtualId,
) {
    let failure_class = failure_class.unwrap_or(FailureClass::Stream);
    app_state.active_users.terminate_session(username, session_key).await;
    app_state.active_provider.clear_provider_reservation(session_key);

    if let Some(group) = group {
        if let Some(member) = group.members.iter().find(|m| m.member_vid == member_vid) {
            record_member_failure(&app_state.member_health, member, None, failure_class);
        }
    }
}

#[allow(dead_code)]
pub(crate) struct ResolvedGroupPlayback {
    pub acquired: AcquiredMember,
    pub member: GroupMember,
    pub input: Arc<ConfigInput>,
    pub stream_url: Arc<str>,
}

/// Whether the client asked for one member while the shared stream of the group plays another one.
/// Such a request gets a connection of its own, otherwise it would show the member it did not ask for.
pub(crate) async fn shared_group_plays_other_member(
    app_state: &AppState,
    target_id: u16,
    source: &PlaybackSource<'_>,
) -> bool {
    let PlaybackSource::Group { group, prefer: Some(index), member_requested: true, .. } = source else {
        return false;
    };
    let Some(wanted) = group.members.get(*index) else { return false };
    let playing = running_group_member(app_state, target_id, group.group_vid.get()).await;
    playing.is_some_and(|member_vid| member_vid != wanted.member_vid.get())
}

/// The member the shared stream of a group plays now, `None` without such a stream.
pub(crate) async fn running_group_member(app_state: &AppState, target_id: u16, group_vid: u32) -> Option<u32> {
    let key = group_shared_key(target_id, group_vid);
    app_state.shared_stream_manager.get_shared_state(&key).await?;
    app_state.active_users.shared_group_member(target_id, group_vid).await
}

pub(crate) fn group_shared_key(target_id: u16, group_vid: u32) -> String { format!("group:{target_id}:{group_vid}") }

/// The member a web player session plays or nothing, when its title is a member of `group` without an archive.
pub(crate) fn fixed_member_index(app_state: &AppState, group: &FailoverGroupRecord, session_id: &str) -> Option<usize> {
    if group.members.len() < 2 {
        return None;
    }
    let session = app_state.player_sessions.get(session_id)?;
    let PlayerTitle::Playlist(item) = &session.title else { return None };
    if item.archive.is_some() {
        return None;
    }
    group.members.iter().position(|member| member.member_vid.get() == item.virtual_id)
}

/// The web player session id a session token carries as `tp:<id>`, at its start or after a `|`.
pub(crate) fn tp_session_id_from_token(token: &str) -> Option<&str> {
    token
        .split('|')
        .find_map(|part| part.strip_prefix("tp:"))
        .map(|id| id.split('@').next().unwrap_or(id))
        .filter(|id| !id.is_empty())
}

/// The fixed member from the session id in `fingerprint`, or from one in `token` for later requests.
/// A lookup that finds no session means no fixed member, whatever sent the id.
pub(crate) fn fixed_member_index_for(
    app_state: &AppState,
    group: &FailoverGroupRecord,
    fingerprint: Option<&Fingerprint>,
    token: Option<&str>,
) -> Option<usize> {
    fingerprint
        .and_then(|fingerprint| fingerprint.tp_session_id.as_deref())
        .and_then(|session_id| fixed_member_index(app_state, group, session_id))
        .or_else(|| token.and_then(tp_session_id_from_token).and_then(|id| fixed_member_index(app_state, group, id)))
}

/// Whether the title of a web player session is one member of the group `group_vid` and not the group itself.
pub(crate) fn plays_fixed_member(app_state: &AppState, group_vid: Option<u32>, fingerprint: &Fingerprint) -> bool {
    let session = fingerprint.tp_session_id.as_deref().and_then(|id| app_state.player_sessions.get(id));
    let Some((group_vid, session)) = group_vid.zip(session) else { return false };
    matches!(&session.title, PlayerTitle::Playlist(item) if item.archive.is_none() && item.virtual_id != group_vid)
}

/// After a switch by hand the web player session plays the new member, so that one is fixed from now on.
pub(crate) fn fix_switched_member(app_state: &AppState, group: &FailoverGroupRecord, token: &str, member_vid: u32) {
    let Some(session_id) = tp_session_id_from_token(token) else { return };
    if fixed_member_index(app_state, group, session_id).is_some() {
        app_state.player_sessions.play_member(session_id, member_vid);
    }
}

/// After a switch by hand of the shared stream every web player session that reads it plays the new member.
pub(crate) async fn fix_switched_viewers(
    app_state: &AppState,
    target_id: u16,
    group: &FailoverGroupRecord,
    member_vid: u32,
) {
    for stream in app_state.active_users.get_all_active_streams().await {
        if stream.channel.reads_shared_group_stream(target_id, group.group_vid.get()) {
            if let Some(token) = stream.session_token.as_deref() {
                fix_switched_member(app_state, group, token, member_vid);
            }
        }
    }
}

/// Ends the shared streams of web player sessions fixed to another member of `group` than the one that plays now.
pub(crate) async fn end_fixed_member_streams(
    app_state: &AppState,
    target_id: u16,
    group: &FailoverGroupRecord,
    playing_vid: u32,
) {
    for stream in app_state.active_users.get_all_active_streams().await {
        if !stream.channel.reads_shared_group_stream(target_id, group.group_vid.get()) {
            continue;
        }
        let Some(token) = stream.session_token.as_deref() else { continue };
        let Some(index) = fixed_member_index_for(app_state, group, None, Some(token)) else { continue };
        if group.members[index].member_vid.get() == playing_vid {
            continue;
        }
        // Closing the connection ends only this viewer's stream. The shared stream and its
        // provider slot stay for the other viewers.
        app_state.connection_manager.close_connection_with_reason(&stream.addr, DisconnectReason::ClientKicked);
    }
}

pub(crate) struct GroupSelectionRequest<'a> {
    pub target_name: &'a str,
    pub group: &'a FailoverGroupRecord,
    pub policy: FailoverGroupPolicy,
    pub mode: SelectionMode,
    pub start: FailoverGroupStartConfig,
    pub addr: &'a SocketAddr,
    pub username: &'a str,
    pub priority: i8,
    pub kind: ConnectionKind,
    pub lease: Option<PlaybackLeaseRef<'a>>,
    pub allow_provider_grace: bool,
    pub exclude: &'a [usize],
    pub demoted_inputs: &'a [Arc<str>],
    pub prefer: Option<usize>,
    /// Only this member may be selected, a fixed web player member or nothing.
    pub only: Option<usize>,
    /// HLS recordings play inputs in maintenance, as for single-source playback.
    pub bypass_maintenance: bool,
    /// Runtime switches must not evict other playbacks; only a start may preempt.
    pub allow_preempt: bool,
}

impl<'a> GroupSelectionRequest<'a> {
    /// A start selection: live mode, grace and preemption allowed, nothing excluded.
    pub(crate) fn new(
        target_name: &'a str,
        group: &'a FailoverGroupRecord,
        start: FailoverGroupStartConfig,
        addr: &'a SocketAddr,
        username: &'a str,
        priority: i8,
        kind: ConnectionKind,
    ) -> Self {
        Self {
            target_name,
            group,
            policy: group.policy,
            mode: SelectionMode::Live,
            start,
            addr,
            username,
            priority,
            kind,
            lease: None,
            allow_provider_grace: true,
            exclude: &[],
            demoted_inputs: &[],
            prefer: None,
            only: None,
            bypass_maintenance: false,
            allow_preempt: true,
        }
    }
}

pub(crate) struct AcquiredMember {
    pub index: usize,
    pub handle: ManagedProviderHandle,
    pub tier: CapacityTier,
    pub half_open: Option<HalfOpenGuard>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GroupSelectionFailure {
    Exhausted,
    NoCandidate,
    /// Every remaining candidate's input is in maintenance.
    Maintenance,
}

/// The member a recording reserved its slot for, `prefer` first when it uses the same input.
pub(crate) fn reserved_group_member(
    group: &FailoverGroupRecord,
    input_name: &str,
    prefer: Option<usize>,
    handle: ManagedProviderHandle,
) -> Option<AcquiredMember> {
    let uses_input = |index: &usize| group.members.get(*index).is_some_and(|m| m.input_name.as_ref() == input_name);
    let index = prefer.filter(uses_input).or_else(|| group.member_on(input_name))?;
    Some(AcquiredMember { index, handle, tier: CapacityTier::Free, half_open: None })
}

/// `failed` plus, for a recording, the members it must leave alone because their input has reached
/// its background limit or only has the slots reserved for viewers left.
pub(crate) fn excluded_members<'a>(
    app_state: &AppState,
    group: &FailoverGroupRecord,
    user: &ProxyUserCredentials,
    priority: i8,
    failed: &'a [usize],
) -> Cow<'a, [usize]> {
    if !user.is_recording_proxy_user() {
        return Cow::Borrowed(failed);
    }
    let config = app_state.app_config.config.load();
    let Some(recording) = config.recording() else { return Cow::Borrowed(failed) };
    let mut excluded = failed.to_vec();
    excluded.extend((0..group.members.len()).filter(|index| {
        let capacities = app_state.active_provider.provider_capacities_for_input(&group.members[*index].input_name);
        !failed.contains(index)
            && tuliprox_dvr::recording::recording_transfer::background_download_should_wait(
                priority,
                &capacities,
                recording,
            )
    }));
    Cow::Owned(excluded)
}

pub(crate) async fn acquire_group_member(
    app_state: &Arc<AppState>,
    req: GroupSelectionRequest<'_>,
) -> Result<AcquiredMember, GroupSelectionFailure> {
    acquire_group_member_inner(app_state, req, None::<fn(&Arc<AppState>)>).await
}

#[cfg(test)]
pub(crate) async fn acquire_group_member_with_race<F: FnOnce(&Arc<AppState>)>(
    app_state: &Arc<AppState>,
    req: GroupSelectionRequest<'_>,
    after_probe: F,
) -> Result<AcquiredMember, GroupSelectionFailure> {
    acquire_group_member_inner(app_state, req, Some(after_probe)).await
}

async fn acquire_group_member_inner<F: FnOnce(&Arc<AppState>)>(
    app_state: &Arc<AppState>,
    req: GroupSelectionRequest<'_>,
    after_probe: Option<F>,
) -> Result<AcquiredMember, GroupSelectionFailure> {
    let budget_secs = req.start.timeout_secs;
    if budget_secs > 0 {
        match tokio::time::timeout(Duration::from_secs(budget_secs), select_member_loop(app_state, req, after_probe))
            .await
        {
            Ok(result) => result,
            Err(_) => Err(GroupSelectionFailure::Exhausted),
        }
    } else {
        select_member_loop(app_state, req, after_probe).await
    }
}

fn check_member_circuit(
    app_state: &Arc<AppState>,
    req: &GroupSelectionRequest<'_>,
    cand_idx: usize,
    first_remaining_idx: usize,
    all_circuits_open: bool,
) -> (bool, Option<HalfOpenGuard>) {
    let key = member_key(&req.group.members[cand_idx]);
    let admission = app_state.member_health.admit(&key, std::time::Instant::now());
    match admission {
        CircuitAdmission::Closed => (true, None),
        CircuitAdmission::HalfOpen(guard) => (true, Some(guard)),
        CircuitAdmission::Open => {
            ((all_circuits_open && cand_idx == first_remaining_idx) || req.only == Some(cand_idx), None)
        }
    }
}

fn select_tier_candidates<F>(
    app_state: &Arc<AppState>,
    req: &GroupSelectionRequest<'_>,
    remaining: &mut Vec<RankedCandidate>,
    probed_tiers: &mut Vec<(usize, CapacityTier)>,
    all_circuits_open: bool,
    filter_tier: F,
    probe_tier: &dyn Fn(usize) -> CapacityTier,
) -> Option<AcquiredMember>
where
    F: Fn(CapacityTier) -> Option<bool>,
{
    loop {
        let candidate = probed_tiers
            .iter()
            .copied()
            .find_map(|(idx, tier)| filter_tier(tier).map(|allow_grace| (idx, tier, allow_grace)));

        let Some((cand_idx, tier, allow_grace)) = candidate else {
            break;
        };

        let (can_try, half_open_guard) =
            check_member_circuit(app_state, req, cand_idx, remaining[0].index, all_circuits_open);
        if !can_try {
            remaining.retain(|c| c.index != cand_idx);
            probed_tiers.retain(|(idx, _)| *idx != cand_idx);
            continue;
        }

        let handle_opt = app_state.active_provider.try_acquire_connection_no_preempt(
            &req.group.members[cand_idx].input_name,
            allow_grace,
            req.addr,
            req.priority,
            req.kind,
            req.lease,
        );

        if let Some(handle) = handle_opt {
            return Some(AcquiredMember {
                index: cand_idx,
                handle: ManagedProviderHandle::new(Arc::clone(&app_state.active_provider), handle),
                tier,
                half_open: half_open_guard,
            });
        }

        remaining.retain(|c| c.index != cand_idx);
        *probed_tiers = remaining.iter().map(|c| (c.index, probe_tier(c.index))).collect();
    }
    None
}

async fn try_acquire_preempt(
    app_state: &Arc<AppState>,
    req: &GroupSelectionRequest<'_>,
    remaining: &[RankedCandidate],
    all_circuits_open: bool,
) -> Option<AcquiredMember> {
    for c in remaining {
        let (can_try, half_open_guard) =
            check_member_circuit(app_state, req, c.index, remaining[0].index, all_circuits_open);
        if !can_try {
            continue;
        }

        let handle_opt = app_state
            .active_provider
            .acquire_connection_with_lease_for_session_await(
                &req.group.members[c.index].input_name,
                req.addr,
                req.allow_provider_grace,
                req.priority,
                req.kind,
                req.lease,
            )
            .await;

        if let Some(handle) = handle_opt {
            return Some(AcquiredMember {
                index: c.index,
                handle: ManagedProviderHandle::new(Arc::clone(&app_state.active_provider), handle),
                tier: CapacityTier::Preempt,
                half_open: half_open_guard,
            });
        }

        break;
    }
    None
}

async fn select_member_loop<F: FnOnce(&Arc<AppState>)>(
    app_state: &Arc<AppState>,
    req: GroupSelectionRequest<'_>,
    after_probe: Option<F>,
) -> Result<AcquiredMember, GroupSelectionFailure> {
    let now = std::time::Instant::now();
    let order_positions = effective_group_positions(app_state, req.target_name, req.group);
    let mut ranked = rank_members(
        req.target_name,
        &req.group.members,
        &order_positions,
        req.policy,
        &app_state.member_health,
        &req.mode,
        now,
    );

    ranked.retain(|c| !req.exclude.contains(&c.index));
    if let Some(only) = req.only {
        ranked.retain(|c| c.index == only);
    }
    if ranked.is_empty() {
        return Err(GroupSelectionFailure::NoCandidate);
    }
    if !req.bypass_maintenance {
        ranked.retain(|c| !app_state.maintenance.is_in_maintenance(&req.group.members[c.index].input_name));
        if ranked.is_empty() {
            return Err(GroupSelectionFailure::Maintenance);
        }
    }

    ranked.sort_by_key(|c| req.demoted_inputs.contains(&req.group.members[c.index].input_name));

    if let Some(prefer_idx) = req.prefer {
        if let Some(pos) = ranked.iter().position(|c| c.index == prefer_idx) {
            let cand = ranked.remove(pos);
            ranked.insert(0, cand);
        }
    }

    let all_circuits_open = ranked.iter().all(|c| {
        let key = member_key(&req.group.members[c.index]);
        matches!(app_state.member_health.circuit_view(&key, now), CircuitView::Open { remaining } if remaining > Duration::ZERO)
    });

    let own_releasing = app_state.active_users.pending_release_allocations(req.username).await;

    let probe_tier = |index: usize| {
        app_state.active_provider.capacity_probe(
            &req.group.members[index].input_name,
            req.priority,
            req.kind,
            req.lease.map(|l| l.provider_owner()),
            &own_releasing,
        )
    };

    let mut remaining = ranked;
    let mut probed_tiers: Vec<(usize, CapacityTier)> =
        remaining.iter().map(|c| (c.index, probe_tier(c.index))).collect();

    if let Some(hook) = after_probe {
        hook(app_state);
    }

    // Tier 1: Free ∪ OwnRelease
    // The own slot being released is reused through grace, unless grace is not allowed at all.
    let own_release_grace = req.allow_provider_grace;
    let tier1_match = |tier| match tier {
        CapacityTier::OwnRelease => Some(own_release_grace),
        CapacityTier::Free => Some(false),
        _ => None,
    };
    if let Some(acquired) = select_tier_candidates(
        app_state,
        &req,
        &mut remaining,
        &mut probed_tiers,
        all_circuits_open,
        tier1_match,
        &probe_tier,
    ) {
        return Ok(acquired);
    }

    // Tier 2: Grace (only if allow_provider_grace)
    if req.allow_provider_grace {
        let tier2_match = |tier| match tier {
            CapacityTier::Grace => Some(true),
            CapacityTier::Free => Some(false),
            _ => None,
        };
        if let Some(acquired) = select_tier_candidates(
            app_state,
            &req,
            &mut remaining,
            &mut probed_tiers,
            all_circuits_open,
            tier2_match,
            &probe_tier,
        ) {
            return Ok(acquired);
        }
    }

    // Tier 3: Preempt on the best-ranked candidate
    if !req.allow_preempt {
        return Err(GroupSelectionFailure::Exhausted);
    }
    if let Some(acquired) = try_acquire_preempt(app_state, &req, &remaining, all_circuits_open).await {
        return Ok(acquired);
    }

    Err(GroupSelectionFailure::Exhausted)
}

pub(crate) async fn resolve_hls_group_entry(
    app_state: &Arc<AppState>,
    group: Arc<FailoverGroupRecord>,
    req: GroupSelectionRequest<'_>,
) -> Result<ResolvedGroupPlayback, GroupSelectionFailure> {
    resolve_hls_group_entry_with_probe(
        app_state,
        group,
        req,
        None::<fn(&ResolvedGroupPlayback, tokio::time::Instant) -> std::future::Ready<Result<(), FailureClass>>>,
    )
    .await
    .map(|(resolved, _)| resolved)
}

pub(crate) async fn resolve_hls_group_entry_with_probe<T, F, Fut>(
    app_state: &Arc<AppState>,
    group: Arc<FailoverGroupRecord>,
    req: GroupSelectionRequest<'_>,
    mut probe: Option<F>,
) -> Result<(ResolvedGroupPlayback, Option<T>), GroupSelectionFailure>
where
    F: FnMut(&ResolvedGroupPlayback, tokio::time::Instant) -> Fut,
    Fut: Future<Output = Result<T, FailureClass>>,
{
    let started = tokio::time::Instant::now();
    let attempt_budget = Duration::from_millis(app_state.hls.proxy.origin_manifest_timeout_ms().max(1));
    let total_deadline = (req.start.timeout_secs != 0).then(|| started + Duration::from_secs(req.start.timeout_secs));
    let mut exclude: Vec<usize> = req.exclude.to_vec();
    let demoted_inputs: Vec<Arc<str>> = req.demoted_inputs.to_vec();

    for attempt in 0..req.start.max_attempts.max(1) {
        if total_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            break;
        }

        let selection = GroupSelectionRequest {
            mode: req.mode.clone(),
            exclude: &exclude,
            demoted_inputs: &demoted_inputs,
            prefer: if attempt == 0 { req.prefer } else { None },
            ..req
        };

        let selecting = acquire_group_member(app_state, selection);
        let mut acquired = if let Some(deadline) = total_deadline {
            match tokio::time::timeout_at(deadline, selecting).await {
                Ok(Ok(acquired)) => acquired,
                Ok(Err(err)) => return Err(err),
                Err(_) => return Err(GroupSelectionFailure::Exhausted),
            }
        } else {
            selecting.await?
        };

        let member = group.members[acquired.index].clone();
        let Some(member_input) = app_state.app_config.get_input_by_name(&member.input_name) else {
            record_member_failure(&app_state.member_health, &member, acquired.half_open.take(), FailureClass::Stream);
            drop(acquired.handle);
            exclude.push(acquired.index);
            continue;
        };

        let stream_url = Arc::clone(&member.url);
        let mut resolved = ResolvedGroupPlayback { acquired, member, input: member_input, stream_url };

        let Some(probe_fn) = probe.as_mut() else {
            return Ok((resolved, None));
        };

        let attempt_deadline = total_deadline.map_or_else(
            || tokio::time::Instant::now() + attempt_budget,
            |d| d.min(tokio::time::Instant::now() + attempt_budget),
        );
        match probe_fn(&resolved, attempt_deadline).await {
            Ok(result) => {
                record_member_success(&app_state.member_health, &resolved.member, resolved.acquired.half_open.take());
                return Ok((resolved, Some(result)));
            }
            Err(class) => {
                record_member_failure(
                    &app_state.member_health,
                    &resolved.member,
                    resolved.acquired.half_open.take(),
                    class,
                );
                drop(resolved.acquired.handle);
                exclude.push(resolved.acquired.index);
            }
        }
    }

    Err(GroupSelectionFailure::Exhausted)
}

pub(crate) fn record_member_failure(
    health: &MemberHealthIndex,
    member: &GroupMember,
    guard: Option<HalfOpenGuard>,
    class: FailureClass,
) {
    let now = std::time::Instant::now();
    match guard {
        Some(guard) => health.record_classified_failure_with(guard, class, now),
        None => health.record_classified_failure(&member_key(member), class, now),
    }
}

pub(crate) fn record_member_success(health: &MemberHealthIndex, member: &GroupMember, guard: Option<HalfOpenGuard>) {
    match guard {
        Some(guard) => health.record_success_with(guard),
        None => health.record_success(&member_key(member)),
    }
}

/// Effective member positions of `group` under the applied failover config of `target_name`.
/// Empty when the config holds no order for the group; ranking then falls back to the stored index.
/// The stored record and the published playlist item stay unchanged until the next playlist update.
pub(crate) fn effective_group_positions(
    app_state: &AppState,
    target_name: &str,
    group: &FailoverGroupRecord,
) -> Vec<usize> {
    let Some(section) = app_state.app_config.failover_section(target_name) else {
        return Vec::new();
    };
    let selectors: &[MemberSelectorDto] = match group.origin {
        FailoverGroupOrigin::Manual => section
            .overrides
            .groups
            .iter()
            .find(|candidate| candidate.id == group.key.as_ref())
            .map_or(&[], |candidate| candidate.members.as_slice()),
        FailoverGroupOrigin::Auto | FailoverGroupOrigin::AutoEdited => section
            .overrides
            .auto_overrides
            .iter()
            .find(|candidate| candidate.auto_key == group.key.as_ref())
            .map_or(&[], |candidate| candidate.order.as_slice()),
    };
    if selectors.is_empty() {
        return Vec::new();
    }
    effective_order_positions(&group.members, selectors, group.origin)
}

/// Selection settings of `target`, defaults when the target has no `failover_groups` block.
/// The `config.yml` failover group settings with the overrides of `target`.
pub(crate) fn group_playback_settings(app_state: &AppState, target: &ConfigTarget) -> FailoverGroupPlayback {
    let target_cfg = target.options.as_ref().and_then(|options| options.failover_groups.as_ref());
    app_state.app_config.config.load().failover_groups.playback(target_cfg)
}

/// Member indices ordered for archive playback (best first), capped by target's max start attempts.
/// Members in maintenance are left out. When no other member has the archive, the best one stays and
/// answers with the maintenance stream.
pub(crate) fn archive_member_order(
    app_state: &AppState,
    target: &ConfigTarget,
    group: &FailoverGroupRecord,
    start_ts: i64,
    bypass_maintenance: bool,
) -> Vec<usize> {
    let now_ts = chrono::Utc::now().timestamp();
    let order_positions = effective_group_positions(app_state, target.name.as_str(), group);
    let ranked = rank_members(
        target.name.as_str(),
        &group.members,
        &order_positions,
        group.policy,
        &app_state.member_health,
        &SelectionMode::Archive { start_ts, now_ts },
        std::time::Instant::now(),
    );
    let playback = group_playback_settings(app_state, target);
    let max_attempts = playback.start.max_attempts.max(1) as usize;
    let ranked: Vec<usize> = ranked.into_iter().map(|c| c.index).collect();
    if bypass_maintenance {
        return ranked.into_iter().take(max_attempts).collect();
    }
    let available: Vec<usize> = ranked
        .iter()
        .copied()
        .filter(|index| !app_state.maintenance.is_in_maintenance(&group.members[*index].input_name))
        .take(max_attempts)
        .collect();
    if available.is_empty() {
        ranked.into_iter().take(1).collect()
    } else {
        available
    }
}

/// First member whose input is configured, with its URL; it stands in for the group until a
/// member is selected.
pub(crate) fn group_representative<'a>(
    app_state: &AppState,
    group: &'a FailoverGroupRecord,
) -> Option<(Arc<ConfigInput>, &'a str)> {
    group.members.iter().find_map(|member| {
        app_state.app_config.get_input_by_name(&member.input_name).map(|input| (input, member.url.as_ref()))
    })
}

/// The client channel of a group playback carrying the identity of `member`.
/// A non-empty base title stays the group channel title; an empty one falls back to the
/// first stored member, not to `member`.
pub(crate) fn member_stream_channel(
    base: &StreamChannel,
    group: &FailoverGroupRecord,
    member: &GroupMember,
) -> StreamChannel {
    let mut channel = base.clone();
    channel.virtual_id = member.member_vid.get();
    channel.group_virtual_id = Some(group.group_vid.get());
    channel.input_name = Arc::clone(&member.input_name);
    channel.item_type = member.item_type;
    channel.cluster = member.cluster;
    if channel.title.is_empty() {
        channel.title =
            group.members.first().map_or_else(|| Arc::clone(&member.title), |first| Arc::clone(&first.title));
    }
    channel.url = Arc::clone(&member.url);
    channel.provider_id = member.provider_id;
    channel
}

/// Channel for the provider open of `member`: the member title goes to the provider-open
/// failure history row, while the returned group channel keeps the group title.
pub(crate) fn member_open_channel(channel: &StreamChannel, member: &GroupMember) -> StreamChannel {
    let mut open_channel = channel.clone();
    open_channel.title = Arc::clone(&member.title);
    open_channel
}

fn member_clip_channel(channel: &StreamChannel, member: &GroupMember) -> StreamChannel {
    let mut clip_channel = member_open_channel(channel, member);
    clip_channel.group = member.group.as_ref().map_or_else(|| Arc::from(""), Arc::clone);
    clip_channel.epg_channel_id.clone_from(&member.epg_channel_id);
    clip_channel.upstream_user_agent.clone_from(&member.upstream_user_agent);
    clip_channel
}

pub(crate) const PROBE_MIN_BYTES: usize = 3 * tuliprox_mpegts::packet::TS_PACKET_SIZE;
const PROBE_MAX_EMPTY_CHUNKS: u32 = 32;
/// Upper bound for the provider response of one member; the start budget can only shorten it.
pub(crate) const PROVIDER_OPEN_TIMEOUT: Duration = Duration::from_secs(4);
/// Upper bound for the first bytes of one member; the start budget can only shorten it.
pub(crate) const PROBE_FIRST_BYTES_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbedPayload {
    Ts,
    Playlist,
}

fn starts_with_playlist_tag(head: &[u8]) -> bool {
    let head = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    let start = head.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(head.len());
    head[start..].starts_with(b"#EXTM3U")
}

/// Reads the head of a member body until it shows MPEG-TS sync or an HLS/DASH playlist, bounded by
/// `deadline`. Returns the body with the read chunks put back in front.
pub(crate) async fn probe_member_payload(
    mut stream: BoxedProviderStream,
    adaptive_hint: bool,
    deadline: tokio::time::Instant,
) -> Result<(BoxedProviderStream, ProbedPayload), ()> {
    if adaptive_hint {
        return Ok((stream, ProbedPayload::Playlist));
    }
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut head: Vec<u8> = Vec::with_capacity(PROBE_MIN_BYTES);
    let mut empty_chunks = 0u32;
    while head.len() < PROBE_MIN_BYTES {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) if chunk.is_empty() => {
                empty_chunks += 1;
                if empty_chunks > PROBE_MAX_EMPTY_CHUNKS {
                    return Err(());
                }
            }
            Ok(Some(Ok(chunk))) => {
                let take = chunk.len().min(PROBE_MIN_BYTES - head.len());
                head.extend_from_slice(&chunk[..take]);
                chunks.push(chunk);
            }
            Ok(None) => break,
            Ok(Some(Err(_))) | Err(_) => return Err(()),
        }
    }
    let payload = if starts_with_playlist_tag(&head) {
        ProbedPayload::Playlist
    } else if tuliprox_mpegts::packet::ts_sync_offset(&head)
        .is_some_and(|offset| head.len() > offset + tuliprox_mpegts::packet::TS_PACKET_SIZE)
    {
        // Two sync bytes one packet apart: a single 0x47 in a short text body proves nothing.
        ProbedPayload::Ts
    } else {
        return Err(());
    };
    let stream = if chunks.is_empty() { stream } else { PrefixedStream::new(chunks, stream).boxed() };
    Ok((stream, payload))
}

/// A provider body with the chunks a probe already read put back in front.
pub(crate) struct PrefixedStream {
    head: VecDeque<Bytes>,
    inner: BoxedProviderStream,
}

impl PrefixedStream {
    pub(crate) fn new(head: Vec<Bytes>, inner: BoxedProviderStream) -> Self { Self { head: head.into(), inner } }
}

impl futures::Stream for PrefixedStream {
    type Item = Result<Bytes, StreamError>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.head.pop_front() {
            Some(chunk) => std::task::Poll::Ready(Some(Ok(chunk))),
            None => this.inner.as_mut().poll_next(cx),
        }
    }
}

/// Waits until `has_capacity` holds or `deadline` passes, re-checking on every `notify` wake-up
/// instead of polling.
pub(crate) async fn wait_for_capacity<F, Fut>(
    notify: &Notify,
    deadline: tokio::time::Instant,
    mut has_capacity: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if has_capacity().await {
            return true;
        }
        tokio::select! {
            () = notified => {}
            () = tokio::time::sleep_until(deadline) => return has_capacity().await,
        }
    }
}

/// Waits until `user` is below its connection limit or `deadline` passes.
pub(crate) async fn wait_for_user_capacity(
    app_state: &AppState,
    user: &ProxyUserCredentials,
    deadline: tokio::time::Instant,
) -> bool {
    let notify = app_state.connection_manager.capacity_notified();
    wait_for_capacity(&notify, deadline, || async {
        app_state.active_users.user_connections(&user.username).await < user.max_connections
    })
    .await
}

pub(crate) struct GroupOpenRequest<'a> {
    pub app_state: &'a Arc<AppState>,
    pub user: &'a ProxyUserCredentials,
    pub fingerprint: &'a Fingerprint,
    pub req_headers: &'a HeaderMap,
    pub group: &'a FailoverGroupRecord,
    pub base_channel: &'a StreamChannel,
    pub stream_options: &'a StreamOptions,
    pub share_stream: bool,
    pub connection_permission: UserConnectionPermission,
    pub connection_kind: ConnectionKind,
    pub priority: i8,
    pub session_token: &'a str,
    pub is_reopen: bool,
    pub deadline: tokio::time::Instant,
}

pub(crate) struct OpenedGroupMember {
    pub index: usize,
    pub tier: CapacityTier,
    pub member: GroupMember,
    pub input: Arc<ConfigInput>,
    pub url: Arc<str>,
    pub channel: StreamChannel,
    /// `details.stream` carries the probed head in front of the provider body.
    pub details: StreamDetails,
    pub payload: ProbedPayload,
}

pub(crate) struct MemberOpenFailure {
    pub index: usize,
    pub input_name: Arc<str>,
    pub class: FailureClass,
}

fn is_adaptive_content_type(details: &StreamDetails) -> bool {
    details.stream_info.as_ref().is_some_and(|(headers, _, _, _)| {
        headers.iter().any(|(name, value)| {
            name.as_str().eq_ignore_ascii_case("content-type") && {
                let value = value.to_ascii_lowercase();
                value.contains("mpegurl") || value.contains("dash+xml")
            }
        })
    })
}

fn clip_payload_for_member(
    item_type: PlaylistItemType,
    payload: ProbedPayload,
    headers: &[(String, String)],
) -> ClipPayload {
    match payload {
        ProbedPayload::Ts => ClipPayload::Ts,
        ProbedPayload::Playlist => {
            let is_dash = item_type == PlaylistItemType::LiveDash
                || (item_type != PlaylistItemType::LiveHls
                    && headers.iter().any(|(name, value)| {
                        name.eq_ignore_ascii_case("content-type") && {
                            let lower = value.to_ascii_lowercase();
                            lower.contains("dash+xml") && !lower.contains("mpegurl")
                        }
                    }));
            if is_dash {
                ClipPayload::Other
            } else {
                ClipPayload::Hls
            }
        }
    }
}

/// A group member reads its URLs from the input's own playlist. A Stalker link belongs to one account,
/// so an empty link or a link owned by another account must be resolved for `allocated`.
pub(crate) fn member_needs_stalker_resolution(input: &ConfigInput, stored_url: &str, allocated: &str) -> bool {
    input.input_type.is_stalker()
        && (stored_url.is_empty() || !accepts_requested_stream_url(input, None, None, false, allocated))
}

/// The URL to request for `member`: a Stalker member gets a link of the account that holds the lease.
pub(crate) async fn member_playback_url(
    app_state: &Arc<AppState>,
    input: &Arc<ConfigInput>,
    member: &GroupMember,
    allocated: &Arc<str>,
) -> Option<Arc<str>> {
    if !member_needs_stalker_resolution(input, &member.url, allocated) {
        return Some(Arc::clone(&member.url));
    }
    resolve_stalker_stream_for_account(
        app_state,
        input,
        allocated,
        member.provider_id,
        stalker_stream_kind(member.cluster, member.item_type),
        false,
    )
    .await
    .map(|(_, url)| Arc::<str>::from(url))
}

/// A fresh Stalker link for `member` after the portal rejected the cached one. The refresh waits on
/// the account lock and the portal, so it must not outlive the open budget.
async fn fresh_stalker_link(
    app_state: &Arc<AppState>,
    input: &ConfigInput,
    member: &GroupMember,
    allocated: &Arc<str>,
    deadline: tokio::time::Instant,
) -> Option<(Arc<str>, String)> {
    let kind = stalker_stream_kind(member.cluster, member.item_type);
    let refresh = resolve_stalker_stream_for_account(app_state, input, allocated, member.provider_id, kind, true);
    tokio::time::timeout_at(deadline, refresh).await.ok().flatten()
}

/// Why an open produced no usable provider body, `None` when it did. A custom video in place of
/// the body counts as a failure.
pub(crate) fn open_failure_class(details: &StreamDetails) -> Option<FailureClass> {
    let exhausted_class = || {
        if details.custom_reason == Some(ProviderStreamCustomReason::ProviderExhausted) {
            FailureClass::Capacity
        } else {
            FailureClass::Stream
        }
    };
    match &details.stream_info {
        Some((_, _, _, Some(_))) => Some(exhausted_class()),
        _ if details.stream.is_some() => None,
        Some((_, status, _, None)) => Some(FailureClass::from_status(*status)),
        None => Some(exhausted_class()),
    }
}

/// One provider open for `member` at `url`, bounded by `deadline`. Without `preacquired` the open
/// acquires exactly `allocated`; that is the retry after a rejected Stalker link.
#[allow(clippy::too_many_arguments)]
async fn open_member_details(
    req: &GroupOpenRequest<'_>,
    input: &Arc<ConfigInput>,
    member: &GroupMember,
    channel: &StreamChannel,
    url: &str,
    allocated: &Arc<str>,
    preacquired: Option<ManagedProviderHandle>,
    deadline: tokio::time::Instant,
) -> Result<StreamDetails, FailureClass> {
    let content_representation = if member.item_type == PlaylistItemType::Catchup {
        crate::api::model::ProviderContentRepresentationMode::Identity
    } else {
        crate::api::model::ProviderContentRepresentationMode::PreserveOrigin
    };
    // A Stalker link was resolved for the account holding the lease, so it is the requested URL. Any
    // other stored URL is reused only by the input's own account; another account maps or rejects it.
    let accept_requested_stream_url = input.input_type.is_stalker() || allocated == &input.name;
    let (force_provider, allow_forced_provider_fallback) =
        if preacquired.is_none() { (Some(Arc::clone(allocated)), false) } else { (None, true) };
    let opened = tokio::time::timeout_at(
        deadline,
        create_stream_response_details(
            req.app_state,
            req.stream_options,
            url,
            &req.user.username,
            req.fingerprint,
            req.req_headers,
            input,
            channel,
            member.item_type,
            content_representation,
            req.share_stream,
            req.connection_permission,
            force_provider.as_ref(),
            None,
            allow_forced_provider_fallback,
            true,
            VirtualId::new(member.member_vid.get()),
            req.priority,
            req.connection_kind,
            req.is_reopen,
            Some(req.session_token),
            None,
            accept_requested_stream_url,
            None,
            None,
            None,
            preacquired,
        ),
    )
    .await;
    match opened {
        Ok(Ok(details)) => Ok(details),
        Ok(Err(_)) => Err(FailureClass::Stream),
        // The dropped open released the provider slot it held.
        Err(_) => Err(FailureClass::Transport),
    }
}

/// Opens the acquired member: input lookup, Stalker link, provider open, custom-video and status
/// classification, payload probe. Records the outcome in the health index; on failure the provider
/// slot is released.
pub(crate) async fn open_group_member(
    req: &GroupOpenRequest<'_>,
    acquired: AcquiredMember,
) -> Result<OpenedGroupMember, MemberOpenFailure> {
    let app_state = req.app_state;
    let AcquiredMember { index, handle, tier, half_open } = acquired;
    let member = req.group.members[index].clone();
    let fail = |class: FailureClass, guard: Option<HalfOpenGuard>| {
        record_member_failure(&app_state.member_health, &member, guard, class);
        MemberOpenFailure { index, input_name: Arc::clone(&member.input_name), class }
    };

    let Some(input) = app_state.app_config.get_input_by_name(&member.input_name) else {
        drop(handle);
        return Err(fail(FailureClass::Stream, half_open));
    };
    let input = if req.user.is_recording_proxy_user() {
        super::auth::with_recording_headers(&app_state.app_config, input)
    } else {
        input
    };
    let channel = member_stream_channel(req.base_channel, req.group, &member);
    let open_channel = member_open_channel(&channel, &member);
    // Group selection acquired a slot of one account of the member's input lineup.
    let allocated = handle
        .handle()
        .and_then(|handle| handle.allocation.get_provider_name())
        .unwrap_or_else(|| Arc::clone(&member.input_name));

    // Neither the Stalker link nor the provider response may outlive the budget: a provider that
    // accepts the connection and never answers must not hold the start or the switch.
    let open_deadline = req.deadline.min(tokio::time::Instant::now() + PROVIDER_OPEN_TIMEOUT);
    let Ok(Some(mut url)) =
        tokio::time::timeout_at(open_deadline, member_playback_url(req.app_state, &input, &member, &allocated)).await
    else {
        drop(handle);
        return Err(fail(FailureClass::Transport, half_open));
    };

    let mut details = match open_member_details(
        req,
        &input,
        &member,
        &open_channel,
        url.as_ref(),
        &allocated,
        Some(handle),
        open_deadline,
    )
    .await
    {
        Ok(details) => details,
        Err(class) => return Err(fail(class, half_open)),
    };

    // A portal that rejects the cached Stalker link gets one fresh link for the same account, like
    // single-channel playback; only a second failure declares the member failed.
    if input.input_type.is_stalker() {
        let status = details.stream_info.as_ref().map(|(_, status, _, _)| *status);
        if should_refresh_stalker_playback(input.input_type, true, status) {
            let fresh = fresh_stalker_link(app_state, &input, &member, &allocated, open_deadline).await;
            if let Some((_, fresh)) = fresh.filter(|(_, fresh)| fresh.as_str() != url.as_ref()) {
                match open_member_details(req, &input, &member, &open_channel, &fresh, &allocated, None, open_deadline)
                    .await
                {
                    Ok(retried) => {
                        details = retried;
                        url = Arc::from(fresh);
                    }
                    Err(class) => return Err(fail(class, half_open)),
                }
            }
        }
    }

    let release =
        |details: StreamDetails| app_state.connection_manager.release_managed_provider_handle(details.provider_handle);
    if let Some(class) = open_failure_class(&details) {
        release(details);
        return Err(fail(class, half_open));
    }
    let Some(provider_stream) = details.stream.take() else {
        release(details);
        return Err(fail(FailureClass::Stream, half_open));
    };

    let adaptive_hint = member.item_type.is_live_adaptive() || is_adaptive_content_type(&details);
    let probe_deadline = req.deadline.min(tokio::time::Instant::now() + PROBE_FIRST_BYTES_TIMEOUT);
    let Ok((provider_stream, payload)) = probe_member_payload(provider_stream, adaptive_hint, probe_deadline).await
    else {
        release(details);
        return Err(fail(FailureClass::Stream, half_open));
    };
    // Consume unfiltered headers here so they never persist on StreamDetails or reach clients.
    let raw_headers = details.raw_response_headers.take();
    let matched_clip = member.item_type == PlaylistItemType::Live
        && input.clip_detection.as_ref().is_some_and(|cfg| {
            let filtered_headers = details.stream_info.as_ref().map_or(&[][..], |(headers, ..)| headers.as_slice());
            let eval_headers = raw_headers.as_deref().unwrap_or(filtered_headers);
            let clip_channel = member_clip_channel(&open_channel, &member);
            let clip_payload = clip_payload_for_member(member.item_type, payload, eval_headers);
            is_clip(&cfg.rules, &clip_channel, eval_headers, clip_payload)
        });
    if matched_clip {
        drop(provider_stream);
        release(details);
        return Err(fail(FailureClass::Stream, half_open));
    }
    details.stream = Some(provider_stream);
    record_member_success(&app_state.member_health, &member, half_open);
    Ok(OpenedGroupMember { index, tier, member, input, url, channel, details, payload })
}

/// Returns the playlist item that the content filter must judge for the given stream target.
///
/// When the target is a failover group member, the filter judges the playlist entry of the
/// parent group (`group.group_vid`) rather than the synthesized member item. If that entry cannot
/// be loaded, returns `None` so the caller can reject the request identically to a filtered item.
/// For group and single-item targets, returns the requested item unmodified.
pub(crate) async fn content_filter_item_for_resolved_target<'a, T, F, Fut>(
    resolved_target: &ResolvedStreamTarget,
    requested_item: &'a T,
    load_group_entry: F,
) -> Option<Cow<'a, T>>
where
    T: Clone,
    F: FnOnce(u32) -> Fut,
    Fut: Future<Output = Result<T, std::io::Error>>,
{
    match resolved_target {
        ResolvedStreamTarget::Member { group, .. } => match load_group_entry(group.group_vid.get()).await {
            Ok(group_item) => Some(Cow::Owned(group_item)),
            Err(_) => None,
        },
        ResolvedStreamTarget::Group(_) | ResolvedStreamTarget::Item => Some(Cow::Borrowed(requested_item)),
    }
}

pub(crate) async fn content_filter_item_for_xtream<'a>(
    resolved_target: &ResolvedStreamTarget,
    requested_item: &'a XtreamPlaylistItem,
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
    cluster: Option<XtreamCluster>,
) -> Option<Cow<'a, XtreamPlaylistItem>> {
    content_filter_item_for_resolved_target(resolved_target, requested_item, |group_vid| {
        xtream_get_item_for_stream_id(group_vid, app_config, playlists, target, cluster)
    })
    .await
}

pub(crate) async fn content_filter_item_for_m3u<'a>(
    resolved_target: &ResolvedStreamTarget,
    requested_item: &'a M3uPlaylistItem,
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
) -> Option<Cow<'a, M3uPlaylistItem>> {
    content_filter_item_for_resolved_target(resolved_target, requested_item, |group_vid| {
        m3u_get_item_for_stream_id(group_vid, app_config.as_ref(), playlists, target)
    })
    .await
}

pub(crate) async fn load_group_playlist_item(
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
    group_vid: u32,
) -> Option<shared::model::PlaylistItem> {
    tuliprox_repository::load_target_playlist_item(group_vid, app_config, playlists, target, None)
        .await
        .map(|i| i.to_playlist_item())
}
