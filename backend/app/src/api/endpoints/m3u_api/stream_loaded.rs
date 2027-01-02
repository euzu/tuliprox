use super::{effective_playback_extension, m3u_stream_session_key};
use crate::{
    api::{
        api_utils::{
            admission_failure_response, blocks_new_playback, evaluate_free_join,
            failover_group::{effective_client_ip, resolve_playback_source},
            force_provider_stream_response, get_session_reservation_ttl_secs, is_running_playback,
            is_seekable_media_request, is_session_based_playback, is_stream_share_enabled,
            local_stream_response_guarded, maintenance_rejection_response, radio_head_response, radio_station_id_for,
            radio_station_request_valid, radio_stream_response_guarded, redirect_response, reentry_suppressed_response,
            resolve_attempt_identity, resolve_guarded_admission, resolve_initial_stalker_playback_url,
            resolve_playback_request_admission_with_playback_id, should_allow_exhausted_shared_reconnect,
            sticky_playback_context, stream_response_with_provider_handle, tv_channel_id_for, tv_entry_head_response,
            tv_stream_response_guarded, EvictionReentryGuard, ForceStreamRequestContext, PlaybackRequestClass,
            PlaybackSource, ProviderStreamRequest, RedirectParams, StreamPlaybackOutcome,
        },
        endpoints::{
            hls_api::{
                build_virtual_hls_entry_path, handle_hls_stream_request, hls_admission_failure_manifest_response,
                hls_custom_video_manifest_response, m3u_archive_epg_reference_ts, user_allows_entry_filter,
                user_allows_entry_output, HlsEntryOutputScope, HlsEntryStreamContext, HlsRequestStage,
                HlsStreamRequest,
            },
            xtream_api::ApiStreamContext,
        },
        model::{
            create_custom_video_stream_response, AppState, ConnectionKind, CustomVideoStreamType, GraceMode,
            ProviderContentRepresentationMode, UserSession,
        },
    },
    auth::Fingerprint,
    model::{ConfigInput, ConfigTarget, ProxyUserCredentials},
    utils::debug_if_enabled,
};
use axum::response::IntoResponse;
use log::{debug, error};
use shared::{
    defaults::HLS_EXT,
    model::{
        ConnectFailureReason, M3uPlaylistItem, PlaylistEntry, PlaylistItemType, StreamChannel, TargetType,
        UserConnectionPermission,
    },
    utils::sanitize_sensitive_info,
};
use std::sync::Arc;
use tuliprox_repository::target_stream_item::{classify_virtual_id, ResolvedStreamTarget};
use tuliprox_session::{failover_group::FailureClass, ResolvedIdentity};

struct M3uStreamLoadedCtx<'a> {
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    fingerprint: &'a Fingerprint,
    req_headers: &'a axum::http::HeaderMap,
    app_state: &'a Arc<AppState>,
    input: Arc<ConfigInput>,
    stream_ext: Option<&'a str>,
    archive_discriminator: Option<&'a str>,
    provider_allocation_id: Option<u64>,
    join_shared: bool,
    dedicated: bool,
    is_head: bool,
    attempt_identity: Option<&'a ResolvedIdentity>,
}

struct M3uAdmissionOutcome {
    connection_permission: UserConnectionPermission,
    connection_kind: ConnectionKind,
    allow_exhausted_shared_reconnect: bool,
    grace_mode: Option<GraceMode>,
    request_class: PlaybackRequestClass,
    may_free_join: bool,
}

type M3uStepResult<T> = Result<T, Box<StreamPlaybackOutcome>>;

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_m3u_stream_loaded_dedicated(
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    fingerprint: &Fingerprint,
    req_headers: &axum::http::HeaderMap,
    app_state: &Arc<AppState>,
    mut pli: M3uPlaylistItem,
    input: Arc<ConfigInput>,
    stream_ext: Option<&str>,
    archive_discriminator: Option<&str>,
    provider_allocation_id: Option<u64>,
    source: Option<PlaybackSource<'_>>,
    resolved_target: Option<ResolvedStreamTarget>,
    join_shared: bool,
    dedicated: bool,
    is_head: bool,
    attempt_identity: Option<&ResolvedIdentity>,
) -> StreamPlaybackOutcome {
    let target_name = &target.name;
    if !target.has_output(TargetType::M3u) {
        debug!("Target has no m3u playlist {target_name}");
        return StreamPlaybackOutcome::failure(
            axum::http::StatusCode::BAD_REQUEST.into_response(),
            FailureClass::Stream,
        );
    }

    let is_hls_manifest_request = effective_playback_extension(pli.item_type, &pli.url, stream_ext) == Some(HLS_EXT);
    let virtual_id = pli.virtual_id;
    let resolved_target = match resolved_target {
        Some(target) => target,
        None => classify_virtual_id(&app_state.app_config, &app_state.playlists, &target, virtual_id).await,
    };

    let ctx = M3uStreamLoadedCtx {
        user,
        target,
        fingerprint,
        req_headers,
        app_state,
        input,
        stream_ext,
        archive_discriminator,
        provider_allocation_id,
        join_shared,
        dedicated,
        is_head,
        attempt_identity,
    };

    if let Err(outcome) = validate_m3u_stream_access(&ctx, &pli, &resolved_target, is_hls_manifest_request).await {
        return *outcome;
    }

    let is_group = source
        .as_ref()
        .map_or_else(|| resolved_target.group().is_some(), |s| matches!(s, PlaybackSource::Group { .. }));

    if let Some(outcome) = try_special_m3u_stream(&ctx, &pli).await {
        return outcome;
    }

    if !is_group {
        if let Err(outcome) = resolve_stalker_url_for_m3u(&ctx, &mut pli).await {
            return *outcome;
        }
    }

    execute_m3u_provider_playback(&ctx, &pli, &resolved_target, source, is_group).await
}

async fn execute_m3u_provider_playback(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    resolved_target: &ResolvedStreamTarget,
    source: Option<PlaybackSource<'_>>,
    is_group: bool,
) -> StreamPlaybackOutcome {
    debug_if_enabled!("M3U playback for virtual_id={}, item_type={}", pli.virtual_id, pli.item_type);
    let effective_stream_ext = effective_playback_extension(pli.item_type, &pli.url, ctx.stream_ext);
    let extension = effective_stream_ext.unwrap_or_default();
    let session_vid = resolved_target.group().map_or(pli.virtual_id.get(), |g| g.group_vid.get());
    let identity =
        resolve_attempt_identity(ctx.app_state, &ctx.user, ctx.fingerprint, ctx.is_head, ctx.attempt_identity).await;
    let session_key = m3u_stream_session_key(
        &identity,
        ctx.fingerprint,
        &ctx.user.username,
        session_vid,
        pli,
        ctx.stream_ext,
        ctx.archive_discriminator,
    );
    let eviction_reentry_guard = if pli.item_type == PlaylistItemType::Catchup
        || !crate::api::api_utils::is_socket_bound_playback_session(pli.item_type, Some(extension))
    {
        EvictionReentryGuard::Session(&session_key)
    } else {
        EvictionReentryGuard::SocketPlayback { virtual_id: pli.virtual_id }
    };

    let (user_session, session_url) =
        match resolve_existing_m3u_session(ctx, pli, resolved_target, extension, &session_key).await {
            Ok(session) => session,
            Err(outcome) => return *outcome,
        };

    let admission = match resolve_m3u_admission(
        ctx,
        pli,
        resolved_target,
        user_session.as_ref(),
        session_url.as_ref(),
        effective_stream_ext,
        extension,
        &session_key,
        eviction_reentry_guard,
        is_group,
    )
    .await
    {
        Ok(admission) => admission,
        Err(outcome) => return *outcome,
    };

    if let Some(outcome) = maybe_redirect_m3u_stream(ctx, pli, effective_stream_ext).await {
        return outcome;
    }

    dispatch_m3u_stream(
        ctx,
        pli,
        resolved_target,
        user_session.as_ref(),
        &identity,
        &session_key,
        session_url.as_ref(),
        extension,
        source,
        admission,
    )
    .await
}

async fn resolve_stalker_url_for_m3u(ctx: &M3uStreamLoadedCtx<'_>, pli: &mut M3uPlaylistItem) -> M3uStepResult<()> {
    let cluster = pli.item_type.cluster();
    pli.url = match resolve_initial_stalker_playback_url(
        ctx.app_state,
        &ctx.input,
        &ctx.user,
        pli.get_provider_id().unwrap_or_default(),
        cluster,
        pli.item_type,
        &pli.url,
    )
    .await
    {
        Ok(url) => url,
        Err(err) => {
            error!("Failed to resolve initial Stalker playback URL: {}", sanitize_sensitive_info(&err.to_string()));
            return Err(Box::new(StreamPlaybackOutcome::failure(
                axum::http::StatusCode::BAD_GATEWAY.into_response(),
                FailureClass::Transport,
            )));
        }
    };
    Ok(())
}

async fn capacity_failure_outcome(
    ctx: &M3uStreamLoadedCtx<'_>,
    stream_channel: StreamChannel,
    provider: Arc<str>,
    reason: ConnectFailureReason,
    is_hls: bool,
) -> StreamPlaybackOutcome {
    let response = if is_hls {
        hls_admission_failure_manifest_response(
            ctx.app_state,
            ctx.fingerprint,
            &ctx.user,
            stream_channel,
            provider,
            ctx.req_headers,
            reason,
        )
        .await
    } else {
        admission_failure_response(
            ctx.app_state,
            ctx.fingerprint,
            &ctx.user,
            stream_channel,
            provider,
            ctx.req_headers,
            reason,
        )
    };
    StreamPlaybackOutcome::failure(response, FailureClass::Capacity)
}

async fn validate_m3u_stream_access(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    resolved_target: &ResolvedStreamTarget,
    is_hls_manifest_request: bool,
) -> M3uStepResult<()> {
    let output_allowed = user_allows_entry_output(&ctx.user, HlsEntryOutputScope::ItemType(pli.item_type))
        && if ctx.user.t_filter.is_none() {
            true
        } else {
            let filter_item = crate::api::api_utils::failover_group::content_filter_item_for_m3u(
                resolved_target,
                pli,
                &ctx.app_state.app_config,
                &ctx.app_state.playlists,
                &ctx.target,
            )
            .await;
            filter_item.as_ref().is_some_and(|item| user_allows_entry_filter(&ctx.user, item.as_ref()))
        };

    if !output_allowed {
        if is_hls_manifest_request {
            return Err(Box::new(StreamPlaybackOutcome::failure(
                hls_custom_video_manifest_response(
                    ctx.app_state,
                    &ctx.user,
                    CustomVideoStreamType::ChannelUnavailable,
                    axum::http::StatusCode::FORBIDDEN,
                )
                .await,
                FailureClass::Stream,
            )));
        }
        return Err(Box::new(StreamPlaybackOutcome::failure(
            create_custom_video_stream_response(
                &ctx.app_state.provider_stream_ctx(),
                &ctx.fingerprint.addr,
                CustomVideoStreamType::ChannelUnavailable,
            )
            .into_response(),
            FailureClass::Stream,
        )));
    }

    let check_vid = resolved_target.group().map_or(pli.virtual_id, |group| group.group_vid);
    if ctx.app_state.active_users.is_user_blocked_for_stream(&ctx.user.username, check_vid).await {
        return Err(Box::new(StreamPlaybackOutcome::failure(
            axum::http::StatusCode::BAD_REQUEST.into_response(),
            FailureClass::Stream,
        )));
    }

    if ctx.user.permission_denied(&ctx.app_state.app_config) {
        return Err(Box::new(
            capacity_failure_outcome(
                ctx,
                pli.to_stream_channel(ctx.target.id),
                pli.input_name.clone(),
                ConnectFailureReason::UserAccountExpired,
                is_hls_manifest_request,
            )
            .await,
        ));
    }

    Ok(())
}

struct GuardedM3uAdmission {
    playback_session_token: String,
    transition_guard: tokio::sync::OwnedMutexGuard<()>,
    permission: UserConnectionPermission,
    kind: ConnectionKind,
    grace_mode: Option<GraceMode>,
    request_class: PlaybackRequestClass,
}

async fn resolve_guarded_m3u_admission(
    ctx: &M3uStreamLoadedCtx<'_>,
    virtual_id: u32,
) -> M3uStepResult<GuardedM3uAdmission> {
    let identity =
        resolve_attempt_identity(ctx.app_state, &ctx.user, ctx.fingerprint, ctx.is_head, ctx.attempt_identity).await;
    let guarded =
        resolve_guarded_admission(ctx.app_state, &ctx.user, ctx.fingerprint, &identity, virtual_id, ctx.req_headers)
            .await;
    if guarded.is_reentry_suppressed() {
        return Err(Box::new(StreamPlaybackOutcome::failure(reentry_suppressed_response(), FailureClass::Capacity)));
    }
    Ok(GuardedM3uAdmission {
        playback_session_token: guarded.playback_session_token,
        transition_guard: guarded.transition_guard,
        permission: guarded.admission.permission(),
        kind: guarded.admission.kind().unwrap_or(ConnectionKind::Normal),
        grace_mode: guarded.grace_mode,
        request_class: guarded.request_class,
    })
}

async fn try_special_m3u_stream(ctx: &M3uStreamLoadedCtx<'_>, pli: &M3uPlaylistItem) -> Option<StreamPlaybackOutcome> {
    if let Some(station_id) = radio_station_id_for(&ctx.input, pli.override_source_url()) {
        return Some(handle_radio_m3u_stream(ctx, pli, &station_id).await);
    }
    if let Some(channel_id) = tv_channel_id_for(&ctx.input, pli.override_source_url()) {
        return Some(handle_tv_m3u_stream(ctx, pli, &channel_id).await);
    }
    if pli.item_type.is_local() {
        return Some(handle_local_m3u_stream(ctx, pli).await);
    }
    None
}

async fn handle_radio_m3u_stream(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    station_id: &str,
) -> StreamPlaybackOutcome {
    if ctx.is_head {
        return StreamPlaybackOutcome::success(
            radio_head_response(ctx.app_state, station_id, ctx.req_headers).await.into_response(),
        );
    }
    if !radio_station_request_valid(ctx.app_state, &ctx.input, station_id).await {
        return StreamPlaybackOutcome::failure(axum::http::StatusCode::NOT_FOUND.into_response(), FailureClass::Stream);
    }
    let guarded = match resolve_guarded_m3u_admission(ctx, pli.virtual_id.get()).await {
        Ok(guarded) => guarded,
        Err(outcome) => return *outcome,
    };
    StreamPlaybackOutcome::success(
        radio_stream_response_guarded(
            ctx.fingerprint,
            ctx.app_state,
            pli.to_stream_channel(ctx.target.id),
            station_id,
            ctx.req_headers,
            &ctx.input,
            &ctx.target,
            &ctx.user,
            guarded.permission,
            guarded.kind,
            Some(guarded.playback_session_token.as_str()),
            Some(guarded.request_class),
            guarded.grace_mode,
            Some(guarded.transition_guard),
            ctx.is_head,
        )
        .await
        .into_response(),
    )
}

async fn handle_tv_m3u_stream(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    channel_id: &str,
) -> StreamPlaybackOutcome {
    let is_hls_request = effective_playback_extension(pli.item_type, &pli.url, ctx.stream_ext) == Some(HLS_EXT);
    if ctx.is_head {
        return StreamPlaybackOutcome::success(
            tv_entry_head_response(ctx.app_state, channel_id, is_hls_request).await.into_response(),
        );
    }
    let guarded = match resolve_guarded_m3u_admission(ctx, pli.virtual_id.get()).await {
        Ok(guarded) => guarded,
        Err(outcome) => return *outcome,
    };
    StreamPlaybackOutcome::success(
        tv_stream_response_guarded(
            ctx.fingerprint,
            ctx.app_state,
            pli.to_stream_channel(ctx.target.id),
            channel_id,
            ctx.req_headers,
            &ctx.input,
            &ctx.target,
            &ctx.user,
            guarded.permission,
            guarded.kind,
            Some(guarded.playback_session_token.as_str()),
            Some(guarded.request_class),
            guarded.grace_mode,
            Some(guarded.transition_guard),
            is_hls_request,
            ctx.is_head,
        )
        .await
        .into_response(),
    )
}

async fn handle_local_m3u_stream(ctx: &M3uStreamLoadedCtx<'_>, pli: &M3uPlaylistItem) -> StreamPlaybackOutcome {
    let guarded = match resolve_guarded_m3u_admission(ctx, pli.virtual_id.get()).await {
        Ok(guarded) => guarded,
        Err(outcome) => return *outcome,
    };
    StreamPlaybackOutcome::success(
        local_stream_response_guarded(
            ctx.fingerprint,
            ctx.app_state,
            pli.to_stream_channel(ctx.target.id),
            ctx.req_headers,
            &ctx.input,
            &ctx.target,
            &ctx.user,
            guarded.permission,
            guarded.kind,
            Some(guarded.playback_session_token.as_str()),
            Some(guarded.request_class),
            true,
            guarded.transition_guard,
        )
        .await
        .into_response(),
    )
}

fn build_m3u_stream_channel(
    pli: &M3uPlaylistItem,
    input: &ConfigInput,
    target: &ConfigTarget,
    resolved_target: &ResolvedStreamTarget,
) -> StreamChannel {
    let mut channel = pli.to_stream_channel(target.id);
    if input.input_type == shared::model::InputType::Xtream && pli.item_type == PlaylistItemType::Video {
        if let Some(provider_id) = pli.get_input_stream_id().and_then(|id| id.parse().ok()) {
            channel.provider_id = provider_id;
        }
    }
    if let Some(group) = resolved_target.group() {
        channel.group_virtual_id = Some(group.group_vid.get());
    }
    channel
}

async fn resolve_existing_m3u_session(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    resolved_target: &ResolvedStreamTarget,
    extension: &str,
    session_key: &str,
) -> M3uStepResult<(Option<UserSession>, Arc<str>)> {
    let user_session = ctx.app_state.active_users.get_and_update_user_session(&ctx.user.username, session_key).await;

    let session_url = if let Some(session) = &user_session {
        if session.permission == UserConnectionPermission::Exhausted {
            return Err(Box::new(
                capacity_failure_outcome(
                    ctx,
                    build_m3u_stream_channel(pli, &ctx.input, &ctx.target, resolved_target),
                    session.provider.clone(),
                    ConnectFailureReason::UserConnectionsExhausted,
                    extension == HLS_EXT,
                )
                .await,
            ));
        }

        if ctx.app_state.active_provider.is_over_limit(&session.provider) {
            return Err(Box::new(
                capacity_failure_outcome(
                    ctx,
                    build_m3u_stream_channel(pli, &ctx.input, &ctx.target, resolved_target),
                    session.provider.clone(),
                    ConnectFailureReason::ProviderConnectionsExhausted,
                    extension == HLS_EXT,
                )
                .await,
            ));
        }
        if session.virtual_id == pli.virtual_id.get()
            && is_seekable_media_request(pli.item_type.cluster(), ctx.req_headers, Some(extension))
        {
            // partial request means we are in reverse proxy mode, seek happened
            let stream_channel = build_m3u_stream_channel(pli, &ctx.input, &ctx.target, resolved_target);
            let (input, stream_channel) = sticky_playback_context(ctx.app_state, session, &ctx.input, stream_channel);
            return Err(Box::new(StreamPlaybackOutcome::success(
                force_provider_stream_response(
                    ctx.fingerprint,
                    ctx.app_state,
                    session,
                    stream_channel,
                    ForceStreamRequestContext {
                        is_head: ctx.is_head,
                        req_headers: ctx.req_headers,
                        input: &input,
                        user: &ctx.user,
                        session_reservation_ttl_secs: get_session_reservation_ttl_secs(ctx.app_state, pli.item_type),
                        content_representation: ProviderContentRepresentationMode::for_playback_extension(extension),
                    },
                    None,
                )
                .await
                .into_response(),
            )));
        }
        if pli.item_type == PlaylistItemType::Catchup {
            pli.url.clone()
        } else {
            session.stream_url.clone()
        }
    } else {
        pli.url.clone()
    };

    Ok((user_session, session_url))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_m3u_admission(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    resolved_target: &ResolvedStreamTarget,
    user_session: Option<&UserSession>,
    session_url: &str,
    effective_stream_ext: Option<&str>,
    extension: &str,
    session_key: &str,
    eviction_reentry_guard: EvictionReentryGuard<'_>,
    is_group: bool,
) -> M3uStepResult<M3uAdmissionOutcome> {
    // A group checks maintenance per member during selection; its representative input says nothing.
    if !is_group
        && !is_running_playback(user_session)
        && blocks_new_playback(ctx.app_state, &ctx.input, &ctx.user, false)
    {
        return Err(Box::new(StreamPlaybackOutcome::failure(
            maintenance_rejection_response(
                ctx.app_state,
                ctx.fingerprint,
                &ctx.user,
                build_m3u_stream_channel(pli, &ctx.input, &ctx.target, resolved_target),
                &ctx.input,
                ctx.req_headers,
                extension == HLS_EXT,
                ctx.is_head,
            )
            .await,
            FailureClass::Stream,
        )));
    }

    let playback_id = if ctx.archive_discriminator.is_none()
        && pli.item_type != PlaylistItemType::Catchup
        && crate::api::api_utils::should_redirect_playback(
            ctx.app_state,
            &ctx.input,
            &ctx.target,
            &ctx.user,
            pli.item_type,
            pli.url.as_ref(),
            effective_stream_ext,
        ) {
        None
    } else {
        crate::api::api_utils::effective_playback_id_for_user(
            &ctx.app_state.app_config.config.load(),
            &ctx.user,
            ctx.req_headers,
        )
    };
    let (connection_admission, grace_mode, request_class) = resolve_playback_request_admission_with_playback_id(
        &ctx.app_state.admission_ctx(),
        &ctx.user,
        ctx.fingerprint,
        user_session,
        session_key,
        false,
        eviction_reentry_guard,
        false,
        false,
        playback_id,
    )
    .await;
    let connection_permission = connection_admission.permission();
    let connection_kind = connection_admission
        .kind()
        .or(user_session.and_then(|session| session.connection_kind))
        .unwrap_or(ConnectionKind::Normal);
    let allow_exhausted_shared_reconnect = should_allow_exhausted_shared_reconnect(
        is_stream_share_enabled(pli.item_type, &ctx.target),
        user_session,
        pli.virtual_id.get(),
        session_url,
    );
    let may_free_join = evaluate_free_join(
        ctx.app_state,
        &ctx.user,
        connection_permission,
        is_stream_share_enabled(pli.item_type, &ctx.target),
    )
    .await;
    if connection_permission == UserConnectionPermission::Exhausted
        && !allow_exhausted_shared_reconnect
        && !may_free_join
    {
        if connection_admission.is_reentry_suppressed() {
            return Err(Box::new(StreamPlaybackOutcome::failure(
                reentry_suppressed_response(),
                FailureClass::Capacity,
            )));
        }
        return Err(Box::new(
            capacity_failure_outcome(
                ctx,
                build_m3u_stream_channel(pli, &ctx.input, &ctx.target, resolved_target),
                ctx.input.name.clone(),
                ConnectFailureReason::UserConnectionsExhausted,
                extension == HLS_EXT,
            )
            .await,
        ));
    }

    Ok(M3uAdmissionOutcome {
        connection_permission,
        connection_kind,
        allow_exhausted_shared_reconnect,
        grace_mode,
        request_class,
        may_free_join,
    })
}

async fn maybe_redirect_m3u_stream(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    effective_stream_ext: Option<&str>,
) -> Option<StreamPlaybackOutcome> {
    let cluster = pli.item_type.cluster();
    let context = ApiStreamContext::try_from(cluster).unwrap_or(ApiStreamContext::Live);
    let redirect_params = RedirectParams {
        item: pli,
        provider_id: pli.get_provider_id(),
        cluster,
        target_type: TargetType::M3u,
        target: &ctx.target,
        input: &ctx.input,
        user: &ctx.user,
        stream_ext: effective_stream_ext,
        req_context: context,
        action_path: "",
        client_ip: &ctx.fingerprint.trusted_addr().to_string(),
        provider_allocation_id: ctx.provider_allocation_id,
    };

    if let Some(response) = redirect_response(ctx.app_state, &redirect_params).await {
        // Archive/catchup must keep the resolved provider archive URL - do not redirect to live.
        if ctx.archive_discriminator.is_none() && pli.item_type != PlaylistItemType::Catchup {
            return Some(StreamPlaybackOutcome::success(response.into_response()));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_m3u_stream(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    resolved_target: &ResolvedStreamTarget,
    user_session: Option<&UserSession>,
    identity: &ResolvedIdentity,
    session_key: &str,
    session_url: &str,
    extension: &str,
    source: Option<PlaybackSource<'_>>,
    admission: M3uAdmissionOutcome,
) -> StreamPlaybackOutcome {
    let is_session_request = is_session_based_playback(pli.item_type, Some(extension));
    // The archive/catchup EPG reference timestamp is parsed from the request
    // URL once and shared between the HLS and the non-HLS branch. The HLS
    // handler threads it into its own manifest construction; the non-HLS
    // branch attaches it to the StreamChannel so the frontend's stream_epg
    // request can centre its EPG window on the archive timestamp instead of
    // falling back to `now`.
    let archive_reference = m3u_archive_epg_reference_ts(&pli.url).or_else(|| {
        ctx.archive_discriminator.and_then(|disc| {
            disc.strip_prefix("archive|")
                .or_else(|| disc.strip_prefix("timeshift_abs|"))
                .and_then(|rest| rest.split('|').next())
                .and_then(|start| start.parse::<i64>().ok())
        })
    });
    // Reverse proxy mode - only route genuine HLS into the HLS handler, not DASH
    if is_session_request && extension == HLS_EXT {
        return dispatch_hls_m3u_stream(
            ctx,
            pli,
            user_session,
            identity,
            session_key,
            archive_reference,
            admission.connection_permission,
            admission.connection_kind,
        )
        .await;
    }

    dispatch_provider_m3u_stream(
        ctx,
        pli,
        resolved_target,
        user_session,
        session_key,
        session_url,
        archive_reference,
        source,
        admission,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_hls_m3u_stream(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    user_session: Option<&UserSession>,
    identity: &ResolvedIdentity,
    session_key: &str,
    archive_reference: Option<i64>,
    connection_permission: UserConnectionPermission,
    connection_kind: ConnectionKind,
) -> StreamPlaybackOutcome {
    // HLS owns capacity per manifest/segment session rather than for one
    // long-lived provider body. Release the worker's admission reservation
    // before the HLS machinery performs its own concrete acquisition.
    if let Some(allocation_id) = ctx.provider_allocation_id {
        ctx.app_state.active_provider.complete_release(allocation_id);
    }
    let Some(stream_context) = HlsEntryStreamContext::from_playlist_item(pli) else {
        error!("HLS input stream identity missing for virtual_id={}; refresh target playlist", pli.virtual_id);
        return StreamPlaybackOutcome::failure(
            axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
            FailureClass::Capacity,
        );
    };
    let original_hls_entry_path =
        build_virtual_hls_entry_path(&ctx.target, &ctx.input, &ctx.user, pli.virtual_id.get());
    StreamPlaybackOutcome::success(
        handle_hls_stream_request(HlsStreamRequest {
            fingerprint: ctx.fingerprint,
            app_state: ctx.app_state,
            user: &ctx.user,
            target: &ctx.target,
            user_session,
            session_token_hint: Some(session_key),
            hls_url: &pli.url,
            archive_reference,
            stream_context,
            input: &ctx.input,
            req_headers: ctx.req_headers,
            connection_permission,
            connection_kind: Some(connection_kind),
            original_hls_entry_path: &original_hls_entry_path,
            stage: HlsRequestStage::Entry,
            entry_identity: Some(identity),
            is_head: ctx.is_head,
        })
        .await
        .into_response(),
    )
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_provider_m3u_stream(
    ctx: &M3uStreamLoadedCtx<'_>,
    pli: &M3uPlaylistItem,
    resolved_target: &ResolvedStreamTarget,
    user_session: Option<&UserSession>,
    session_key: &str,
    session_url: &str,
    archive_reference: Option<i64>,
    source: Option<PlaybackSource<'_>>,
    admission: M3uAdmissionOutcome,
) -> StreamPlaybackOutcome {
    let pinned_provider =
        user_session.filter(|_| pli.item_type.requires_provider_affinity()).map(|session| &session.provider);
    let preacquired_provider_handle = if let Some(allocation_id) = ctx.provider_allocation_id {
        let Some(handle) = ctx.app_state.active_provider.claim_download_connection(allocation_id, &ctx.input.name)
        else {
            return StreamPlaybackOutcome::failure(
                axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
                FailureClass::Capacity,
            );
        };
        Some(tuliprox_session::ManagedProviderHandle::new(Arc::clone(&ctx.app_state.active_provider), handle))
    } else {
        None
    };

    let bound_prefer =
        user_session.and_then(|session| session.member_binding.as_ref()).map(|b| (b.group_vid, b.member_index));

    let is_catchup = ctx.archive_discriminator.is_some() || pli.item_type == PlaylistItemType::Catchup;
    let is_live = !is_catchup;
    let mut bound_prefer_idx =
        bound_prefer.and_then(|(gvid, idx)| resolved_target.group().filter(|g| g.group_vid.get() == gvid).map(|_| idx));
    if is_live && bound_prefer_idx.is_none() {
        if let Some(group) = resolved_target.group() {
            let client_ip = effective_client_ip(&ctx.fingerprint.client_ip, &ctx.fingerprint.addr);
            if let Some(member_vid) = ctx
                .app_state
                .active_users
                .manual_switch_preference(&ctx.user.username, &client_ip, ctx.target.id, group.group_vid.get())
                .await
            {
                bound_prefer_idx = group.members.iter().position(|m| m.member_vid.get() == member_vid);
            }
        }
    }
    let mut source = source.unwrap_or_else(|| {
        resolve_playback_source(resolved_target, is_live, &ctx.input, session_url, bound_prefer_idx)
    });

    if let PlaybackSource::Group { group, prefer, member_requested, .. } = &mut source {
        if prefer.is_none() && !*member_requested {
            if let Some((gvid, idx)) = bound_prefer {
                if gvid == group.group_vid.get() {
                    *prefer = Some(idx);
                }
            }
            if prefer.is_none() && resolved_target.group().is_some_and(|g| g.group_vid == group.group_vid) {
                *prefer = bound_prefer_idx;
            }
        }
    }

    let stream_channel = build_m3u_stream_channel(pli, &ctx.input, &ctx.target, resolved_target)
        .with_epg_reference_ts(archive_reference);

    stream_response_with_provider_handle(ProviderStreamRequest {
        fingerprint: ctx.fingerprint,
        app_state: ctx.app_state,
        session_token: session_key,
        request_class: Some(admission.request_class),
        stream_channel,
        source,
        pinned_provider,
        req_headers: ctx.req_headers,
        target: &ctx.target,
        user: &ctx.user,
        connection_permission: admission.connection_permission,
        connection_kind: admission.connection_kind,
        allow_exhausted_shared_reconnect: admission.allow_exhausted_shared_reconnect,
        grace_mode: admission.grace_mode,
        preacquired_provider_handle,
        join_shared: ctx.join_shared,
        is_free_join: admission.may_free_join,
        dedicated: ctx.dedicated,
        is_head: ctx.is_head,
    })
    .await
}
