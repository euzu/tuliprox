use crate::{
    api::{
        api_utils::{
            admission_failure_response, archive_member_order, blocks_new_playback, coalesce_byte_stream,
            create_m3u_catchup_session_key, create_playback_session_fingerprint_with_identity, evaluate_free_join,
            failover_group::{effective_client_ip, handle_stream_failure_for_group, resolve_playback_source},
            force_provider_stream_response, get_session_reservation_ttl_secs, get_user_target,
            get_user_target_by_credentials, is_running_playback, is_seekable_media_request, is_session_based_playback,
            is_stream_share_enabled, local_stream_response_guarded, maintenance_rejection_response,
            radio_head_response, radio_station_id_for, radio_stream_response_guarded, redirect_response,
            reentry_suppressed_response, resolve_initial_stalker_playback_url, resource_proxy_response,
            resource_redirect_or_proxy, separate_number_and_remainder, should_allow_exhausted_shared_reconnect,
            stream_response_with_provider_handle, try_option_bad_request, try_result_bad_request, try_result_not_found,
            try_unwrap_body, tv_channel_id_for, tv_entry_head_response, tv_stream_response_guarded, PlaybackSource,
            ProviderStreamRequest, RedirectParams, RedirectSigningItem, StreamPlaybackOutcome,
        },
        endpoints::{
            hls_api::{
                build_virtual_hls_entry_path, handle_hls_stream_request, hls_admission_failure_manifest_response,
                hls_custom_video_manifest_response, m3u_archive_epg_reference_ts, user_allows_entry_filter,
                user_allows_entry_output, HlsEntryOutputScope, HlsEntryStreamContext, HlsRequestStage,
                HlsStreamRequest,
            },
            list_etag::{self, ListRequest},
            xtream_api::{ApiStreamContext, ApiStreamRequest},
        },
        model::{AppState, UserApiRequest, UserApiRequestQueryOrBody},
    },
    auth::{ApiUserAuthError, Fingerprint},
    iptv::m3u::{
        build_provider_flussonic_archive_url, decode_m3u_catchup_token, flussonic_bounded_archive_template,
        has_m3u_catchup_marker, is_flussonic_live_file, parse_flat_flussonic_archive, parse_flussonic_archive_file,
        resolve_m3u_catchup_url, FlussonicArchiveKind, M3uCatchupToken,
    },
    model::{AppConfig, ConfigTarget, ProxyUserCredentials},
    repository::{m3u_get_item_for_stream_id, m3u_load_rewrite_playlist, PlaylistStorageState},
    utils::{debug_if_enabled, PROVIDER_SCHEME_PREFIX},
};
use axum::response::IntoResponse;
use bytes::Bytes;
use futures::StreamExt;
use log::{debug, error};
use shared::{
    defaults::HLS_EXT,
    error::TuliproxError,
    model::{
        CatchupProperties, ConnectFailureReason, FieldGetAccessor, PlaylistEntry, PlaylistItemType, StreamProperties,
        TargetType, UserConnectionPermission, VirtualId, XtreamCluster,
    },
    utils::{extract_extension_from_url, sanitize_sensitive_info},
};
use std::{borrow::Cow, sync::Arc};
use tuliprox_repository::{
    target_stream_item::{classify_virtual_id, member_to_m3u_item, ResolvedStreamTarget},
    FailoverGroupRecord,
};
use tuliprox_session::{failover_group::FailureClass, ResolvedIdentity};

async fn m3u_api(
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    app_state: &AppState,
    content_type: &str,
    request: &ListRequest<'_>,
) -> impl IntoResponse + Send {
    let _guard = app_state.app_config.file_locks.write_lock_str(&user.username).await;

    let player_api_path = crate::api::auth_middleware::player_api_path(&app_state.app_config.config.load(), &user);

    // The fingerprint is taken before the first read of the playlist: a list
    // changed after this point is answered with the old tag or not at all.
    // A database left behind by a removed M3U output describes no list.
    let target_path = target
        .has_output(TargetType::M3u)
        .then(|| crate::repository::get_target_storage_path(&app_state.app_config.config.load(), &target.name))
        .flatten();
    let etag = match target_path {
        Some(target_path) => {
            let database = crate::repository::m3u_get_file_path_for_db(&target_path);
            let mut files = list_etag::database_files(&database).to_vec();
            files.extend(list_etag::bouquet_files(
                &app_state.app_config,
                &user.username,
                TargetType::M3u,
                XtreamCluster::Live,
            ));
            files.extend(list_etag::category_order_file(&app_state.app_config, &user.username, TargetType::M3u));
            let proxy = user.proxy.to_string();
            let ctx = list_etag::ListFingerprint {
                proxy: &proxy,
                endpoint: "m3u",
                action: "",
                target: &target.name,
                username: &user.username,
                password: &user.password,
                category_id: None,
                content_type,
                output: "",
                sampled_extensions: 0,
            };
            list_etag::fingerprint(request, &ctx, &files, &database).await
        }
        None => None,
    };
    if let Some(etag) = etag.as_deref().filter(|etag| request.is_unchanged(etag)) {
        return list_etag::not_modified_response(etag, Some("text/plain; charset=utf-8"), player_api_path.as_deref())
            .into_response();
    }

    match m3u_load_rewrite_playlist(&app_state.app_config, &target, &user, player_api_path.clone()).await {
        Ok(m3u_iter) => {
            let content_stream = m3u_iter.map(|line| {
                line.map(|mut line| {
                    line.push('\n');
                    Bytes::from(line)
                })
            });

            let mut builder = axum::response::Response::builder().status(axum::http::StatusCode::OK).header(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            if let Some(ref path) = player_api_path {
                if let Ok(val) = axum::http::HeaderValue::from_str(path) {
                    builder = builder.header(
                        axum::http::HeaderName::from_static(shared::model::HEADER_TULIPROX_PLAYER_API_PATH),
                        val,
                    );
                }
            }
            if content_type == "m3u_plus" {
                builder =
                    builder.header(axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"playlist.m3u\"");
            }
            let mut response =
                try_unwrap_body!(builder.body(axum::body::Body::from_stream(coalesce_byte_stream(content_stream))));
            if let Some(etag) = etag.as_deref() {
                list_etag::insert_list_headers(response.headers_mut(), etag);
            }
            response
        }
        Err(err) => {
            error!("{}", sanitize_sensitive_info(&err.to_string()));
            axum::http::StatusCode::NO_CONTENT.into_response()
        }
    }
}

fn m3u_api_with_auth(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    api_req: &UserApiRequest,
) -> Result<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>), ApiUserAuthError> {
    let (user, target) = get_user_target(api_req, app_state).ok_or(ApiUserAuthError::AuthFailed)?;
    let user = app_state.check_network_access(&user, fingerprint)?;
    Ok((user, target))
}

/// Network-only auth for stream endpoints. Permission check is done later by the stream
/// handler with full stream info for `admission_failure_response`.
fn m3u_api_stream_network_auth(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    api_req: &UserApiRequest,
    stream_req: &ApiStreamRequest<'_>,
) -> Result<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>), ApiUserAuthError> {
    let (user, target) = get_user_target_by_credentials(stream_req.username, stream_req.password, api_req, app_state)
        .ok_or(ApiUserAuthError::AuthFailed)?;
    let user = app_state.check_network_access(&user, fingerprint)?;
    Ok((user, target))
}

async fn m3u_api_get(
    fingerprint: Fingerprint,
    headers: axum::http::HeaderMap,
    axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&headers));
    let auth_status = app_state.app_config.get_auth_error_status();
    let (user, target) = match m3u_api_with_auth(&fingerprint, &app_state, &api_req) {
        Ok(ctx) => ctx,
        Err(e) => return e.into_player_response(auth_status),
    };
    m3u_api(user, target, &app_state, &api_req.content_type, &request).await.into_response()
}

async fn m3u_api_post(
    fingerprint: Fingerprint,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    UserApiRequestQueryOrBody(api_req): UserApiRequestQueryOrBody,
) -> impl IntoResponse + Send {
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, None);
    let auth_status = app_state.app_config.get_auth_error_status();
    let (user, target) = match m3u_api_with_auth(&fingerprint, &app_state, &api_req) {
        Ok(ctx) => ctx,
        Err(e) => return e.into_player_response(auth_status),
    };
    m3u_api(user, target, &app_state, &api_req.content_type, &request).await.into_response()
}

fn effective_playback_extension<'a>(
    item_type: PlaylistItemType,
    stream_url: &'a str,
    requested_extension: Option<&'a str>,
) -> Option<&'a str> {
    let upstream_extension = extract_extension_from_url(stream_url);
    if item_type == PlaylistItemType::Catchup {
        upstream_extension.or(requested_extension)
    } else {
        requested_extension.or(upstream_extension)
    }
}

pub(crate) fn m3u_stream_session_key(
    identity: &ResolvedIdentity,
    fingerprint: &Fingerprint,
    username: &str,
    session_vid: u32,
    pli: &shared::model::M3uPlaylistItem,
    stream_ext: Option<&str>,
    archive_discriminator: Option<&str>,
) -> String {
    let effective_stream_ext = effective_playback_extension(pli.item_type, &pli.url, stream_ext);
    let extension = effective_stream_ext.unwrap_or_default();
    if pli.item_type == PlaylistItemType::Catchup {
        create_m3u_catchup_session_key(identity, username, session_vid, archive_discriminator.unwrap_or("live"))
    } else {
        create_playback_session_fingerprint_with_identity(
            identity,
            fingerprint,
            username,
            session_vid,
            pli.item_type,
            Some(extension),
        )
    }
}

/// Runs the failure cleanup of one playback attempt with the identity the
/// attempt resolved at route entry. Re-resolving here could pick up a
/// binding recorded by a concurrent request and remove that playback.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_m3u_attempt_failure(
    app_state: &Arc<AppState>,
    username: &str,
    identity: &ResolvedIdentity,
    fingerprint: &Fingerprint,
    session_vid: u32,
    pli: &shared::model::M3uPlaylistItem,
    stream_ext: Option<&str>,
    archive_discriminator: Option<&str>,
    failure_class: Option<FailureClass>,
    group: Option<&FailoverGroupRecord>,
    member_vid: VirtualId,
) {
    let session_key =
        m3u_stream_session_key(identity, fingerprint, username, session_vid, pli, stream_ext, archive_discriminator);
    handle_stream_failure_for_group(app_state, username, &session_key, failure_class, group, member_vid).await;
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(in crate::api) async fn m3u_api_stream_loaded(
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    fingerprint: &Fingerprint,
    req_headers: &axum::http::HeaderMap,
    app_state: &Arc<AppState>,
    pli: shared::model::M3uPlaylistItem,
    input: Arc<crate::model::ConfigInput>,
    stream_ext: Option<&str>,
    archive_discriminator: Option<&str>,
    provider_allocation_id: Option<u64>,
    source: Option<PlaybackSource<'_>>,
    resolved_target: Option<ResolvedStreamTarget>,
    join_shared: bool,
    is_head: bool,
    attempt_identity: Option<&ResolvedIdentity>,
) -> StreamPlaybackOutcome {
    m3u_api_stream_loaded_dedicated(
        user,
        target,
        fingerprint,
        req_headers,
        app_state,
        pli,
        input,
        stream_ext,
        archive_discriminator,
        provider_allocation_id,
        source,
        resolved_target,
        join_shared,
        false,
        is_head,
        attempt_identity,
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(in crate::api) async fn m3u_api_stream_loaded_dedicated(
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    fingerprint: &Fingerprint,
    req_headers: &axum::http::HeaderMap,
    app_state: &Arc<AppState>,
    mut pli: shared::model::M3uPlaylistItem,
    input: Arc<crate::model::ConfigInput>,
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

    let output_allowed = user_allows_entry_output(&user, HlsEntryOutputScope::ItemType(pli.item_type))
        && if user.t_filter.is_none() {
            true
        } else {
            let filter_item = crate::api::api_utils::failover_group::content_filter_item_for_m3u(
                &resolved_target,
                &pli,
                &app_state.app_config,
                &app_state.playlists,
                &target,
            )
            .await;
            filter_item.as_ref().is_some_and(|item| user_allows_entry_filter(&user, item.as_ref()))
        };

    if !output_allowed {
        if is_hls_manifest_request {
            return StreamPlaybackOutcome::failure(
                hls_custom_video_manifest_response(
                    app_state,
                    &user,
                    crate::api::model::CustomVideoStreamType::ChannelUnavailable,
                    axum::http::StatusCode::FORBIDDEN,
                )
                .await,
                FailureClass::Stream,
            );
        }
        return StreamPlaybackOutcome::failure(
            crate::api::model::create_custom_video_stream_response(
                &app_state.provider_stream_ctx(),
                &fingerprint.addr,
                crate::api::model::CustomVideoStreamType::ChannelUnavailable,
            )
            .into_response(),
            FailureClass::Stream,
        );
    }
    let is_group = source
        .as_ref()
        .map_or_else(|| resolved_target.group().is_some(), |s| matches!(s, PlaybackSource::Group { .. }));

    let check_vid = resolved_target.group().map_or(virtual_id, |group| group.group_vid);
    if app_state.active_users.is_user_blocked_for_stream(&user.username, check_vid).await {
        return StreamPlaybackOutcome::failure(
            axum::http::StatusCode::BAD_REQUEST.into_response(),
            FailureClass::Stream,
        );
    }

    if user.permission_denied(&app_state.app_config) {
        if is_hls_manifest_request {
            return StreamPlaybackOutcome::failure(
                hls_admission_failure_manifest_response(
                    app_state,
                    fingerprint,
                    &user,
                    pli.to_stream_channel(target.id),
                    pli.input_name.clone(),
                    req_headers,
                    ConnectFailureReason::UserAccountExpired,
                )
                .await,
                FailureClass::Capacity,
            );
        }
        return StreamPlaybackOutcome::failure(
            admission_failure_response(
                app_state,
                fingerprint,
                &user,
                pli.to_stream_channel(target.id),
                pli.input_name.clone(),
                req_headers,
                ConnectFailureReason::UserAccountExpired,
            ),
            FailureClass::Capacity,
        );
    }

    if let Some(station_id) = radio_station_id_for(&input, pli.override_source_url()) {
        if is_head {
            return StreamPlaybackOutcome::success(
                radio_head_response(app_state, &station_id, req_headers).await.into_response(),
            );
        }
        if !crate::api::api_utils::radio_station_request_valid(app_state, &input, &station_id).await {
            return StreamPlaybackOutcome::failure(
                axum::http::StatusCode::NOT_FOUND.into_response(),
                FailureClass::Stream,
            );
        }
        let identity =
            crate::api::api_utils::resolve_attempt_identity(app_state, &user, fingerprint, is_head, attempt_identity)
                .await;
        let guarded = crate::api::api_utils::resolve_guarded_admission(
            app_state,
            &user,
            fingerprint,
            &identity,
            virtual_id.get(),
            req_headers,
        )
        .await;
        if guarded.is_reentry_suppressed() {
            return StreamPlaybackOutcome::failure(reentry_suppressed_response(), FailureClass::Capacity);
        }
        return StreamPlaybackOutcome::success(
            radio_stream_response_guarded(
                fingerprint,
                app_state,
                pli.to_stream_channel(target.id),
                &station_id,
                req_headers,
                &input,
                &target,
                &user,
                guarded.admission.permission(),
                guarded.admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal),
                Some(guarded.playback_session_token.as_str()),
                Some(guarded.request_class),
                guarded.grace_mode,
                Some(guarded.transition_guard),
                is_head,
            )
            .await
            .into_response(),
        );
    }

    if let Some(channel_id) = tv_channel_id_for(&input, pli.override_source_url()) {
        if is_head {
            let is_hls_request = effective_playback_extension(pli.item_type, &pli.url, stream_ext) == Some(HLS_EXT);
            return StreamPlaybackOutcome::success(
                tv_entry_head_response(app_state, &channel_id, is_hls_request).await.into_response(),
            );
        }
        let identity =
            crate::api::api_utils::resolve_attempt_identity(app_state, &user, fingerprint, is_head, attempt_identity)
                .await;
        let guarded = crate::api::api_utils::resolve_guarded_admission(
            app_state,
            &user,
            fingerprint,
            &identity,
            virtual_id.get(),
            req_headers,
        )
        .await;
        if guarded.is_reentry_suppressed() {
            return StreamPlaybackOutcome::failure(reentry_suppressed_response(), FailureClass::Capacity);
        }
        let is_hls_request = effective_playback_extension(pli.item_type, &pli.url, stream_ext) == Some(HLS_EXT);
        return StreamPlaybackOutcome::success(
            tv_stream_response_guarded(
                fingerprint,
                app_state,
                pli.to_stream_channel(target.id),
                &channel_id,
                req_headers,
                &input,
                &target,
                &user,
                guarded.admission.permission(),
                guarded.admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal),
                Some(guarded.playback_session_token.as_str()),
                Some(guarded.request_class),
                guarded.grace_mode,
                Some(guarded.transition_guard),
                is_hls_request,
                is_head,
            )
            .await
            .into_response(),
        );
    }

    if pli.item_type.is_local() {
        let identity =
            crate::api::api_utils::resolve_attempt_identity(app_state, &user, fingerprint, is_head, attempt_identity)
                .await;
        let guarded = crate::api::api_utils::resolve_guarded_admission(
            app_state,
            &user,
            fingerprint,
            &identity,
            virtual_id.get(),
            req_headers,
        )
        .await;
        if guarded.is_reentry_suppressed() {
            return StreamPlaybackOutcome::failure(reentry_suppressed_response(), FailureClass::Capacity);
        }
        return StreamPlaybackOutcome::success(
            local_stream_response_guarded(
                fingerprint,
                app_state,
                pli.to_stream_channel(target.id),
                req_headers,
                &input,
                &target,
                &user,
                guarded.admission.permission(),
                guarded.admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal),
                Some(guarded.playback_session_token.as_str()),
                Some(guarded.request_class),
                true,
                guarded.transition_guard,
            )
            .await
            .into_response(),
        );
    }

    let cluster = pli.item_type.cluster();
    if !is_group {
        pli.url = match resolve_initial_stalker_playback_url(
            app_state,
            &input,
            &user,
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
                return StreamPlaybackOutcome::failure(
                    axum::http::StatusCode::BAD_GATEWAY.into_response(),
                    FailureClass::Transport,
                );
            }
        };
    }

    let stream_channel = || {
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
    };

    debug_if_enabled!("M3U playback for virtual_id={virtual_id}, item_type={}", pli.item_type);
    let effective_stream_ext = effective_playback_extension(pli.item_type, &pli.url, stream_ext);
    let extension = effective_stream_ext.unwrap_or_default();
    let session_vid = resolved_target.group().map_or(virtual_id.get(), |g| g.group_vid.get());
    let identity =
        crate::api::api_utils::resolve_attempt_identity(app_state, &user, fingerprint, is_head, attempt_identity).await;
    let session_key = m3u_stream_session_key(
        &identity,
        fingerprint,
        &user.username,
        session_vid,
        &pli,
        stream_ext,
        archive_discriminator,
    );
    let eviction_reentry_guard = if pli.item_type == PlaylistItemType::Catchup
        || !crate::api::api_utils::is_socket_bound_playback_session(pli.item_type, Some(extension))
    {
        crate::api::api_utils::EvictionReentryGuard::Session(&session_key)
    } else {
        crate::api::api_utils::EvictionReentryGuard::SocketPlayback { virtual_id: pli.virtual_id }
    };
    let user_session = app_state.active_users.get_and_update_user_session(&user.username, &session_key).await;

    let session_url = if let Some(session) = &user_session {
        if session.permission == UserConnectionPermission::Exhausted {
            if extension == HLS_EXT {
                return StreamPlaybackOutcome::failure(
                    hls_admission_failure_manifest_response(
                        app_state,
                        fingerprint,
                        &user,
                        stream_channel(),
                        session.provider.clone(),
                        req_headers,
                        ConnectFailureReason::UserConnectionsExhausted,
                    )
                    .await,
                    FailureClass::Capacity,
                );
            }
            return StreamPlaybackOutcome::failure(
                admission_failure_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel(),
                    session.provider.clone(),
                    req_headers,
                    ConnectFailureReason::UserConnectionsExhausted,
                ),
                FailureClass::Capacity,
            );
        }

        if app_state.active_provider.is_over_limit(&session.provider) {
            if extension == HLS_EXT {
                return StreamPlaybackOutcome::failure(
                    hls_admission_failure_manifest_response(
                        app_state,
                        fingerprint,
                        &user,
                        stream_channel(),
                        session.provider.clone(),
                        req_headers,
                        ConnectFailureReason::ProviderConnectionsExhausted,
                    )
                    .await,
                    FailureClass::Capacity,
                );
            }
            return StreamPlaybackOutcome::failure(
                admission_failure_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel(),
                    session.provider.clone(),
                    req_headers,
                    ConnectFailureReason::ProviderConnectionsExhausted,
                ),
                FailureClass::Capacity,
            );
        }
        if session.virtual_id == virtual_id.get() && is_seekable_media_request(cluster, req_headers, Some(extension)) {
            // partial request means we are in reverse proxy mode, seek happened
            let (input, stream_channel) =
                crate::api::api_utils::sticky_playback_context(app_state, session, &input, stream_channel());
            return StreamPlaybackOutcome::success(
                force_provider_stream_response(
                    fingerprint,
                    app_state,
                    session,
                    stream_channel,
                    crate::api::api_utils::ForceStreamRequestContext {
                        is_head,
                        req_headers,
                        input: &input,
                        user: &user,
                        session_reservation_ttl_secs: get_session_reservation_ttl_secs(app_state, pli.item_type),
                        content_representation:
                            crate::api::model::ProviderContentRepresentationMode::for_playback_extension(extension),
                    },
                    None,
                )
                .await
                .into_response(),
            );
        }
        if pli.item_type == PlaylistItemType::Catchup {
            pli.url.clone()
        } else {
            session.stream_url.clone()
        }
    } else {
        pli.url.clone()
    };

    // A group checks maintenance per member during selection; its representative input says nothing.
    if !is_group && !is_running_playback(user_session.as_ref()) && blocks_new_playback(app_state, &input, &user, false)
    {
        return StreamPlaybackOutcome::failure(
            maintenance_rejection_response(
                app_state,
                fingerprint,
                &user,
                stream_channel(),
                &input,
                req_headers,
                extension == HLS_EXT,
                is_head,
            )
            .await,
            FailureClass::Stream,
        );
    }

    let playback_id = if archive_discriminator.is_none()
        && pli.item_type != PlaylistItemType::Catchup
        && crate::api::api_utils::should_redirect_playback(
            app_state,
            &input,
            &target,
            &user,
            pli.item_type,
            pli.url.as_ref(),
            effective_stream_ext,
        ) {
        None
    } else {
        crate::api::api_utils::effective_playback_id_for_user(&app_state.app_config.config.load(), &user, req_headers)
    };
    let (connection_admission, grace_mode, request_class) =
        crate::api::api_utils::resolve_playback_request_admission_with_playback_id(
            &app_state.admission_ctx(),
            &user,
            fingerprint,
            user_session.as_ref(),
            &session_key,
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
        .or(user_session.as_ref().and_then(|session| session.connection_kind))
        .unwrap_or(crate::api::model::ConnectionKind::Normal);
    let allow_exhausted_shared_reconnect = should_allow_exhausted_shared_reconnect(
        is_stream_share_enabled(pli.item_type, &target),
        user_session.as_ref(),
        virtual_id.get(),
        session_url.as_ref(),
    );
    let may_free_join =
        evaluate_free_join(app_state, &user, connection_permission, is_stream_share_enabled(pli.item_type, &target))
            .await;
    if connection_permission == UserConnectionPermission::Exhausted
        && !allow_exhausted_shared_reconnect
        && !may_free_join
    {
        if connection_admission.is_reentry_suppressed() {
            return StreamPlaybackOutcome::failure(reentry_suppressed_response(), FailureClass::Capacity);
        }
        if extension == HLS_EXT {
            return StreamPlaybackOutcome::failure(
                hls_admission_failure_manifest_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel(),
                    input.name.clone(),
                    req_headers,
                    ConnectFailureReason::UserConnectionsExhausted,
                )
                .await,
                FailureClass::Capacity,
            );
        }
        return StreamPlaybackOutcome::failure(
            admission_failure_response(
                app_state,
                fingerprint,
                &user,
                stream_channel(),
                input.name.clone(),
                req_headers,
                ConnectFailureReason::UserConnectionsExhausted,
            ),
            FailureClass::Capacity,
        );
    }

    let context = ApiStreamContext::try_from(cluster).unwrap_or(ApiStreamContext::Live);

    let redirect_params = RedirectParams {
        item: &pli,
        provider_id: pli.get_provider_id(),
        cluster,
        target_type: TargetType::M3u,
        target: &target,
        input: &input,
        user: &user,
        stream_ext: effective_stream_ext,
        req_context: context,
        action_path: "", // TODO is there timeshift or something like that ?
        client_ip: &fingerprint.client_ip,
        provider_allocation_id,
    };

    if let Some(response) = redirect_response(app_state, &redirect_params).await {
        // Archive/catchup must keep the resolved provider archive URL — do not redirect to live.
        if archive_discriminator.is_none() && pli.item_type != PlaylistItemType::Catchup {
            return StreamPlaybackOutcome::success(response.into_response());
        }
    }

    let is_session_request = is_session_based_playback(pli.item_type, Some(extension));
    // The archive/catchup EPG reference timestamp is parsed from the request
    // URL once and shared between the HLS and the non-HLS branch. The HLS
    // handler threads it into its own manifest construction; the non-HLS
    // branch attaches it to the StreamChannel so the frontend's stream_epg
    // request can centre its EPG window on the archive timestamp instead of
    // falling back to `now`.
    let archive_reference = m3u_archive_epg_reference_ts(&pli.url).or_else(|| {
        archive_discriminator.and_then(|disc| {
            disc.strip_prefix("archive|")
                .or_else(|| disc.strip_prefix("timeshift_abs|"))
                .and_then(|rest| rest.split('|').next())
                .and_then(|start| start.parse::<i64>().ok())
        })
    });
    // Reverse proxy mode — only route genuine HLS into the HLS handler, not DASH
    if is_session_request && extension == shared::defaults::HLS_EXT {
        // HLS owns capacity per manifest/segment session rather than for one
        // long-lived provider body. Release the worker's admission reservation
        // before the HLS machinery performs its own concrete acquisition.
        if let Some(allocation_id) = provider_allocation_id {
            app_state.active_provider.complete_release(allocation_id);
        }
        let Some(stream_context) = HlsEntryStreamContext::from_playlist_item(&pli) else {
            error!("HLS input stream identity missing for virtual_id={}; refresh target playlist", pli.virtual_id);
            return StreamPlaybackOutcome::failure(
                axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
                FailureClass::Capacity,
            );
        };
        let original_hls_entry_path = build_virtual_hls_entry_path(&target, &input, &user, pli.virtual_id.get());
        return StreamPlaybackOutcome::success(
            handle_hls_stream_request(HlsStreamRequest {
                fingerprint,
                app_state,
                user: &user,
                target: &target,
                user_session: user_session.as_ref(),
                session_token_hint: Some(session_key.as_str()),
                hls_url: &pli.url,
                archive_reference,
                stream_context,
                input: &input,
                req_headers,
                connection_permission,
                connection_kind: Some(connection_kind),
                original_hls_entry_path: &original_hls_entry_path,
                stage: HlsRequestStage::Entry,
                entry_identity: Some(&identity),
                is_head,
            })
            .await
            .into_response(),
        );
    }

    let pinned_provider =
        user_session.as_ref().filter(|_| pli.item_type.requires_provider_affinity()).map(|session| &session.provider);
    let preacquired_provider_handle = if let Some(allocation_id) = provider_allocation_id {
        let Some(handle) = app_state.active_provider.claim_download_connection(allocation_id, &input.name) else {
            return StreamPlaybackOutcome::failure(
                axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
                FailureClass::Capacity,
            );
        };
        Some(tuliprox_session::ManagedProviderHandle::new(Arc::clone(&app_state.active_provider), handle))
    } else {
        None
    };

    let bound_prefer = user_session
        .as_ref()
        .and_then(|session| session.member_binding.as_ref())
        .map(|b| (b.group_vid, b.member_index));

    let is_catchup = archive_discriminator.is_some() || pli.item_type == PlaylistItemType::Catchup;
    let is_live = !is_catchup;
    let mut bound_prefer_idx =
        bound_prefer.and_then(|(gvid, idx)| resolved_target.group().filter(|g| g.group_vid.get() == gvid).map(|_| idx));
    if is_live && bound_prefer_idx.is_none() {
        if let Some(group) = resolved_target.group() {
            let client_ip = effective_client_ip(&fingerprint.client_ip, &fingerprint.addr);
            if let Some(member_vid) = app_state
                .active_users
                .manual_switch_preference(&user.username, &client_ip, target.id, group.group_vid.get())
                .await
            {
                bound_prefer_idx = group.members.iter().position(|m| m.member_vid.get() == member_vid);
            }
        }
    }
    let mut source = source
        .unwrap_or_else(|| resolve_playback_source(&resolved_target, is_live, &input, &session_url, bound_prefer_idx));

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

    stream_response_with_provider_handle(ProviderStreamRequest {
        fingerprint,
        app_state,
        session_token: &session_key,
        request_class: Some(request_class),
        stream_channel: stream_channel().with_epg_reference_ts(archive_reference),
        source,
        pinned_provider,
        req_headers,
        target: &target,
        user: &user,
        connection_permission,
        connection_kind,
        allow_exhausted_shared_reconnect,
        grace_mode,
        preacquired_provider_handle,
        join_shared,
        is_free_join: may_free_join,
        dedicated,
        is_head,
    })
    .await
}

/// Source URL for archive construction; a playback-profile URL stays unresolved so failover still picks the host.
pub(crate) fn resolve_effective_source_url<'a>(
    source_url: &'a str,
    input: &'a crate::model::ConfigInput,
) -> Result<Cow<'a, str>, TuliproxError> {
    if !source_url.starts_with(PROVIDER_SCHEME_PREFIX) {
        return Ok(Cow::Borrowed(source_url));
    }
    if input
        .playback_provider
        .as_deref()
        .is_some_and(|name| input.get_resolve_provider(source_url).is_some_and(|profile| profile.name.as_ref() == name))
    {
        // Archive construction must keep the explicit media profile until fetch
        // time, otherwise the URL is pinned to the first CDN before failover.
        return Ok(Cow::Borrowed(source_url));
    }
    input.resolve_url(source_url)
}

fn resolve_m3u_catchup_properties<'a>(
    item_type: PlaylistItemType,
    time_shift: &'a Arc<str>,
    additional_properties: Option<&'a StreamProperties>,
) -> Option<Cow<'a, CatchupProperties>> {
    if let Some(StreamProperties::Live(live)) = additional_properties {
        // A switched-off channel must not regain catch-up from the timeshift header.
        if live.is_catchup_switched_off() {
            return None;
        }
        if let Some(catchup) = live.catchup.as_ref() {
            return Some(Cow::Borrowed(catchup));
        }
    }

    (item_type.is_live() && !time_shift.trim().is_empty()).then(|| {
        Cow::Owned(CatchupProperties {
            mode: Some(Arc::from("fs")),
            days: Some(Arc::clone(time_shift)),
            ..CatchupProperties::default()
        })
    })
}

fn playlist_item_native_flussonic_mode(item: &shared::model::M3uPlaylistItem) -> Option<&'static str> {
    match item.additional_properties.as_ref()? {
        StreamProperties::Live(live) => live.catchup.as_ref()?.native_flussonic_player_mode(),
        _ => None,
    }
}

/// Whether the item carries the catch-up switch-off marker.
fn m3u_item_catchup_switched_off(item: &shared::model::M3uPlaylistItem) -> bool {
    matches!(&item.additional_properties, Some(StreamProperties::Live(live)) if live.is_catchup_switched_off())
}

/// Whether a catch-up start is older than the item's positive catch-up limit.
/// Without a limit the provider window stays authoritative, as before.
fn m3u_catchup_outside_limit(item: &shared::model::M3uPlaylistItem, start_ts: i64) -> bool {
    let Some(StreamProperties::Live(live)) = &item.additional_properties else {
        return false;
    };
    let Some(limit) = live.catchup_limit.filter(|limit| *limit > 0) else {
        return false;
    };
    let earliest = chrono::Utc::now().timestamp().saturating_sub(i64::from(limit).saturating_mul(86_400));
    start_ts < earliest
}

/// The catch-up start the item's archive template renders for this request.
/// Templates without a start placeholder keep the plain query extraction.
fn m3u_template_catchup_start_ts(
    item: &shared::model::M3uPlaylistItem,
    input: &crate::model::ConfigInput,
    raw_query: Option<&str>,
) -> Option<i64> {
    let mut catchup =
        resolve_m3u_catchup_properties(item.item_type, &item.time_shift, item.additional_properties.as_ref())?;
    let source_url = resolve_effective_source_url(&item.url, input).ok()?;
    apply_generated_archive_provider_template(input, source_url.as_ref(), &mut catchup);
    crate::iptv::m3u::resolve_m3u_catchup_start_ts(source_url.as_ref(), catchup.as_ref(), raw_query)
}

fn m3u_requested_catchup_start_ts(
    item: &shared::model::M3uPlaylistItem,
    input: Option<&crate::model::ConfigInput>,
    raw_query: Option<&str>,
) -> Option<i64> {
    input
        .and_then(|input| m3u_template_catchup_start_ts(item, input, raw_query))
        .or_else(|| crate::iptv::m3u::extract_m3u_catchup_start_ts(raw_query))
}

/// Whether a catch-up request is unavailable for this item: switched off, or
/// starting before its positive catch-up limit.
fn m3u_catchup_unavailable(
    item: &shared::model::M3uPlaylistItem,
    input: &crate::model::ConfigInput,
    raw_query: Option<&str>,
) -> bool {
    m3u_item_catchup_switched_off(item)
        || m3u_requested_catchup_start_ts(item, Some(input), raw_query)
            .is_some_and(|start_ts| m3u_catchup_outside_limit(item, start_ts))
}

/// Accept Flussonic archive routes when catchup-type is Flussonic, or when a row only has timeshift.
fn playlist_item_allows_flussonic_archive(item: &shared::model::M3uPlaylistItem) -> bool {
    if m3u_item_catchup_switched_off(item) {
        return false;
    }
    if playlist_item_native_flussonic_mode(item).is_some() {
        return true;
    }
    !item.time_shift.trim().is_empty()
        && item.additional_properties.as_ref().is_none_or(|props| match props {
            StreamProperties::Live(live) => live.catchup.as_ref().is_none_or(CatchupProperties::is_empty),
            _ => true,
        })
}

fn playlist_item_flussonic_mode_or_default(item: &shared::model::M3uPlaylistItem) -> Option<&'static str> {
    if m3u_item_catchup_switched_off(item) {
        return None;
    }
    playlist_item_native_flussonic_mode(item)
        .or_else(|| playlist_item_allows_flussonic_archive(item).then_some("flussonic"))
}

fn native_live_file_matches_mode(mode: &str, file: &str) -> bool {
    let supported = if mode == "flussonic-ts" {
        &["mpegts", "index.ts", "video.ts", "mono.ts"][..]
    } else {
        &["index.m3u8", "video.m3u8", "mono.m3u8"]
    };
    supported.iter().any(|supported_file| file.trim().eq_ignore_ascii_case(supported_file))
}

fn native_archive_matches_mode(mode: &str, archive: &FlussonicArchiveKind) -> bool {
    let expected_extension = if mode == "flussonic-ts" { ".ts" } else { HLS_EXT };
    matches!(mode, "flussonic" | "flussonic-ts") && archive.extension() == expected_extension
}

/// Whether an archive request start is inside the item's effective archive window.
/// Without a stated window the provider stays authoritative.
fn native_archive_within_window(item: &shared::model::M3uPlaylistItem, archive: &FlussonicArchiveKind) -> bool {
    let window = match &item.additional_properties {
        Some(StreamProperties::Live(live)) => live.catchup_window(),
        _ => None,
    };
    let Some(window_days) = window else {
        return true;
    };
    let now = chrono::Utc::now().timestamp();
    let start_ts = match archive {
        FlussonicArchiveKind::Archive { start, .. } | FlussonicArchiveKind::TimeshiftAbs { start, .. } => {
            match start.trim().parse::<i64>() {
                Ok(start) => start,
                Err(_) => return true,
            }
        }
        FlussonicArchiveKind::TimeshiftRel { ago, .. } => match ago.trim().parse::<i64>() {
            Ok(ago) => now.saturating_sub(ago),
            Err(_) => return true,
        },
    };
    let earliest = now.saturating_sub(i64::from(window_days).saturating_mul(86_400));
    start_ts >= earliest
}

fn apply_native_flussonic_archive(
    item: &shared::model::M3uPlaylistItem,
    input: &crate::model::ConfigInput,
    archive: &FlussonicArchiveKind,
) -> Result<(shared::model::M3uPlaylistItem, String), TuliproxError> {
    if !native_archive_within_window(item, archive) {
        return Err(TuliproxError::RepositoryM3u(
            "Native archive request outside the channel archive window".to_string(),
        ));
    }
    let source_url = resolve_effective_source_url(&item.url, input)?;
    let archive_url = build_provider_flussonic_archive_url(source_url.as_ref(), archive)
        .ok_or_else(|| TuliproxError::RepositoryM3u("Failed to build native Flussonic archive URL".to_string()))?;
    let mut catchup_item = item.clone();
    catchup_item.item_type = PlaylistItemType::Catchup;
    catchup_item.url = archive_url.into();
    Ok((catchup_item, archive.discriminator()))
}

/// Derives the provider archive template when a generated Flussonic bounded archive matches a provider mirror URL.
pub(crate) fn generated_archive_provider_template(
    input: &crate::model::ConfigInput,
    source_url: &str,
    catchup: &CatchupProperties,
) -> Option<Arc<str>> {
    catchup.flussonic_archive_max_duration_secs?;
    let stored_source = catchup.source.as_deref()?;
    let profile = input.get_resolve_provider(source_url)?;

    // Only the playback provider may replace a stored archive destination.
    if input.playback_provider.as_deref() != Some(profile.name.as_ref()) {
        return None;
    }

    let template = flussonic_bounded_archive_template(source_url)?;

    // An exact byte comparison verifies that the channel name, mirror base path, and signed query parameters match.
    (0..profile.urls.len())
        .any(|index| {
            tuliprox_core::model::resolve_provider_scheme_url_with_provider_index(
                &template,
                Some(Arc::clone(&profile)),
                index,
            )
            .is_ok_and(|(_, url)| url.as_ref() == stored_source)
        })
        .then(|| template.into())
}

/// Applies any playback-provider archive template override to `catchup` in place.
pub(crate) fn apply_generated_archive_provider_template(
    input: &crate::model::ConfigInput,
    source_url: &str,
    catchup: &mut Cow<'_, CatchupProperties>,
) {
    if let Some(template) = generated_archive_provider_template(input, source_url, catchup.as_ref()) {
        catchup.to_mut().source = Some(template);
    }
}

fn resolve_loaded_m3u_catchup(
    pli: &shared::model::M3uPlaylistItem,
    input: &crate::model::ConfigInput,
    raw_query: Option<&str>,
) -> Result<(shared::model::M3uPlaylistItem, String), TuliproxError> {
    if let Some(start_ts) = m3u_requested_catchup_start_ts(pli, Some(input), raw_query) {
        if m3u_catchup_outside_limit(pli, start_ts) {
            return Err(TuliproxError::RepositoryM3u(
                "M3U catchup start is outside the channel catchup limit".to_string(),
            ));
        }
    }
    let Some(mut catchup) =
        resolve_m3u_catchup_properties(pli.item_type, &pli.time_shift, pli.additional_properties.as_ref())
    else {
        if pli.item_type.is_live() {
            return Err(TuliproxError::RepositoryM3u("M3U catchup metadata missing".to_string()));
        }
        return Err(TuliproxError::RepositoryM3u("M3U catchup requested for non-live stream".to_string()));
    };
    let source_url = resolve_effective_source_url(&pli.url, input)?;
    apply_generated_archive_provider_template(input, source_url.as_ref(), &mut catchup);
    let Some(resolved) = resolve_m3u_catchup_url(source_url.as_ref(), catchup.as_ref(), raw_query)? else {
        return Err(TuliproxError::RepositoryM3u("M3U catchup mode cannot be proxied".to_string()));
    };

    let mut catchup_item = pli.clone();
    catchup_item.item_type = PlaylistItemType::Catchup;
    catchup_item.url = resolved.url.into();
    Ok((catchup_item, resolved.discriminator))
}

fn resolved_m3u_item_is_allowed(user: &ProxyUserCredentials, item_type: PlaylistItemType) -> bool {
    user.allows_item_type(item_type)
}

async fn resolve_m3u_stream_item_and_target(
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
    req_virtual_id: u32,
) -> Result<(shared::model::M3uPlaylistItem, ResolvedStreamTarget), std::io::Error> {
    let resolved_target =
        classify_virtual_id(app_config, playlists, target, shared::model::VirtualId::new(req_virtual_id)).await;
    let pli_res = m3u_get_item_for_stream_id(req_virtual_id, app_config.as_ref(), playlists, target).await;
    let pli = match pli_res {
        Ok(pli) => pli,
        Err(err) => match &resolved_target {
            ResolvedStreamTarget::Group(group) => member_to_m3u_item(group, 0),
            ResolvedStreamTarget::Member { group, index } => member_to_m3u_item(group, *index),
            ResolvedStreamTarget::Item => return Err(err),
        },
    };
    Ok((pli, resolved_target))
}

fn live_group_playback_source(resolved_target: &ResolvedStreamTarget) -> Option<PlaybackSource<'static>> {
    match resolved_target {
        ResolvedStreamTarget::Group(group) => Some(PlaybackSource::Group {
            group: Arc::clone(group),
            mode: tuliprox_session::failover_group::SelectionMode::Live,
            prefer: None,
            member_requested: false,
        }),
        ResolvedStreamTarget::Member { group, index } => Some(PlaybackSource::Group {
            group: Arc::clone(group),
            mode: tuliprox_session::failover_group::SelectionMode::Live,
            prefer: Some(*index),
            member_requested: true,
        }),
        ResolvedStreamTarget::Item => None,
    }
}

/// The group member that should serve an archive request starting at `start_ts`; `pli` when the target is no
/// group or no member qualifies.
fn archive_member_item(
    app_state: &AppState,
    target: &ConfigTarget,
    resolved_target: &ResolvedStreamTarget,
    pli: shared::model::M3uPlaylistItem,
    start_ts: i64,
    bypass_maintenance: bool,
) -> shared::model::M3uPlaylistItem {
    if let Some(group) = resolved_target.group() {
        let order = archive_member_order(app_state, target, group, start_ts, bypass_maintenance);
        if let Some(&best_idx) = order.first() {
            return member_to_m3u_item(group, best_idx);
        }
    }
    pli
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(in crate::api) async fn m3u_api_stream(
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    fingerprint: &Fingerprint,
    req_headers: &axum::http::HeaderMap,
    app_state: &Arc<AppState>,
    stream_req: ApiStreamRequest<'_>,
    raw_query: Option<&str>,
    is_head: bool,
) -> impl IntoResponse + Send {
    let _user_guard = app_state.app_config.file_locks.write_lock_str(&user.username).await;

    let target_name = &target.name;
    if !target.has_output(TargetType::M3u) {
        debug!("Target has no m3u playlist {target_name}");
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }

    if let Some((req_virtual_id, archive)) = parse_flat_flussonic_archive(stream_req.stream_id) {
        let pli = match m3u_get_item_for_stream_id(req_virtual_id, &app_state.app_config, &app_state.playlists, &target)
            .await
        {
            Ok(pli) => pli,
            Err(err) => {
                error!("Failed to read M3U item for native archive stream id {req_virtual_id}: {err}");
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
        };
        if m3u_item_catchup_switched_off(&pli) {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        }
        let Some(mode) = playlist_item_flussonic_mode_or_default(&pli) else {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        };
        if !native_archive_matches_mode(mode, &archive) {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }
        let input = try_option_bad_request!(
            app_state.app_config.get_input_by_name(&pli.input_name),
            true,
            format!("Can't find input {} for target {target_name}, stream_id {}", pli.input_name, pli.virtual_id)
        );
        if !native_archive_within_window(&pli, &archive) {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        }
        let (resolved_pli, discriminator) = match apply_native_flussonic_archive(&pli, &input, &archive) {
            Ok(result) => result,
            Err(err) => {
                debug!("Failed to resolve native M3U archive: {}", sanitize_sensitive_info(&err.to_string()));
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }
        };
        return m3u_api_stream_loaded(
            user,
            target,
            fingerprint,
            req_headers,
            app_state,
            resolved_pli,
            input,
            Some(archive.extension()),
            Some(&discriminator),
            None,
            None,
            None,
            false,
            is_head,
            None,
        )
        .await
        .into_response();
    }

    let (action_stream_id, stream_ext) = separate_number_and_remainder(stream_req.stream_id);
    let req_virtual_id: u32 = try_result_bad_request!(action_stream_id.trim().parse());
    let (pli, resolved_target) =
        match resolve_m3u_stream_item_and_target(&app_state.app_config, &app_state.playlists, &target, req_virtual_id)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                error!("Failed to read m3u item for stream id {req_virtual_id}: {err}");
                if stream_ext == Some(HLS_EXT) {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                return crate::api::model::create_custom_video_stream_response(
                    &app_state.provider_stream_ctx(),
                    &fingerprint.addr,
                    crate::api::model::CustomVideoStreamType::ChannelUnavailable,
                )
                .into_response();
            }
        };

    let (resolved_pli, archive_discriminator, input) = if has_m3u_catchup_marker(raw_query) {
        let start_ts = m3u_requested_catchup_start_ts(
            &pli,
            app_state.app_config.get_input_by_name(&pli.input_name).as_deref(),
            raw_query,
        )
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
        let catchup_pli =
            archive_member_item(app_state, &target, &resolved_target, pli, start_ts, user.is_recording_proxy_user());
        let input = try_option_bad_request!(
            app_state.app_config.get_input_by_name(&catchup_pli.input_name),
            true,
            format!(
                "Can't find input {} for target {target_name}, stream_id {}",
                catchup_pli.input_name, catchup_pli.virtual_id
            )
        );
        match resolve_loaded_m3u_catchup(&catchup_pli, &input, raw_query) {
            Ok((item, discriminator)) => (item, Some(discriminator), input),
            Err(err) => {
                debug!("Failed to resolve M3U catchup request: {}", sanitize_sensitive_info(&err.to_string()));
                return if m3u_catchup_unavailable(&catchup_pli, &input, raw_query) {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                } else {
                    axum::http::StatusCode::BAD_REQUEST.into_response()
                };
            }
        }
    } else {
        let input = try_option_bad_request!(
            app_state.app_config.get_input_by_name(&pli.input_name),
            true,
            format!("Can't find input {} for target {target_name}, stream_id {}", pli.input_name, pli.virtual_id)
        );
        (pli, None, input)
    };
    let source = if archive_discriminator.is_some() { None } else { live_group_playback_source(&resolved_target) };
    let dedicated = crate::api::api_utils::is_dedicated_requested(raw_query);
    m3u_api_stream_loaded_dedicated(
        user,
        target,
        fingerprint,
        req_headers,
        app_state,
        resolved_pli,
        input,
        stream_ext,
        archive_discriminator.as_deref(),
        None,
        source,
        Some(resolved_target),
        false,
        dedicated,
        is_head,
        None,
    )
    .await
    .into_response()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn m3u_api_stream_nested(
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    fingerprint: &Fingerprint,
    req_headers: &axum::http::HeaderMap,
    app_state: &Arc<AppState>,
    stream_req: ApiStreamRequest<'_>,
    file: &str,
    raw_query: Option<&str>,
    is_head: bool,
) -> impl IntoResponse + Send {
    let _user_guard = app_state.app_config.file_locks.write_lock_str(&user.username).await;
    if !target.has_output(TargetType::M3u) {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    let req_virtual_id: u32 = try_result_bad_request!(stream_req.stream_id.trim().parse());
    let (pli, resolved_target) =
        match resolve_m3u_stream_item_and_target(&app_state.app_config, &app_state.playlists, &target, req_virtual_id)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                error!("Failed to read M3U item for nested stream id {req_virtual_id}: {err}");
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
        };
    let stream_ext = extract_extension_from_url(file);
    let archive = parse_flussonic_archive_file(file);
    let is_catchup = archive.is_none() && is_flussonic_live_file(file) && has_m3u_catchup_marker(raw_query);
    // Archive and catch-up requests of a group are served by the member that holds the archive.
    let archive_start_ts = match &archive {
        Some(FlussonicArchiveKind::Archive { start, .. } | FlussonicArchiveKind::TimeshiftAbs { start, .. }) => {
            Some(start.parse::<i64>().unwrap_or_else(|_| chrono::Utc::now().timestamp()))
        }
        Some(FlussonicArchiveKind::TimeshiftRel { ago, .. }) => {
            Some(chrono::Utc::now().timestamp().saturating_sub(ago.parse::<i64>().unwrap_or(0)))
        }
        None if is_catchup => Some(
            m3u_requested_catchup_start_ts(
                &pli,
                app_state.app_config.get_input_by_name(&pli.input_name).as_deref(),
                raw_query,
            )
            .unwrap_or_else(|| chrono::Utc::now().timestamp()),
        ),
        None => None,
    };
    let pli = match archive_start_ts {
        Some(start_ts) => {
            archive_member_item(app_state, &target, &resolved_target, pli, start_ts, user.is_recording_proxy_user())
        }
        None => pli,
    };
    let input = try_option_bad_request!(
        app_state.app_config.get_input_by_name(&pli.input_name),
        true,
        format!("Can't find input {} for target {}, stream_id {}", pli.input_name, target.name, pli.virtual_id)
    );
    let catchup_switched_off = m3u_item_catchup_switched_off(&pli);
    let catchup_outside_limit = archive_start_ts.is_some_and(|start_ts| m3u_catchup_outside_limit(&pli, start_ts));
    let is_archive_request = archive.is_some();
    let resolved = if let Some(archive) = archive {
        if catchup_switched_off {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        }
        let Some(mode) = playlist_item_flussonic_mode_or_default(&pli) else {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        };
        if !native_archive_matches_mode(mode, &archive) {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }
        apply_native_flussonic_archive(&pli, &input, &archive).map(|(item, discriminator)| (item, Some(discriminator)))
    } else if is_flussonic_live_file(file) {
        if is_catchup && catchup_switched_off {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        }
        if catchup_switched_off {
            Ok((pli, None))
        } else {
            let Some(mode) = playlist_item_flussonic_mode_or_default(&pli) else {
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            };
            if !native_live_file_matches_mode(mode, file) {
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }
            if is_catchup {
                resolve_loaded_m3u_catchup(&pli, &input, raw_query)
                    .map(|(item, discriminator)| (item, Some(discriminator)))
            } else {
                Ok((pli, None))
            }
        }
    } else {
        Err(TuliproxError::RepositoryM3u(format!("Unsupported nested M3U stream file: {file}")))
    };
    let (resolved_pli, archive_discriminator) = match resolved {
        Ok(result) => result,
        Err(err) => {
            debug!("Failed to resolve nested M3U stream: {}", sanitize_sensitive_info(&err.to_string()));
            return if (is_archive_request || is_catchup) && (catchup_switched_off || catchup_outside_limit) {
                axum::http::StatusCode::NOT_FOUND.into_response()
            } else {
                axum::http::StatusCode::BAD_REQUEST.into_response()
            };
        }
    };
    let source = if archive_discriminator.is_some() { None } else { live_group_playback_source(&resolved_target) };
    let dedicated = crate::api::api_utils::is_dedicated_requested(raw_query);
    m3u_api_stream_loaded_dedicated(
        user,
        target,
        fingerprint,
        req_headers,
        app_state,
        resolved_pli,
        input,
        stream_ext,
        archive_discriminator.as_deref(),
        None,
        source,
        Some(resolved_target),
        false,
        dedicated,
        is_head,
        None,
    )
    .await
    .into_response()
}

#[allow(clippy::too_many_lines)]
async fn m3u_api_catchup(
    fingerprint: Fingerprint,
    method: axum::http::Method,
    req_headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    axum::extract::Path(token): axum::extract::Path<String>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let secret = app_state.get_encrypt_secret();
    let decoded = match decode_m3u_catchup_token(&secret, &token) {
        Ok(decoded) => decoded,
        Err(err) => {
            debug!("Invalid M3U catchup token: {err}");
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }
    };
    let Some((user, target)) = app_state.app_config.get_target_for_username(&decoded.username) else {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    };
    if target.id != decoded.target_id || !decoded.matches_credentials(&secret, &user.username, &user.password) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    let M3uCatchupToken { virtual_id, .. } = decoded;
    let user = match app_state.check_network_access(&user, &fingerprint) {
        Ok(user) => user,
        Err(err) => return err.into_player_response(app_state.app_config.get_auth_error_status()),
    };
    if user.permission_denied(&app_state.app_config) || !target.has_output(TargetType::M3u) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    let _user_guard = app_state.app_config.file_locks.write_lock_str(&user.username).await;

    let pli = try_result_not_found!(
        m3u_get_item_for_stream_id(virtual_id, &app_state.app_config, &app_state.playlists, &target).await,
        true,
        format!("Failed to read m3u item for stream id {virtual_id}")
    );

    let classified = classify_virtual_id(
        &app_state.app_config,
        &app_state.playlists,
        &target,
        shared::model::VirtualId::new(virtual_id),
    )
    .await;

    let candidates: Vec<shared::model::M3uPlaylistItem> = if let Some(group) = classified.group() {
        let start_ts = m3u_requested_catchup_start_ts(
            &pli,
            app_state.app_config.get_input_by_name(&pli.input_name).as_deref(),
            raw_query.as_deref(),
        )
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
        let order = archive_member_order(&app_state, &target, group, start_ts, user.is_recording_proxy_user());
        if order.is_empty() {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        }
        order.into_iter().map(|idx| member_to_m3u_item(group, idx)).collect()
    } else {
        vec![pli]
    };

    // Resolved once here: every candidate attempt and its failure cleanup
    // use this identity, even if a concurrent header request binds meanwhile.
    let identity =
        app_state.active_users.request_identity(&user.username, &fingerprint, method == axum::http::Method::HEAD).await;
    let num_candidates = candidates.len();
    let mut last_response = None;
    for (cand_idx, cand_pli) in candidates.into_iter().enumerate() {
        let is_last = cand_idx + 1 == num_candidates;
        let Some(input) = app_state.app_config.get_input_by_name(&cand_pli.input_name) else {
            if is_last {
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }
            continue;
        };
        let (resolved_pli, archive_discriminator) =
            match resolve_loaded_m3u_catchup(&cand_pli, &input, raw_query.as_deref()) {
                Ok(result) => result,
                Err(err) => {
                    debug!(
                        "Failed to resolve M3U catchup token request: {}",
                        sanitize_sensitive_info(&err.to_string())
                    );
                    if is_last {
                        return if m3u_catchup_unavailable(&cand_pli, &input, raw_query.as_deref()) {
                            axum::http::StatusCode::NOT_FOUND.into_response()
                        } else {
                            axum::http::StatusCode::BAD_REQUEST.into_response()
                        };
                    }
                    continue;
                }
            };
        if !resolved_m3u_item_is_allowed(user.as_ref(), resolved_pli.item_type) {
            return axum::http::StatusCode::FORBIDDEN.into_response();
        }

        let outcome = m3u_api_stream_loaded(
            user.clone(),
            target.clone(),
            &fingerprint,
            &req_headers,
            &app_state,
            resolved_pli,
            input,
            None,
            Some(&archive_discriminator),
            None,
            None,
            Some(classified.clone()),
            false,
            method == axum::http::Method::HEAD,
            Some(&identity),
        )
        .await;

        if outcome.is_success() || is_last {
            return outcome.into_response();
        }

        // A failed HEAD probe stays read-only: no binding, no failure handling.
        if method != axum::http::Method::HEAD {
            let session_vid = classified.group().map_or(cand_pli.virtual_id.get(), |g| g.group_vid.get());
            let session_key =
                create_m3u_catchup_session_key(&identity, &user.username, session_vid, &archive_discriminator);
            handle_stream_failure_for_group(
                &app_state,
                &user.username,
                session_key.as_str(),
                outcome.failure_class,
                classified.group().map(|g| &**g),
                cand_pli.virtual_id,
            )
            .await;
            app_state.active_users.rebind_identity(&user.username, &fingerprint, &identity).await;
        }
        last_response = Some(outcome.into_response());
    }

    last_response.unwrap_or_else(|| axum::http::StatusCode::BAD_REQUEST.into_response())
}

fn m3u_api_resource_auth(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    api_req: &UserApiRequest,
    username: &str,
    password: &str,
) -> Result<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>), ApiUserAuthError> {
    let (user, target) =
        get_user_target_by_credentials(username, password, api_req, app_state).ok_or(ApiUserAuthError::AuthFailed)?;
    let ctx = app_state.resolve_api_user_context(&user, target, fingerprint.clone())?;
    Ok((ctx.user, ctx.target))
}

async fn m3u_api_resource(
    fingerprint: Fingerprint,
    req_headers: axum::http::HeaderMap,
    axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
    axum::extract::Path((username, password, stream_id, resource)): axum::extract::Path<(
        String,
        String,
        String,
        String,
    )>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let Ok(m3u_stream_id) = stream_id.parse::<u32>() else {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    };
    let auth_status = app_state.app_config.get_auth_error_status();
    let (user, target) = match m3u_api_resource_auth(&fingerprint, &app_state, &api_req, &username, &password) {
        Ok(ctx) => ctx,
        Err(e) => return e.into_player_response(auth_status),
    };

    let target_name = &target.name;
    if !target.has_output(TargetType::M3u) {
        debug!("Target has no m3u playlist {target_name}");
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    let m3u_item =
        match m3u_get_item_for_stream_id(m3u_stream_id, &app_state.app_config, &app_state.playlists, &target).await {
            Ok(item) => item,
            Err(err) => {
                error!("Failed to get m3u url: {}", sanitize_sensitive_info(&err.to_string()));
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
        };

    if !user.allows_item_type(m3u_item.item_type)
        || !(user.t_filter.is_none() || user.allows_content(&shared::model::PlaylistItem::from(&m3u_item)))
    {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    if !shared::model::is_resource_field_name(&resource) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    let stream_url = m3u_item.get_field(resource.as_str());
    match stream_url {
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
        Some(url) => {
            if user.proxy.is_redirect(m3u_item.item_type) || target.is_force_redirect(m3u_item.item_type) {
                let input = app_state.app_config.get_input_by_member_name(&m3u_item.input_name);
                let redirect_url = crate::api::api_utils::resolve_redirect_location(input.as_deref(), &url);
                match redirect_url {
                    Ok(redirect_url) => {
                        let item = RedirectSigningItem {
                            input_name: &m3u_item.input_name,
                            provider_id: m3u_item.get_provider_id(),
                            virtual_id: m3u_item.virtual_id.get(),
                            username: &user.username,
                            client_ip: &fingerprint.client_ip,
                        };
                        resource_redirect_or_proxy(
                            &app_state,
                            redirect_url.as_ref(),
                            &req_headers,
                            input.as_deref(),
                            Some(item),
                        )
                        .await
                    }
                    Err(err) => {
                        error!("Failed to resolve redirect url: {}", sanitize_sensitive_info(&err.to_string()));
                        axum::http::StatusCode::BAD_REQUEST.into_response()
                    }
                }
            } else {
                // The response narrows the input to the resource origin itself; passing the input of
                // the item keeps that decision in one place.
                let input = app_state.app_config.get_input_by_name(&m3u_item.input_name);
                resource_proxy_response(&app_state, &url, &req_headers, input.as_deref()).await
            }
        }
    }
}

macro_rules! create_m3u_api_stream {
    ($fn_name:ident, $context:expr) => {
        async fn $fn_name(
            fingerprint: Fingerprint,
            req_headers: axum::http::HeaderMap,
            axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
            axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
            axum::extract::Path((username, password, stream_id)): axum::extract::Path<(String, String, String)>,
            axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
            method: axum::http::Method,
        ) -> impl IntoResponse + Send {
            let stream_req = ApiStreamRequest::from($context, &username, &password, &stream_id, "");
            let auth_status = app_state.app_config.get_auth_error_status();
            match m3u_api_stream_network_auth(&fingerprint, &app_state, &api_req, &stream_req) {
                Ok((user, target)) => m3u_api_stream(
                    user,
                    target,
                    &fingerprint,
                    &req_headers,
                    &app_state,
                    stream_req,
                    raw_query.as_deref(),
                    method == axum::http::Method::HEAD,
                )
                .await
                .into_response(),
                Err(e) => e.into_player_response(auth_status),
            }
        }
    };
}

macro_rules! create_nested_m3u_api_stream {
    ($fn_name:ident, $context:expr) => {
        async fn $fn_name(
            fingerprint: Fingerprint,
            req_headers: axum::http::HeaderMap,
            axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
            axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
            axum::extract::Path((username, password, stream_id, file)): axum::extract::Path<(
                String,
                String,
                String,
                String,
            )>,
            axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
            method: axum::http::Method,
        ) -> impl IntoResponse + Send {
            let stream_req = ApiStreamRequest::from($context, &username, &password, &stream_id, "");
            let auth_status = app_state.app_config.get_auth_error_status();
            match m3u_api_stream_network_auth(&fingerprint, &app_state, &api_req, &stream_req) {
                Ok((user, target)) => m3u_api_stream_nested(
                    user,
                    target,
                    &fingerprint,
                    &req_headers,
                    &app_state,
                    stream_req,
                    &file,
                    raw_query.as_deref(),
                    method == axum::http::Method::HEAD,
                )
                .await
                .into_response(),
                Err(err) => err.into_player_response(auth_status),
            }
        }
    };
}

create_m3u_api_stream!(m3u_api_live_stream_alt, ApiStreamContext::LiveAlt);
create_m3u_api_stream!(m3u_api_live_stream, ApiStreamContext::Live);
create_m3u_api_stream!(m3u_api_series_stream, ApiStreamContext::Series);
create_m3u_api_stream!(m3u_api_movie_stream, ApiStreamContext::Movie);
create_nested_m3u_api_stream!(m3u_api_live_stream_alt_nested, ApiStreamContext::LiveAlt);
create_nested_m3u_api_stream!(m3u_api_live_stream_nested, ApiStreamContext::Live);

macro_rules! register_m3u_api_routes {
    ($router:expr, [$($path:expr),*]) => {{
        $router
        $(
            .route(&format!("/{}", $path), axum::routing::get(m3u_api_get).post(m3u_api_post))
            // $cfg.service(web::resource(format!("/{}", $path)).route(web::get().to(m3u_api_get)).route(web::post().to(m3u_api_post)));
        )*
    }};
}

pub fn m3u_api_register() -> axum::Router<Arc<AppState>> {
    let mut router = axum::Router::new();
    router = register_m3u_api_routes!(router, ["get.php", "apiget", "m3u"]);
    router = router.route(shared::utils::ROUTE_M3U_CATCHUP, axum::routing::get(m3u_api_catchup));
    router = router
        .route(shared::utils::ROUTE_M3U_STREAM_ALT, axum::routing::get(m3u_api_live_stream_alt))
        .route(shared::utils::ROUTE_M3U_STREAM_LIVE, axum::routing::get(m3u_api_live_stream))
        .route(shared::utils::ROUTE_M3U_STREAM_MOVIE, axum::routing::get(m3u_api_movie_stream))
        .route(shared::utils::ROUTE_M3U_STREAM_SERIES, axum::routing::get(m3u_api_series_stream))
        .route(shared::utils::ROUTE_M3U_STREAM_ALT_NESTED, axum::routing::get(m3u_api_live_stream_alt_nested))
        .route(shared::utils::ROUTE_M3U_STREAM_LIVE_NESTED, axum::routing::get(m3u_api_live_stream_nested));

    router.route(shared::utils::ROUTE_M3U_RESOURCE, axum::routing::get(m3u_api_resource))
}

#[cfg(test)]
mod tests {
    use super::{
        apply_native_flussonic_archive, effective_playback_extension, m3u_item_catchup_switched_off,
        native_archive_matches_mode, native_live_file_matches_mode, playlist_item_allows_flussonic_archive,
        playlist_item_flussonic_mode_or_default, playlist_item_native_flussonic_mode, resolve_loaded_m3u_catchup,
        resolve_m3u_catchup_properties, resolved_m3u_item_is_allowed,
    };
    use crate::{
        api::model::UserApiRequest,
        iptv::m3u::{parse_flussonic_archive_file, FlussonicArchiveKind},
        model::{ConfigInput, ProxyUserCredentials},
    };
    use shared::{
        error::TuliproxError,
        model::{
            CatchupProperties, ClusterFlags, LiveStreamProperties, M3uPlaylistItem, PlaylistItemType, StreamProperties,
            VirtualId,
        },
        utils::Internable,
    };
    use std::{borrow::Cow, sync::Arc};

    #[test]
    fn post_query_only_request_prefers_query_when_form_is_missing() {
        let api_query_req = UserApiRequest {
            username: String::from("query-user"),
            password: String::from("query-pass"),
            content_type: String::from("m3u_plus"),
            ..UserApiRequest::default()
        };

        let api_req = UserApiRequest::merge_query_over_form(&api_query_req, None);

        assert_eq!(api_req.username, "query-user");
        assert_eq!(api_req.password, "query-pass");
        assert_eq!(api_req.content_type, "m3u_plus");
    }

    #[test]
    fn post_request_prefers_query_over_form() {
        let api_query_req = UserApiRequest {
            username: String::from("query-user"),
            content_type: String::from("query-type"),
            ..UserApiRequest::default()
        };
        let form_req = UserApiRequest {
            username: String::from("form-user"),
            content_type: String::from("form-type"),
            ..UserApiRequest::default()
        };

        let api_req = UserApiRequest::merge_query_over_form(&api_query_req, Some(&form_req));

        assert_eq!(api_req.username, "query-user");
        assert_eq!(api_req.content_type, "query-type");
    }

    #[test]
    fn resolved_catchup_item_requires_rechecked_permissions() {
        let mut user = ProxyUserCredentials::default();
        user.output_clusters = ClusterFlags::Live;

        assert!(!resolved_m3u_item_is_allowed(&user, PlaylistItemType::Catchup));
    }

    #[test]
    fn catchup_uses_resolved_upstream_transport() {
        assert_eq!(
            effective_playback_extension(
                PlaylistItemType::Catchup,
                "http://provider/ch/timeshift_abs-1.ts",
                Some(".m3u8")
            ),
            Some(".ts")
        );
        assert_eq!(
            effective_playback_extension(
                PlaylistItemType::Catchup,
                "http://provider/ch/timeshift_abs-1.m3u8",
                Some(".ts")
            ),
            Some(".m3u8")
        );
        assert_eq!(
            effective_playback_extension(PlaylistItemType::Live, "http://provider/ch/index.m3u8", Some(".ts")),
            Some(".ts")
        );
    }

    #[test]
    fn timeshift_only_live_items_derive_flussonic_catchup() -> Result<(), &'static str> {
        let time_shift = Arc::<str>::from("3");
        for item_type in [PlaylistItemType::Live, PlaylistItemType::LiveHls] {
            let catchup = resolve_m3u_catchup_properties(item_type, &time_shift, None)
                .ok_or("live timeshift item did not derive catchup")?;
            assert_eq!(catchup.mode.as_deref(), Some("fs"));
            assert_eq!(catchup.days.as_deref(), Some("3"));
        }
        Ok(())
    }

    #[test]
    fn timeshift_only_non_live_item_does_not_derive_catchup() {
        let time_shift = Arc::<str>::from("3");
        assert!(resolve_m3u_catchup_properties(PlaylistItemType::Video, &time_shift, None).is_none());
    }

    #[test]
    fn explicit_live_catchup_takes_precedence_over_timeshift_fallback() -> Result<(), &'static str> {
        let explicit = CatchupProperties { mode: Some(Arc::<str>::from("shift")), ..CatchupProperties::default() };
        let properties = StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup: Some(explicit),
            ..LiveStreamProperties::default()
        }));
        let time_shift = Arc::<str>::from("3");

        let catchup = resolve_m3u_catchup_properties(PlaylistItemType::LiveHls, &time_shift, Some(&properties))
            .ok_or("explicit catchup was not resolved")?;

        assert!(matches!(catchup, Cow::Borrowed(_)));
        assert_eq!(catchup.mode.as_deref(), Some("shift"));
        Ok(())
    }

    #[test]
    fn switched_off_live_item_does_not_derive_catchup_from_timeshift() {
        let properties = StreamProperties::Live(Box::new(LiveStreamProperties {
            tv_archive: Some(0),
            tv_archive_duration: Some(0),
            catchup_disabled: true,
            ..LiveStreamProperties::default()
        }));
        let time_shift = Arc::<str>::from("3");
        assert!(resolve_m3u_catchup_properties(PlaylistItemType::Live, &time_shift, Some(&properties)).is_none());

        let mut item = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8?token=abc");
        item.additional_properties = Some(properties);
        assert!(m3u_item_catchup_switched_off(&item));
        assert!(!playlist_item_allows_flussonic_archive(&item));
    }

    #[test]
    fn switched_off_marker_wins_over_native_flussonic_catchup() {
        let mut item = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8?token=abc");
        let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() else {
            panic!("expected live properties");
        };
        live.catchup_disabled = true;
        assert!(m3u_item_catchup_switched_off(&item));
        assert_eq!(playlist_item_native_flussonic_mode(&item), Some("flussonic"));
        assert_eq!(playlist_item_flussonic_mode_or_default(&item), None);
        assert!(!playlist_item_allows_flussonic_archive(&item));
    }

    #[tokio::test]
    async fn nested_archive_for_switched_off_member_returns_not_found() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .without_plain_channel()
            .with_member_archives(&[None, Some(7)])
            .with_member_catchup_modes(&[None, Some("flussonic")])
            .with_member_catchup_disabled(&[false, true])
            .build()
            .await;
        let member_vid = env.group_record.members[1].member_vid.get();
        let start_ts = chrono::Utc::now().timestamp() - 3600;
        let res = env.get(&format!("/m3u-stream/viewer/secret/{member_vid}/archive-{start_ts}-3600.m3u8")).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn nested_flussonic_live_file_of_switched_off_member_serves_live() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .hls()
            .without_plain_channel()
            .with_member_archives(&[None, Some(7)])
            .with_member_catchup_modes(&[None, Some("flussonic")])
            .with_member_catchup_disabled(&[false, true])
            .build()
            .await;
        let member_vid = env.group_record.members[1].member_vid.get();
        let res = env.get(&format!("/m3u-stream/viewer/secret/{member_vid}/index.m3u8")).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[test]
    fn provider_zero_archive_without_marker_still_derives_timeshift_catchup() {
        let properties = StreamProperties::Live(Box::new(LiveStreamProperties {
            tv_archive: Some(0),
            tv_archive_duration: Some(0),
            ..LiveStreamProperties::default()
        }));
        let time_shift = Arc::<str>::from("3");
        let catchup = resolve_m3u_catchup_properties(PlaylistItemType::Live, &time_shift, Some(&properties))
            .expect("provider zero archive must still derive catchup from timeshift");
        assert_eq!(catchup.days.as_deref(), Some("3"));

        let mut item = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8?token=abc");
        item.additional_properties = Some(properties);
        assert!(!m3u_item_catchup_switched_off(&item));
        assert!(playlist_item_allows_flussonic_archive(&item));
    }

    fn native_flussonic_item(mode: &str, url: &str) -> M3uPlaylistItem {
        M3uPlaylistItem {
            virtual_id: VirtualId::new(59),
            provider_id: "59".intern(),
            name: "Channel".intern(),
            chno: 0,
            logo: "".intern(),
            logo_small: "".intern(),
            group: "Live".intern(),
            title: "Channel".intern(),
            parent_code: "".intern(),
            audio_track: "".intern(),
            time_shift: "3".intern(),
            rec: "".intern(),
            url: url.intern(),
            epg_channel_id: None,
            input_name: "input".intern(),
            item_type: PlaylistItemType::Live,
            t_stream_url: "".intern(),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: 0,
            additional_properties: Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                catchup: Some(CatchupProperties { catchup_type: Some(mode.intern()), ..CatchupProperties::default() }),
                ..LiveStreamProperties::default()
            }))),
            input_stream_id: "59".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    #[test]
    fn native_archive_resolution_handles_hls_and_ts() -> Result<(), shared::error::TuliproxError> {
        let hls_item = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8?token=abc");
        assert_eq!(playlist_item_native_flussonic_mode(&hls_item), Some("flussonic"));
        let (hls_archive, discriminator) = apply_native_flussonic_archive(
            &hls_item,
            &ConfigInput::default(),
            &FlussonicArchiveKind::Archive {
                start: "1784898000".to_string(),
                duration: "3600".to_string(),
                extension: ".m3u8",
            },
        )?;
        assert_eq!(hls_archive.item_type, PlaylistItemType::Catchup);
        assert_eq!(hls_archive.url.as_ref(), "http://provider/ch/index-1784898000-3600.m3u8?token=abc");
        assert_eq!(discriminator, "archive|1784898000|3600|.m3u8");

        let ts_item = native_flussonic_item("flussonic-ts", "http://provider/ch/channel.ts?token=abc");
        let (ts_archive, _) = apply_native_flussonic_archive(
            &ts_item,
            &ConfigInput::default(),
            &FlussonicArchiveKind::TimeshiftAbs { start: "1784898000".to_string(), extension: ".ts" },
        )?;
        assert_eq!(ts_archive.url.as_ref(), "http://provider/ch/timeshift_abs-1784898000.ts?token=abc");
        Ok(())
    }

    #[test]
    fn native_archive_outside_effective_window_is_refused() {
        let now = chrono::Utc::now().timestamp();
        let mut item = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8?token=abc");
        let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() else {
            panic!("expected live properties");
        };
        live.tv_archive = Some(1);
        live.tv_archive_duration = Some(7);
        assert!(live.set_catchup_days(1));
        assert_eq!(live.catchup_window(), Some(1));

        let outside = FlussonicArchiveKind::Archive {
            start: (now - 2 * 86_400).to_string(),
            duration: "3600".to_string(),
            extension: ".m3u8",
        };
        assert!(apply_native_flussonic_archive(&item, &ConfigInput::default(), &outside).is_err());

        let inside = FlussonicArchiveKind::Archive {
            start: (now - 3600).to_string(),
            duration: "3600".to_string(),
            extension: ".m3u8",
        };
        let (resolved, _) =
            apply_native_flussonic_archive(&item, &ConfigInput::default(), &inside).expect("inside window");
        assert_eq!(resolved.item_type, PlaylistItemType::Catchup);

        let rel_outside = FlussonicArchiveKind::TimeshiftRel { ago: "172800".to_string(), extension: ".m3u8" };
        assert!(apply_native_flussonic_archive(&item, &ConfigInput::default(), &rel_outside).is_err());
        let rel_inside = FlussonicArchiveKind::TimeshiftRel { ago: "3600".to_string(), extension: ".m3u8" };
        assert!(apply_native_flussonic_archive(&item, &ConfigInput::default(), &rel_inside).is_ok());

        // Without a stated window the provider stays authoritative.
        let mut unlimited = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8?token=abc");
        if let Some(StreamProperties::Live(live)) = unlimited.additional_properties.as_mut() {
            live.tv_archive = None;
            live.tv_archive_duration = None;
            live.catchup = Some(CatchupProperties { catchup_type: Some("flussonic".intern()), ..Default::default() });
        }
        assert!(apply_native_flussonic_archive(&unlimited, &ConfigInput::default(), &outside).is_ok());
    }

    #[test]
    fn native_archive_mode_is_not_inferred_from_timeshift_alone() {
        let mut item = native_flussonic_item("append", "http://provider/ch/index.m3u8");
        item.time_shift = "7".intern();
        assert_eq!(playlist_item_native_flussonic_mode(&item), None);
    }

    #[test]
    fn native_archive_fallback_is_not_inferred_from_append_days() {
        let mut item = native_flussonic_item("append", "http://provider/ch/index.m3u8");
        item.time_shift = "".intern();
        if let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() {
            if let Some(catchup) = live.catchup.as_mut() {
                catchup.days = Some("7".intern());
            }
        }
        assert!(!playlist_item_allows_flussonic_archive(&item));
    }

    #[test]
    fn native_paths_must_match_declared_transport() {
        assert!(native_live_file_matches_mode("flussonic", "index.m3u8"));
        assert!(!native_live_file_matches_mode("flussonic", "mpegts"));
        assert!(native_live_file_matches_mode("flussonic-ts", "mpegts"));
        assert!(!native_live_file_matches_mode("flussonic-ts", "index.m3u8"));

        assert!(native_archive_matches_mode(
            "flussonic",
            &FlussonicArchiveKind::Archive {
                start: "1784898000".to_string(),
                duration: "3600".to_string(),
                extension: ".m3u8",
            }
        ));
        assert!(!native_archive_matches_mode(
            "flussonic-ts",
            &FlussonicArchiveKind::Archive {
                start: "1784898000".to_string(),
                duration: "3600".to_string(),
                extension: ".m3u8",
            }
        ));
        assert!(native_archive_matches_mode(
            "flussonic-ts",
            &FlussonicArchiveKind::TimeshiftAbs { start: "1784898000".to_string(), extension: ".ts" }
        ));
    }

    #[test]
    fn nested_archive_file_is_parsed_and_checked_against_transport() {
        let archive = parse_flussonic_archive_file("timeshift_abs-1784898000.ts");
        assert!(archive.as_ref().is_some_and(|value| native_archive_matches_mode("flussonic-ts", value)));
        assert!(!archive.as_ref().is_some_and(|value| native_archive_matches_mode("flussonic", value)));

        for file in ["archive-1784898000-3600.ts", "timeshift_rel-120.ts"] {
            let archive = parse_flussonic_archive_file(file);
            assert!(archive.as_ref().is_some_and(|value| native_archive_matches_mode("flussonic-ts", value)));
            assert!(!archive.as_ref().is_some_and(|value| native_archive_matches_mode("flussonic", value)));
        }
    }

    /// A native Flussonic archive keeps the `provider://cdn` URL and its encoded query; without a playback profile
    /// it uses the concrete host.
    #[test]
    fn token_only_m3u_archive_keeps_explicit_playback_profile_and_encoded_query() {
        let profile = std::sync::Arc::new(crate::model::ConfigProvider::from(&shared::model::ConfigProviderDto {
            name: "cdn".into(),
            urls: vec!["http://pl.example.com".into(), "http://eu.example.com".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::RestartFromFirst,
            dns: None,
        }));
        let mut input = ConfigInput {
            url: "http://playlist.example.com/list.m3u?access_key=fixture".into(),
            playback_provider: Some("cdn".into()),
            provider_configs: Some(vec![profile]),
            ..ConfigInput::default()
        };
        let item = native_flussonic_item("flussonic", "provider://cdn/ChannelA/mono.m3u8?token=fixture%2Btoken&keep=1");
        let kind =
            FlussonicArchiveKind::Archive { start: "1784898000".into(), duration: "60".into(), extension: ".m3u8" };
        let (archive, _) = apply_native_flussonic_archive(&item, &input, &kind).unwrap();
        assert_eq!(
            archive.url.as_ref(),
            "provider://cdn/ChannelA/mono-1784898000-60.m3u8?token=fixture%2Btoken&keep=1"
        );
        input.playback_provider = None;
        let (legacy_archive, _) = apply_native_flussonic_archive(&item, &input, &kind).unwrap();
        assert_eq!(
            legacy_archive.url.as_ref(),
            "http://pl.example.com/ChannelA/mono-1784898000-60.m3u8?token=fixture%2Btoken&keep=1"
        );
    }

    fn setup_flussonic_archive_fixture() -> (crate::model::ConfigInput, i64, String) {
        let profile = std::sync::Arc::new(crate::model::ConfigProvider::from(&shared::model::ConfigProviderDto {
            name: "cdn".into(),
            urls: vec!["https://a.example.com/media".into(), "https://b.example.com/media".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::RestartFromFirst,
            dns: None,
        }));
        let input = ConfigInput {
            playback_provider: Some("cdn".into()),
            provider_configs: Some(vec![profile]),
            ..ConfigInput::default()
        };
        let start = chrono::Utc::now().timestamp() - 86400;
        let query = format!("v0={start}&v1=7200");
        (input, start, query)
    }

    fn bounded_flussonic_item(
        live_url: &str,
        stored_source: Option<&str>,
        max_duration_secs: Option<u32>,
    ) -> Result<shared::model::M3uPlaylistItem, TuliproxError> {
        let mut item = native_flussonic_item("fs", live_url);
        let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() else {
            return Err(TuliproxError::RepositoryM3u("missing live properties".to_string()));
        };
        let Some(catchup) = live.catchup.as_mut() else {
            return Err(TuliproxError::RepositoryM3u("missing catchup properties".to_string()));
        };
        catchup.source = stored_source.map(Internable::intern);
        catchup.flussonic_archive_max_duration_secs = max_duration_secs;
        Ok(item)
    }

    #[test]
    fn generated_archive_follows_playback_provider() -> Result<(), TuliproxError> {
        let (mut input, start, query) = setup_flussonic_archive_fixture();

        let cases = [
            (
                "case a: stored mirror B template",
                true,
                "https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                Some(1800),
                format!("provider://cdn/Channel_A/archive-{start}-1800.m3u8?sig=%2B%2F%3D"),
                1800,
            ),
            (
                "case b: stored mirror A template",
                true,
                "https://a.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                Some(1800),
                format!("provider://cdn/Channel_A/archive-{start}-1800.m3u8?sig=%2B%2F%3D"),
                1800,
            ),
            (
                "case c: marker None (explicit source)",
                true,
                "https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                None,
                format!("https://b.example.com/media/Channel_A/archive-{start}-7200.m3u8?sig=%2B%2F%3D"),
                7200,
            ),
            (
                "case d: foreign host",
                true,
                "https://foreign.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                Some(1800),
                format!("https://foreign.example.com/media/Channel_A/archive-{start}-1800.m3u8?sig=%2B%2F%3D"),
                1800,
            ),
            (
                "case e: other channel",
                true,
                "https://b.example.com/media/Channel_B/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                Some(1800),
                format!("https://b.example.com/media/Channel_B/archive-{start}-1800.m3u8?sig=%2B%2F%3D"),
                1800,
            ),
            (
                "case f: other encoding",
                true,
                "https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2b%2F%3D",
                Some(1800),
                format!("https://b.example.com/media/Channel_A/archive-{start}-1800.m3u8?sig=%2b%2F%3D"),
                1800,
            ),
            (
                "case g: other base path",
                true,
                "https://b.example.com/prefix/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                Some(1800),
                format!("https://b.example.com/prefix/Channel_A/archive-{start}-1800.m3u8?sig=%2B%2F%3D"),
                1800,
            ),
            (
                "case h: playback_provider disabled",
                false,
                "https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D",
                Some(1800),
                format!("https://b.example.com/media/Channel_A/archive-{start}-1800.m3u8?sig=%2B%2F%3D"),
                1800,
            ),
        ];

        for (label, provider_enabled, stored_source, marker, expected_url, expected_duration) in cases {
            input.playback_provider = provider_enabled.then(|| "cdn".into());
            let item = bounded_flussonic_item(
                "provider://cdn/Channel_A/mono.m3u8?sig=%2B%2F%3D",
                Some(stored_source),
                marker,
            )?;
            let (catchup_item, discriminator) = resolve_loaded_m3u_catchup(&item, &input, Some(&query))?;
            assert_eq!(catchup_item.url.as_ref(), expected_url, "{label}: url mismatch");
            assert_eq!(
                discriminator,
                format!("archive|{start}|{expected_duration}"),
                "{label}: discriminator mismatch"
            );
        }

        // Case i: invalid range
        input.playback_provider = Some("cdn".into());
        let item = bounded_flussonic_item(
            "provider://cdn/Channel_A/mono.m3u8?sig=%2B%2F%3D",
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D"),
            Some(1800),
        )?;
        assert!(
            resolve_loaded_m3u_catchup(&item, &input, Some("v0=invalid&v1=1")).is_err(),
            "case i: invalid range must fail"
        );

        Ok(())
    }

    #[test]
    fn generated_archive_template_requires_playback_provider() -> Result<(), TuliproxError> {
        let (mut input, _, _) = setup_flussonic_archive_fixture();
        let live_url = "provider://cdn/Channel_A/mono.m3u8?sig=%2B%2F%3D";
        let item = bounded_flussonic_item(
            live_url,
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D"),
            Some(1800),
        )?;
        let Some(StreamProperties::Live(live)) = item.additional_properties.as_ref() else {
            return Err(TuliproxError::RepositoryM3u("missing live properties".to_string()));
        };
        let Some(catchup) = live.catchup.as_ref() else {
            return Err(TuliproxError::RepositoryM3u("missing catchup properties".to_string()));
        };
        let expected = "provider://cdn/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D";
        assert_eq!(super::generated_archive_provider_template(&input, live_url, catchup).as_deref(), Some(expected));
        input.playback_provider = Some("other".into());
        assert_eq!(super::generated_archive_provider_template(&input, live_url, catchup), None);
        Ok(())
    }

    #[test]
    fn m3u_catchup_resolution_refuses_start_outside_the_positive_limit() -> Result<(), TuliproxError> {
        let (input, _, _) = setup_flussonic_archive_fixture();
        let now = chrono::Utc::now().timestamp();
        let limited = || -> Result<shared::model::M3uPlaylistItem, TuliproxError> {
            let mut item = bounded_flussonic_item(
                "provider://cdn/Channel_A/mono.m3u8?sig=%2B%2F%3D",
                Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D"),
                Some(1800),
            )?;
            if let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() {
                assert!(live.set_catchup_days(1));
            }
            Ok(item)
        };
        let outside = limited()?;
        assert!(
            resolve_loaded_m3u_catchup(&outside, &input, Some(&format!("v0={}&v1=7200", now - 2 * 86_400))).is_err(),
            "two days old is outside the one-day limit"
        );
        let inside = limited()?;
        assert!(resolve_loaded_m3u_catchup(&inside, &input, Some(&format!("v0={}&v1=7200", now - 3600))).is_ok());
        let unlimited = bounded_flussonic_item(
            "provider://cdn/Channel_A/mono.m3u8?sig=%2B%2F%3D",
            Some("https://b.example.com/media/Channel_A/archive-{utc}-{duration}.m3u8?sig=%2B%2F%3D"),
            Some(1800),
        )?;
        assert!(
            resolve_loaded_m3u_catchup(&unlimited, &input, Some(&format!("v0={}&v1=7200", now - 2 * 86_400))).is_ok(),
            "without a limit the provider stays authoritative"
        );
        Ok(())
    }

    #[test]
    fn m3u_catchup_limit_uses_the_start_the_template_renders() -> Result<(), TuliproxError> {
        let input = ConfigInput::default();
        let now = chrono::Utc::now().timestamp();
        let limited_item = |catchup: CatchupProperties| -> Result<M3uPlaylistItem, TuliproxError> {
            let mut item = native_flussonic_item("fs", "http://provider.example/live/channel.m3u8");
            if let Some(StreamProperties::Live(live)) = item.additional_properties.as_mut() {
                live.tv_archive = Some(1);
                live.tv_archive_duration = Some(7);
                live.catchup = Some(catchup);
                assert!(live.set_catchup_days(1));
            }
            Ok(item)
        };
        // The offset-first append template renders offset from v0 and utcstart from v1,
        // so v1 is the start the provider request uses.
        let offset_first = limited_item(CatchupProperties {
            mode: Some("append".intern()),
            days: Some("7".intern()),
            ..CatchupProperties::default()
        })?;
        assert!(
            resolve_loaded_m3u_catchup(&offset_first, &input, Some(&format!("v0=3600&v1={}", now - 3600))).is_ok(),
            "offset-first request inside the limit must pass"
        );
        assert!(
            resolve_loaded_m3u_catchup(&offset_first, &input, Some(&format!("v0=3600&v1={}", now - 2 * 86_400)))
                .is_err(),
            "offset-first request outside the limit must be refused"
        );
        // The UTC-first template takes its start from the named utc collector, not from v0.
        let utc_first = limited_item(CatchupProperties {
            mode: Some("default".intern()),
            days: Some("7".intern()),
            source: Some("http://provider.example/catchup?utc={utc}&duration={duration}".intern()),
            ..CatchupProperties::default()
        })?;
        assert!(
            resolve_loaded_m3u_catchup(
                &utc_first,
                &input,
                Some(&format!("v0={}&utc={}&v1=3600", now - 3600, now - 2 * 86_400))
            )
            .is_err(),
            "the rendered utc start is outside the limit"
        );
        assert!(
            resolve_loaded_m3u_catchup(
                &utc_first,
                &input,
                Some(&format!("v0={}&utc={}&v1=3600", now - 2 * 86_400, now - 3600))
            )
            .is_ok(),
            "the rendered utc start is inside the limit"
        );
        Ok(())
    }

    #[tokio::test]
    async fn flat_native_archive_outside_the_window_returns_not_found() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .without_plain_channel()
            .with_member_archives(&[Some(1), Some(1)])
            .with_member_catchup_modes(&[Some("flussonic"), Some("flussonic")])
            .with_published_group_catchup()
            .build()
            .await;
        let start_ts = chrono::Utc::now().timestamp() - 2 * 86_400;
        let res = env.get(&format!("/m3u-stream/viewer/secret/{}-{start_ts}-3600.m3u8", env.group_vid)).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn resolve_m3u_stream_item_and_target_for_group_member_and_plain_item() {
        use super::{live_group_playback_source, resolve_m3u_stream_item_and_target};
        use crate::api::api_utils::{tests::group_playback_support::GroupPlaybackEnv, PlaybackSource};
        use tuliprox_repository::target_stream_item::ResolvedStreamTarget;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;

        // 1. Group VID resolves to member 0 with prefer: None
        let (group_item, group_target) = resolve_m3u_stream_item_and_target(
            &env.app_state.app_config,
            &env.app_state.playlists,
            &env.target,
            env.group_vid,
        )
        .await
        .expect("group VID resolves");
        assert_eq!(group_item.input_name.as_ref(), "solis");
        assert!(matches!(&group_target, ResolvedStreamTarget::Group(_)));
        let group_source = live_group_playback_source(&group_target);
        assert!(matches!(
            group_source,
            Some(PlaybackSource::Group {
                prefer: None,
                mode: tuliprox_session::failover_group::SelectionMode::Live,
                ..
            })
        ));

        // 2. Member VID resolves to that member with prefer: Some(index)
        let member_0_vid = env.group_record.members[0].member_vid.get();
        let (m0_item, m0_target) = resolve_m3u_stream_item_and_target(
            &env.app_state.app_config,
            &env.app_state.playlists,
            &env.target,
            member_0_vid,
        )
        .await
        .expect("member 0 VID resolves");
        assert_eq!(m0_item.input_name.as_ref(), "solis");
        assert!(matches!(&m0_target, ResolvedStreamTarget::Member { index: 0, .. }));
        let m0_source = live_group_playback_source(&m0_target);
        assert!(matches!(
            m0_source,
            Some(PlaybackSource::Group {
                prefer: Some(0),
                mode: tuliprox_session::failover_group::SelectionMode::Live,
                ..
            })
        ));

        let member_1_vid = env.group_record.members[1].member_vid.get();
        let (m1_item, m1_target) = resolve_m3u_stream_item_and_target(
            &env.app_state.app_config,
            &env.app_state.playlists,
            &env.target,
            member_1_vid,
        )
        .await
        .expect("member 1 VID resolves");
        assert_eq!(m1_item.input_name.as_ref(), "korath");
        assert!(matches!(&m1_target, ResolvedStreamTarget::Member { index: 1, .. }));
        let m1_source = live_group_playback_source(&m1_target);
        assert!(matches!(
            m1_source,
            Some(PlaybackSource::Group {
                prefer: Some(1),
                mode: tuliprox_session::failover_group::SelectionMode::Live,
                ..
            })
        ));

        // 3. Plain item resolves to Item with no group source
        let (plain_item, plain_target) = resolve_m3u_stream_item_and_target(
            &env.app_state.app_config,
            &env.app_state.playlists,
            &env.target,
            env.plain_vid,
        )
        .await
        .expect("plain VID resolves");
        assert_eq!(plain_item.virtual_id.get(), env.plain_vid);
        assert!(matches!(&plain_target, ResolvedStreamTarget::Item));
        assert!(live_group_playback_source(&plain_target).is_none());

        // 4. Unknown VID returns error (keeps 404 in handler)
        assert!(resolve_m3u_stream_item_and_target(
            &env.app_state.app_config,
            &env.app_state.playlists,
            &env.target,
            999_999,
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn nested_m3u_stream_resolves_member_and_group_vids() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let member_vid = env.group_record.members[1].member_vid.get();
        let group_vid = env.group_vid;

        // The item lookup used to fail with 404 for group and member VIDs. Now the item resolves and the
        // request reaches the native file check, which rejects `live.m3u8` for a non-Flussonic item.
        for vid in [member_vid, group_vid] {
            let res = env.get(&format!("/m3u-stream/viewer/secret/{vid}/live.m3u8")).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "vid {vid} must resolve before file validation");
        }

        let res = env.get("/m3u-stream/viewer/secret/999999/live.m3u8").await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn archive_member_item_returns_pli_unchanged_for_non_group_target() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use tuliprox_repository::target_stream_item::ResolvedStreamTarget;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let pli = native_flussonic_item("flussonic", "http://provider/ch/index.m3u8");
        let start_ts = chrono::Utc::now().timestamp() - 3600;

        let result = super::archive_member_item(
            &env.app_state,
            &env.target,
            &ResolvedStreamTarget::Item,
            pli.clone(),
            start_ts,
            false,
        );
        assert_eq!(result.url, pli.url);
        assert_eq!(result.input_name, pli.input_name);
    }

    #[tokio::test]
    async fn archive_member_item_selects_archive_capable_member() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use tuliprox_repository::target_stream_item::ResolvedStreamTarget;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .hls()
            .without_plain_channel()
            .with_member_archives(&[None, Some(7)])
            .with_member_catchup_modes(&[None, Some("flussonic")])
            .build()
            .await;

        let member_0_item = tuliprox_repository::target_stream_item::member_to_m3u_item(&env.group_record, 0);
        let member_1_item = tuliprox_repository::target_stream_item::member_to_m3u_item(&env.group_record, 1);
        let start_ts = chrono::Utc::now().timestamp() - 3600;

        let result = super::archive_member_item(
            &env.app_state,
            &env.target,
            &ResolvedStreamTarget::Group(env.group_record.clone()),
            member_0_item,
            start_ts,
            false,
        );
        assert_eq!(result.virtual_id, member_1_item.virtual_id);
        assert_eq!(result.input_name, member_1_item.input_name);
    }

    #[tokio::test]
    async fn nested_m3u_stream_selects_archive_capable_member_for_group_vid() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .hls()
            .without_plain_channel()
            .with_member_archives(&[None, Some(7)])
            .with_member_catchup_modes(&[None, Some("flussonic")])
            .build()
            .await;

        let start_ts = chrono::Utc::now().timestamp() - 3600;
        let res = env.get(&format!("/m3u-stream/viewer/secret/{}/archive-{start_ts}-3600.m3u8", env.group_vid)).await;
        assert_ne!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "nested archive request for group VID must select archive-capable member instead of failing with 400"
        );
    }

    fn set_m3u_test_user_filter(
        env: &crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv,
        filter_expr: Option<&str>,
    ) {
        let mut proxy = env.app_state.app_config.api_proxy.load_full().expect("api proxy").as_ref().clone();
        let mut updated_user = proxy.user[0].credentials[0].as_ref().clone();
        updated_user.t_filter = filter_expr
            .map(|expr| std::sync::Arc::new(shared::foundation::get_filter(expr, None).expect("valid filter")));
        proxy.user[0].credentials = vec![std::sync::Arc::new(updated_user)];
        env.app_state.app_config.api_proxy.store(Some(std::sync::Arc::new(proxy)));
    }

    #[tokio::test]
    async fn m3u_content_filter_hiding_group_entry_denies_member_vid_and_group_vid() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let member_1_vid = env.group_record.members[1].member_vid.get();

        // Group entry has Group="General". Filter Group != "General" hides the group entry.
        set_m3u_test_user_filter(&env, Some(r#"Group != "General""#));

        // 1. Member VID request must be denied with the filtered item status (502 ChannelUnavailable).
        let member_res = env.get_m3u_live(member_1_vid).await;
        assert_eq!(member_res.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(env.origin_hits("solis"), 0);
        assert_eq!(env.origin_hits("korath"), 0);

        // 2. Group VID request must also be denied.
        let group_res = env.get_m3u_live(env.group_vid).await;
        assert_eq!(group_res.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(env.origin_hits("solis"), 0);
        assert_eq!(env.origin_hits("korath"), 0);
    }

    #[tokio::test]
    async fn m3u_content_filter_allowing_group_entry_serves_member_vid_starting_on_member() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let member_1_vid = env.group_record.members[1].member_vid.get();

        // Group entry has Group="General". Synthesized member item has Group="zdf hd".
        // Filter Group="General" matches the group entry but would NOT match the synthesized member item.
        set_m3u_test_user_filter(&env, Some(r#"Group = "General""#));

        let member_res = env.get_m3u_live(member_1_vid).await;
        assert_eq!(member_res.status(), StatusCode::OK);
        assert_eq!(env.origin_hits("korath"), 1, "member VID must start on member 1 (korath)");
        assert_eq!(env.origin_hits("solis"), 0);
    }

    #[tokio::test]
    async fn m3u_content_filter_hls_member_vid_checks_group_entry() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().build().await;
        let member_1_vid = env.group_record.members[1].member_vid.get();

        // 1. Filter hiding group entry denies member VID HLS request with 403 FORBIDDEN.
        set_m3u_test_user_filter(&env, Some(r#"Group != "General""#));
        let denied_hls = env.get(&format!("/m3u-stream/live/viewer/secret/{member_1_vid}.m3u8")).await;
        assert_eq!(denied_hls.status(), StatusCode::FORBIDDEN);

        // 2. Filter allowing group entry serves member VID HLS request with 200 OK.
        set_m3u_test_user_filter(&env, Some(r#"Group = "General""#));
        let allowed_hls = env.get(&format!("/m3u-stream/live/viewer/secret/{member_1_vid}.m3u8")).await;
        assert_eq!(allowed_hls.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn m3u_content_filter_none_serves_member_vid() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let member_1_vid = env.group_record.members[1].member_vid.get();

        // User without filter
        set_m3u_test_user_filter(&env, None);

        let member_res = env.get_m3u_live(member_1_vid).await;
        assert_eq!(member_res.status(), StatusCode::OK);
        assert_eq!(env.origin_hits("korath"), 1, "member VID must start on member 1 (korath)");
        assert_eq!(env.origin_hits("solis"), 0);
    }

    fn set_m3u_test_user_output_clusters(
        env: &crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv,
        clusters: ClusterFlags,
    ) {
        let mut proxy = env.app_state.app_config.api_proxy.load_full().expect("api proxy").as_ref().clone();
        let mut updated_user = proxy.user[0].credentials[0].as_ref().clone();
        updated_user.output_clusters = clusters;
        proxy.user[0].credentials = vec![std::sync::Arc::new(updated_user)];
        env.app_state.app_config.api_proxy.store(Some(std::sync::Arc::new(proxy)));
    }

    #[tokio::test]
    async fn m3u_member_vid_catchup_refused_when_catchup_output_not_allowed() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use axum::http::StatusCode;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .with_member_archives(&[Some(7), Some(7)])
            .with_member_catchup_modes(&[Some("default"), Some("default")])
            .m3u("solis")
            .m3u("korath")
            .build()
            .await;
        let member_1_vid = env.group_record.members[1].member_vid.get();

        // 1. User allowed only Live output (Catchup output NOT allowed)
        set_m3u_test_user_output_clusters(&env, ClusterFlags::Live);

        let catchup_res =
            env.get(&format!("/m3u-stream/live/viewer/secret/{member_1_vid}.ts?utc=1700000000&duration=3600")).await;
        assert_eq!(catchup_res.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(env.origin_hits("solis"), 0);
        assert_eq!(env.origin_hits("korath"), 0);

        // 2. User allowed Catchup/Vod output
        set_m3u_test_user_output_clusters(&env, ClusterFlags::Live | ClusterFlags::Vod);

        let catchup_res2 =
            env.get(&format!("/m3u-stream/live/viewer/secret/{member_1_vid}.ts?utc=1700000000&duration=3600")).await;
        assert_eq!(catchup_res2.status(), StatusCode::OK);
        assert_eq!(env.origin_hits("korath"), 1);
        assert_eq!(env.origin_hits("solis"), 0);
    }

    async fn assert_m3u_routes(router: &axum::Router, expected_header: Option<&str>, expected_first_line: &str) {
        use axum::http::StatusCode;
        use shared::model::HEADER_TULIPROX_PLAYER_API_PATH;
        use tower::ServiceExt;

        for route in ["get.php", "apiget", "m3u"] {
            for method in ["GET", "POST"] {
                let req = axum::http::Request::builder()
                    .method(method)
                    .uri(format!("/{route}?username=viewer&password=secret&type=m3u_plus&output=ts"))
                    .body(axum::body::Body::empty())
                    .expect("request builder");
                let res = router.clone().oneshot(req).await.expect("response");
                assert_eq!(res.status(), StatusCode::OK, "failed on {method} /{route}");
                assert_eq!(
                    res.headers().get(HEADER_TULIPROX_PLAYER_API_PATH).and_then(|v| v.to_str().ok()),
                    expected_header,
                    "header mismatch on {method} /{route}"
                );
                let body_bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.expect("body");
                let body_text = String::from_utf8(body_bytes.to_vec()).expect("utf8");
                let first_line = body_text.lines().next().unwrap_or_default();
                assert_eq!(first_line, expected_first_line, "first line mismatch on {method} /{route}");
            }
        }
    }

    #[tokio::test]
    async fn m3u_get_playlist_advertises_player_api_path() {
        use crate::api::api_utils::tests::group_playback_support::GroupPlaybackEnv;
        use shared::model::{WebAuthConfigDto, WebUiConfigDto};

        let env = GroupPlaybackEnv::builder(&["solis"]).build().await;

        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            auth: Some(WebAuthConfigDto { enabled: true, ..Default::default() }),
            path: Some("ui".to_string()),
            ..Default::default()
        };
        let mut config = (**env.app_state.app_config.config.load()).clone();
        config.web_ui = Some(tuliprox_core::model::WebUiConfig::from(&web_ui_dto));
        env.app_state.app_config.config.store(Arc::new(config));

        let mut proxy = env.app_state.app_config.api_proxy.load_full().expect("api proxy").as_ref().clone();
        let mut updated_user = proxy.user[0].credentials[0].as_ref().clone();
        updated_user.ui_enabled = true;
        updated_user.player_features.api_enabled = Some(true);
        proxy.user[0].credentials = vec![Arc::new(updated_user)];
        env.app_state.app_config.api_proxy.store(Some(Arc::new(proxy)));

        let router = super::m3u_api_register()
            .with_state(Arc::clone(&env.app_state))
            .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));

        let extm3u_base = "#EXTM3U url-tvg=\"https://example.test/iptv/xmltv.php?username=viewer&password=secret\" x-tvg-url=\"https://example.test/iptv/xmltv.php?username=viewer&password=secret\"";

        // 1. Player API user: first line contains attribute and response contains header
        assert_m3u_routes(&router, Some("/ui"), &format!("{extm3u_base} x-tuliprox-player-api=\"/ui\"")).await;

        // 2. Player API user without web_ui.path: defaults to "/"
        let mut config = (**env.app_state.app_config.config.load()).clone();
        if let Some(ref mut web_ui) = config.web_ui {
            web_ui.path = None;
        }
        env.app_state.app_config.config.store(Arc::new(config));
        assert_m3u_routes(&router, Some("/"), &format!("{extm3u_base} x-tuliprox-player-api=\"/\"")).await;

        // 3. User without Player API: neither attribute nor header
        let mut proxy = env.app_state.app_config.api_proxy.load_full().expect("api proxy").as_ref().clone();
        let mut updated_user = proxy.user[0].credentials[0].as_ref().clone();
        updated_user.ui_enabled = false;
        updated_user.player_features.api_enabled = Some(false);
        proxy.user[0].credentials = vec![Arc::new(updated_user)];
        env.app_state.app_config.api_proxy.store(Some(Arc::new(proxy)));
        assert_m3u_routes(&router, None, extm3u_base).await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn m3u_list_answers_304_for_an_unchanged_playlist_and_200_after_a_change() {
        use super::{m3u_api_get, m3u_api_post};
        use crate::{
            api::model::{create_test_app_state, UserApiRequestQueryOrBody},
            auth::Fingerprint,
            model::{
                ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig,
                TargetOutput,
            },
            repository::BPlusTree,
        };
        use axum::{
            http::{header, HeaderMap, HeaderValue, StatusCode},
            response::IntoResponse,
        };
        use shared::model::{
            ApiProxyConfigDto, ApiProxyServerInfoDto, PlayerFeaturesDto, PlayerRecordingLevel, ProxyUserCredentialsDto,
            TargetUserDto,
        };
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().expect("temp dir");
        let storage_dir = dir.path().join("storage");
        let user_config_dir = dir.path().join("user_config");
        std::fs::create_dir_all(&storage_dir).expect("storage dir");
        std::fs::create_dir_all(&user_config_dir).expect("user config dir");
        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            user_config_dir: Some(user_config_dir.to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_state = create_test_app_state(config);
        let dto = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: "default".to_string(),
                protocol: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: Some("8901".to_string()),
                timezone: "UTC".to_string(),
                message: "test".to_string(),
                path: None,
            }],
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    max_connections: 10,
                    player_features: Some(PlayerFeaturesDto {
                        recording: Some(PlayerRecordingLevel::None),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&dto);
        for target_user in &mut api_proxy.user {
            for credential in &mut target_user.credentials {
                Arc::make_mut(credential).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).expect("api proxy");

        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".to_string(),
            options: None,
            sort: None,
            filter: shared::foundation::Filter::default().into(),
            output: vec![TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            })],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(arc_swap::ArcSwapOption::new(None)),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: crate::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        let input = Arc::new(ConfigInput { id: 1, name: "strong".intern(), enabled: true, ..ConfigInput::default() });
        let sources = SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            sources: vec![ConfigSource { inputs: vec![Arc::clone(&input.name)], targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let target_path = crate::repository::get_target_storage_path(&app_state.app_config.config.load(), "main")
            .expect("target path");
        std::fs::create_dir_all(&target_path).expect("target dir");
        let database = crate::repository::m3u_get_file_path_for_db(&target_path);
        let write_db = |database: &std::path::Path, name: &str| {
            let item = M3uPlaylistItem {
                virtual_id: VirtualId::new(100),
                provider_id: "100".intern(),
                name: name.intern(),
                chno: 0,
                logo: "".intern(),
                logo_small: "".intern(),
                group: "Sports".intern(),
                title: name.intern(),
                parent_code: "".intern(),
                audio_track: "".intern(),
                time_shift: "".intern(),
                rec: "".intern(),
                url: "http://provider.example/live.ts".intern(),
                epg_channel_id: None,
                input_name: "strong".intern(),
                item_type: PlaylistItemType::Live,
                t_stream_url: "".intern(),
                t_resource_url: None,
                t_catchup_source: None,
                t_catchup_mode: None,
                source_ordinal: 0,
                additional_properties: None,
                input_stream_id: "100".intern(),
                upstream_user_agent: None,
                input_url: "".intern(),
            };
            let mut tree = BPlusTree::new();
            tree.insert(item.virtual_id.get(), item);
            std::fs::create_dir_all(database.parent().expect("storage dir")).expect("storage dir");
            tree.store(database).expect("store m3u db");
            let file = std::fs::File::options().write(true).open(database).expect("open for times");
            let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(3600));
            file.set_times(times).expect("set times");
        };
        write_db(&database, "Channel One");

        let request = || UserApiRequest {
            username: "alice".to_string(),
            password: "pass".to_string(),
            ..UserApiRequest::default()
        };
        let fingerprint =
            || Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), "127.0.0.1:5001".parse().expect("addr"));
        let with_etag = |etag: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(etag) = etag {
                headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag).expect("etag header"));
            }
            headers
        };

        let first = m3u_api_get(
            fingerprint(),
            HeaderMap::new(),
            axum::extract::Query(request()),
            axum::extract::State(Arc::clone(&app_state)),
        )
        .await
        .into_response();
        assert_eq!(first.status(), StatusCode::OK);
        let etag =
            first.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string();
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{etag}");
        let body = axum::body::to_bytes(first.into_body(), usize::MAX).await.expect("body");
        let body = String::from_utf8(body.to_vec()).expect("utf8 body");
        assert!(body.contains("#EXTM3U"), "{body}");
        assert!(body.contains("Channel One"), "{body}");

        let second = m3u_api_get(
            fingerprint(),
            with_etag(Some(&etag)),
            axum::extract::Query(request()),
            axum::extract::State(Arc::clone(&app_state)),
        )
        .await
        .into_response();
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(second.headers().get(header::ETAG).and_then(|value| value.to_str().ok()), Some(etag.as_str()));
        assert_eq!(
            second.headers().get(header::CACHE_CONTROL).and_then(|value| value.to_str().ok()),
            Some("private, no-cache")
        );
        let empty = axum::body::to_bytes(second.into_body(), usize::MAX).await.expect("body");
        assert_eq!(empty.len(), 0);

        let posted = m3u_api_post(
            fingerprint(),
            axum::extract::State(Arc::clone(&app_state)),
            UserApiRequestQueryOrBody(request()),
        )
        .await
        .into_response();
        assert_eq!(posted.status(), StatusCode::OK);

        let order_file = crate::api::endpoints::list_etag::category_order_file(
            &app_state.app_config,
            "alice",
            shared::model::TargetType::M3u,
        )
        .expect("path");
        std::fs::create_dir_all(order_file.parent().expect("user dir")).expect("user dir");
        std::fs::write(&order_file, "{}").expect("order file");
        let file = std::fs::File::options().write(true).open(&order_file).expect("open for times");
        file.set_times(std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(3600)))
            .expect("set times");
        let reordered = m3u_api_get(
            fingerprint(),
            with_etag(Some(&etag)),
            axum::extract::Query(request()),
            axum::extract::State(Arc::clone(&app_state)),
        )
        .await
        .into_response();
        assert_eq!(reordered.status(), StatusCode::OK, "a new category order is a new list");

        write_db(&database, "Channel Two");
        let changed = m3u_api_get(
            fingerprint(),
            with_etag(Some(&etag)),
            axum::extract::Query(request()),
            axum::extract::State(Arc::clone(&app_state)),
        )
        .await
        .into_response();
        assert_eq!(changed.status(), StatusCode::OK);
        let new_etag =
            changed.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string();
        assert_ne!(new_etag, etag);
        let body = axum::body::to_bytes(changed.into_body(), usize::MAX).await.expect("body");
        assert!(String::from_utf8(body.to_vec()).expect("utf8 body").contains("Channel Two"));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn m3u_list_proxy_mode_depends_on_client_network() {
        use super::m3u_api_get;
        use crate::{
            api::model::create_test_app_state,
            auth::Fingerprint,
            model::{
                ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig,
                TargetOutput,
            },
            repository::BPlusTree,
        };
        use axum::{
            http::{header, HeaderMap, HeaderValue, StatusCode},
            response::IntoResponse,
        };
        use shared::model::{
            ApiProxyConfigDto, ApiProxyServerInfoDto, PlayerFeaturesDto, PlayerRecordingLevel, ProxyByNetworkDto,
            ProxyType, ProxyUserCredentialsDto, TargetUserDto,
        };
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().expect("temp dir");
        let storage_dir = dir.path().join("storage");
        let user_config_dir = dir.path().join("user_config");
        std::fs::create_dir_all(&storage_dir).expect("storage dir");
        std::fs::create_dir_all(&user_config_dir).expect("user config dir");
        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            user_config_dir: Some(user_config_dir.to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_state = create_test_app_state(config);
        let dto = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: "default".to_string(),
                protocol: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: Some("8901".to_string()),
                timezone: "UTC".to_string(),
                message: "test".to_string(),
                path: None,
            }],
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    proxy: ProxyType::Reverse(None),
                    proxy_by_network: Some(vec![ProxyByNetworkDto {
                        networks: vec!["192.168.0.0/16".to_string()],
                        proxy: ProxyType::Redirect,
                    }]),
                    ui_enabled: true,
                    max_connections: 10,
                    player_features: Some(PlayerFeaturesDto {
                        recording: Some(PlayerRecordingLevel::None),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&dto);
        for target_user in &mut api_proxy.user {
            for credential in &mut target_user.credentials {
                Arc::make_mut(credential).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).expect("api proxy");

        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".to_string(),
            options: None,
            sort: None,
            filter: shared::foundation::Filter::default().into(),
            output: vec![TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            })],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(arc_swap::ArcSwapOption::new(None)),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: crate::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        let input = Arc::new(ConfigInput { id: 1, name: "strong".intern(), enabled: true, ..ConfigInput::default() });
        let sources = SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            sources: vec![ConfigSource { inputs: vec![Arc::clone(&input.name)], targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let target_path = crate::repository::get_target_storage_path(&app_state.app_config.config.load(), "main")
            .expect("target path");
        std::fs::create_dir_all(&target_path).expect("target dir");
        let database = crate::repository::m3u_get_file_path_for_db(&target_path);
        let item = shared::model::M3uPlaylistItem {
            virtual_id: shared::model::VirtualId::new(100),
            provider_id: "100".intern(),
            name: "Channel One".intern(),
            chno: 0,
            logo: "".intern(),
            logo_small: "".intern(),
            group: "Sports".intern(),
            title: "Channel One".intern(),
            parent_code: "".intern(),
            audio_track: "".intern(),
            time_shift: "".intern(),
            rec: "".intern(),
            url: "http://provider.example/live.ts".intern(),
            epg_channel_id: None,
            input_name: "strong".intern(),
            item_type: shared::model::PlaylistItemType::Live,
            t_stream_url: "".intern(),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: 0,
            additional_properties: None,
            input_stream_id: "100".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        };
        let mut tree = BPlusTree::new();
        tree.insert(item.virtual_id.get(), item);
        std::fs::create_dir_all(database.parent().expect("storage dir")).expect("storage dir");
        tree.store(&database).expect("store m3u db");
        let file = std::fs::File::options().write(true).open(&database).expect("open for times");
        let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(3600));
        file.set_times(times).expect("set times");
        drop(file);

        let request = || UserApiRequest {
            username: "alice".to_string(),
            password: "pass".to_string(),
            ..UserApiRequest::default()
        };
        let fingerprint = |ip: &str| {
            Fingerprint::new(format!("{ip}|agent"), ip.to_string(), format!("{ip}:5001").parse().expect("addr"))
        };
        let get_list = |ip: String, etag: Option<String>| {
            let state = Arc::clone(&app_state);
            let mut headers = HeaderMap::new();
            if let Some(etag) = &etag {
                headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag).expect("etag header"));
            }
            async move {
                m3u_api_get(fingerprint(&ip), headers, axum::extract::Query(request()), axum::extract::State(state))
                    .await
                    .into_response()
            }
        };

        // Inside the home network the rule mode (redirect) counts: the list carries the provider URL.
        let inside = get_list("192.168.1.20".to_string(), None).await;
        assert_eq!(inside.status(), StatusCode::OK);
        let inside_etag =
            inside.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string();
        let body = axum::body::to_bytes(inside.into_body(), usize::MAX).await.expect("body");
        let body = String::from_utf8(body.to_vec()).expect("utf8 body");
        assert!(body.contains("http://provider.example/live.ts"), "{body}");

        // The same mode answers 304 to its own tag.
        let unchanged = get_list("192.168.1.20".to_string(), Some(inside_etag.clone())).await;
        assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);

        // Outside the network the configured mode (reverse) counts: server URLs and a different tag.
        let outside = get_list("203.0.113.9".to_string(), Some(inside_etag.clone())).await;
        assert_eq!(outside.status(), StatusCode::OK, "the other mode must not answer 304 to the inside tag");
        let outside_etag =
            outside.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string();
        assert_ne!(outside_etag, inside_etag);
        let body = axum::body::to_bytes(outside.into_body(), usize::MAX).await.expect("body");
        let body = String::from_utf8(body.to_vec()).expect("utf8 body");
        assert!(!body.contains("http://provider.example/live.ts"), "{body}");
        assert!(body.contains("alice/pass/100"), "{body}");
    }

    #[tokio::test]
    async fn m3u_catchup_token_rejects_after_password_change() {
        use crate::model::{ApiProxyConfig, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig, TargetOutput};
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use shared::model::{ApiProxyConfigDto, ProxyUserCredentialsDto, TargetUserDto};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let app_state = crate::api::model::create_test_app_state(crate::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        });
        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".to_string(),
            options: None,
            sort: None,
            filter: shared::foundation::Filter::default().into(),
            output: vec![TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            })],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(arc_swap::ArcSwapOption::new(None)),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: crate::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: Vec::new(),
            sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        }));

        let set_users = |alice_password: &str| {
            let dto = ApiProxyConfigDto {
                user: vec![TargetUserDto {
                    target: "main".to_string(),
                    credentials: vec![
                        ProxyUserCredentialsDto {
                            username: "alice".to_string(),
                            password: alice_password.to_string(),
                            ..Default::default()
                        },
                        ProxyUserCredentialsDto {
                            username: "bob".to_string(),
                            password: "bob-password".to_string(),
                            ..Default::default()
                        },
                    ],
                }],
                ..Default::default()
            };
            app_state.app_config.set_api_proxy(ApiProxyConfig::from(&dto)).expect("api proxy");
        };
        set_users("old-password");

        let secret = app_state.get_encrypt_secret();
        let token = crate::iptv::m3u::encode_m3u_catchup_token(
            &secret,
            &crate::iptv::m3u::M3uCatchupToken::new(&secret, "alice", "old-password", 1, 100),
        )
        .expect("token");

        let decoded = crate::iptv::m3u::decode_m3u_catchup_token(&secret, &token).expect("decode");
        assert!(decoded.matches_credentials(&secret, "alice", "old-password"));
        assert!(!decoded.matches_credentials(&secret, "bob", "bob-password"));
        assert!(!decoded.matches_credentials(&secret, "bob", "old-password"));

        let router = super::m3u_api_register()
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(&app_state));

        let before = router
            .clone()
            .oneshot(Request::builder().uri(format!("/m3u-catchup/{token}")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND, "valid token passes auth before password change");

        set_users("new-password");
        let after = router
            .oneshot(Request::builder().uri(format!("/m3u-catchup/{token}")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(after.status(), StatusCode::FORBIDDEN, "token must be rejected after password change");
    }

    #[tokio::test]
    async fn m3u_api_resource_rejects_bad_credentials_and_non_numeric_stream_id() {
        use crate::{api::model::create_test_app_state, model::Config};
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let app_state = create_test_app_state(Config::default());
        let router = super::m3u_api_register()
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(app_state);

        let bad_auth = router
            .clone()
            .oneshot(Request::builder().uri("/resource/m3u/nobody/wrongpass/123/logo").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(bad_auth.status(), StatusCode::FORBIDDEN);

        let bad_id = router
            .oneshot(Request::builder().uri("/resource/m3u/nobody/wrongpass/notanid/logo").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
    }
}
