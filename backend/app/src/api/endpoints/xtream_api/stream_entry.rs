use super::{
    get_query_path, get_xtream_player_api_stream_url, is_hls_playback_request, lookup_catchup_parent_virtual_id,
    override_live_hls_extension, resolve_effective_playback_extension, resolve_m3u_xtream_timeshift,
    resolve_xtream_playback_extension, timeshift_outside_catchup_limit, timeshift_target_switched_off,
    timeshift_unavailable_response, ApiStreamContext, ApiStreamRequest,
};
use crate::{
    api::{
        api_utils::{
            admission_failure_response, blocks_new_playback, create_catchup_session_key,
            create_m3u_catchup_session_key, create_playback_session_fingerprint_with_identity, evaluate_free_join,
            failover_group::{
                archive_member_order, effective_client_ip, handle_stream_failure_for_group, resolve_playback_source,
            },
            force_provider_stream_response, get_session_reservation_ttl_secs, get_user_target_by_credentials,
            is_dedicated_requested, is_running_playback, is_seekable_media_request, is_session_based_playback,
            is_stream_share_enabled, local_stream_response_guarded, maintenance_rejection_response,
            radio_head_response, radio_station_id_for, radio_stream_response_guarded, recording_vod_applies,
            redirect_response, reentry_suppressed_response, resolve_guarded_admission,
            resolve_initial_stalker_playback_url, resolve_playback_request_admission_with_playback_id,
            separate_number_and_remainder, serve_recording_vod, should_allow_exhausted_shared_reconnect,
            stream_response, tv_channel_id_for, tv_entry_head_response, tv_stream_response_guarded,
            ForceStreamRequestContext, PlaybackRequestClass, RedirectParams,
        },
        endpoints::hls_api::{
            build_virtual_hls_entry_path, handle_hls_stream_request, hls_admission_failure_manifest_response,
            hls_custom_video_manifest_response, m3u_archive_epg_reference_ts,
            m3u_catchup_epg_reference_from_session_token, user_allows_entry_filter, user_allows_entry_output,
            HlsEntryOutputScope, HlsEntryStreamContext, HlsRequestStage, HlsStreamRequest,
        },
        model::{create_custom_video_stream_response, AppState, CustomVideoStreamType, UserApiRequest, UserSession},
    },
    auth::Fingerprint,
    model::{ConfigInput, ConfigTarget, ProxyUserCredentials},
    repository::{member_to_xtream_item, xtream_get_item_for_stream_id},
    utils::{apply_timeshift, debug_if_enabled, parse_timeshift},
};
use axum::{http::HeaderMap, response::IntoResponse};
use log::{debug, error};
use shared::{
    defaults::HLS_EXT,
    model::{
        create_stream_channel_with_type, ConnectFailureReason, PlaylistEntry, PlaylistItemType, StreamChannel,
        TargetType, UserConnectionPermission, VirtualId, XtreamCluster, XtreamPlaylistItem,
    },
    utils::{sanitize_sensitive_info, Internable},
};
use std::sync::Arc;
use tuliprox_repository::target_stream_item::{classify_virtual_id, ResolvedStreamTarget};
use tuliprox_session::ResolvedIdentity;

/// Borrowed arguments of one Xtream stream request with a raw query.
pub(super) struct StreamEntryRequest<'a> {
    fingerprint: &'a Fingerprint,
    req_headers: &'a HeaderMap,
    app_state: &'a Arc<AppState>,
    api_req: &'a UserApiRequest,
    stream_req: ApiStreamRequest<'a>,
    user_target: Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)>,
    raw_query: Option<&'a str>,
    is_head: bool,
}

/// Request state that the resolution phases read and rewrite in flow order.
struct StreamEntryWork<'a> {
    req: &'a StreamEntryRequest<'a>,
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    stream_req: ApiStreamRequest<'a>,
    shifted_action_path: Option<String>,
    action_stream_id: &'a str,
    stream_ext: Option<&'a str>,
    is_hls_manifest_request: bool,
    req_virtual_id: u32,
    resolved_target: ResolvedStreamTarget,
}

impl StreamEntryWork<'_> {
    fn action_path(&self) -> &str { self.shifted_action_path.as_deref().unwrap_or(self.stream_req.action_path) }

    fn start_path(&self) -> &str { self.stream_req.own_archive.unwrap_or_else(|| self.action_path()) }

    fn is_group(&self) -> bool { self.resolved_target.group().is_some() }
}

/// Outcome of one candidate attempt: answer now, or try the next candidate.
enum CandidateOutcome {
    Respond(Box<axum::response::Response>),
    Next(Box<axum::response::Response>),
    KeepPrevious,
}

fn respond(response: axum::response::Response) -> CandidateOutcome { CandidateOutcome::Respond(Box::new(response)) }

type CandidateResult<T> = Result<T, CandidateOutcome>;

fn channel_unavailable_response(app_state: &Arc<AppState>, fingerprint: &Fingerprint) -> axum::response::Response {
    create_custom_video_stream_response(
        &app_state.provider_stream_ctx(),
        &fingerprint.addr,
        CustomVideoStreamType::ChannelUnavailable,
    )
    .into_response()
}

async fn hls_channel_unavailable_response(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    status: axum::http::StatusCode,
) -> axum::response::Response {
    hls_custom_video_manifest_response(app_state, user, CustomVideoStreamType::ChannelUnavailable, status).await
}

/// Resolves the proxy user and target of the request and applies the network access rules.
/// The returned user is the network-checked shadow the rest of the request uses.
fn resolve_stream_entry_user(
    req: &StreamEntryRequest<'_>,
) -> Result<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>, axum::http::StatusCode), Box<axum::response::Response>> {
    let auth_status = req.app_state.app_config.get_auth_error_status();
    let (user, target) = match &req.user_target {
        None => get_user_target_by_credentials(
            req.fingerprint,
            req.stream_req.username,
            req.stream_req.password,
            req.api_req,
            req.app_state,
        )
        .map_err(|err| Box::new(err.into_player_response(auth_status)))?,
        Some((user, target)) => (Arc::clone(user), Arc::clone(target)),
    };
    // Network access check only - permission check is done later with full stream info
    let user = req
        .app_state
        .check_network_access(&user, req.fingerprint)
        .map_err(|err| Box::new(err.into_player_response(auth_status)))?;
    Ok((user, target, auth_status))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn xtream_player_api_stream_with_query(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    app_state: &Arc<AppState>,
    api_req: &UserApiRequest,
    stream_req: ApiStreamRequest<'_>,
    user_target: Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)>,
    raw_query: Option<&str>,
    is_head: bool,
) -> impl IntoResponse + Send {
    let req = StreamEntryRequest {
        fingerprint,
        req_headers,
        app_state,
        api_req,
        stream_req,
        user_target,
        raw_query,
        is_head,
    };
    let (user, target, auth_status) = match resolve_stream_entry_user(&req) {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let _guard = app_state.app_config.file_locks.write_lock_str(&user.username).await;
    match run_stream_entry(&req, user, target, auth_status).await {
        Ok(response) => response,
        Err(response) => *response,
    }
}

async fn run_stream_entry(
    req: &StreamEntryRequest<'_>,
    user: Arc<ProxyUserCredentials>,
    target: Arc<ConfigTarget>,
    auth_status: axum::http::StatusCode,
) -> Result<axum::response::Response, Box<axum::response::Response>> {
    let (action_stream_id, stream_ext) = separate_number_and_remainder(req.stream_req.stream_id);
    let is_hls_manifest_request = stream_ext == Some(HLS_EXT);

    if !target.has_output(TargetType::Xtream) {
        debug!("Target has no xtream codes playlist {}", target.name);
        if is_hls_manifest_request {
            // Preserve plain auth-status behaviour for HLS manifest probes -
            // returning an HLS manifest body (even with 404) breaks auth-probes
            // and monitoring/observability that assert on the original 401/403.
            return Err(Box::new(auth_status.into_response()));
        }
        return Err(Box::new(channel_unavailable_response(req.app_state, req.fingerprint)));
    }

    let req_virtual_id: u32 =
        action_stream_id.trim().parse().map_err(|_| Box::new(axum::http::StatusCode::BAD_REQUEST.into_response()))?;

    let mut work = StreamEntryWork {
        req,
        user,
        target,
        stream_req: req.stream_req.clone(),
        shifted_action_path: None,
        action_stream_id,
        stream_ext,
        is_hls_manifest_request,
        req_virtual_id,
        resolved_target: ResolvedStreamTarget::Item,
    };
    work.resolved_target = resolve_classified_target(&work).await;
    let (mut pli, published_live) = resolve_stream_item(&work).await?;
    resolve_timeshift(&mut work, &mut pli, published_live).await?;

    // The content filter judges the requested entry once: for a member VID the group's playlist entry, never the
    // member rows that timeshift candidates or member playback are built from.
    let content_allowed = content_filter_allows(&work, &pli).await;
    let candidates = build_candidates(&work, pli).await?;

    // Resolved once here: every candidate attempt and its failure cleanup use this identity.
    let identity = req.app_state.active_users.request_identity(&work.user.username, req.fingerprint, req.is_head).await;
    let num_candidates = candidates.len();
    let mut last_response = None;
    for (cand_idx, cand_pli) in candidates.into_iter().enumerate() {
        let is_last = cand_idx + 1 == num_candidates;
        match serve_candidate(&work, cand_pli, is_last, content_allowed, &identity).await {
            CandidateOutcome::Respond(response) => return Ok(*response),
            CandidateOutcome::Next(response) => last_response = Some(*response),
            CandidateOutcome::KeepPrevious => {
                if is_last {
                    return Ok(last_response.unwrap_or_else(|| axum::http::StatusCode::NOT_FOUND.into_response()));
                }
            }
        }
    }
    Ok(last_response.unwrap_or_else(|| axum::http::StatusCode::BAD_REQUEST.into_response()))
}

async fn resolve_classified_target(work: &StreamEntryWork<'_>) -> ResolvedStreamTarget {
    let mut resolved_target = classify_virtual_id(
        &work.req.app_state.app_config,
        &work.req.app_state.playlists,
        &work.target,
        VirtualId::new(work.req_virtual_id),
    )
    .await;
    if resolved_target.group().is_none() {
        if let Some(parent_vid) =
            lookup_catchup_parent_virtual_id(work.req.app_state, &work.target, work.req_virtual_id).await
        {
            let parent_target = classify_virtual_id(
                &work.req.app_state.app_config,
                &work.req.app_state.playlists,
                &work.target,
                parent_vid,
            )
            .await;
            if parent_target.group().is_some() {
                resolved_target = parent_target;
            }
        }
    }
    resolved_target
}

/// Reads the requested playlist item. A group or member id synthesizes its member item
/// when the playlist read fails; a plain item id may still answer as a recording.
async fn resolve_stream_item(
    work: &StreamEntryWork<'_>,
) -> Result<(XtreamPlaylistItem, bool), Box<axum::response::Response>> {
    let req = work.req;
    let pli_res = xtream_get_item_for_stream_id(
        work.req_virtual_id,
        &req.app_state.app_config,
        &req.app_state.playlists,
        &work.target,
        None,
    )
    .await;
    let published_live = pli_res.as_ref().is_ok_and(|item| item.item_type.is_live());
    match pli_res {
        Ok(pli) => Ok((pli, published_live)),
        Err(err) => match &work.resolved_target {
            ResolvedStreamTarget::Group(group) => Ok((member_to_xtream_item(group, 0), published_live)),
            ResolvedStreamTarget::Member { group, index } => Ok((member_to_xtream_item(group, *index), published_live)),
            ResolvedStreamTarget::Item => {
                // The id belongs to no playlist entry. A recording id may still answer;
                // `None` means no recording to serve, so the regular fallback below runs.
                if work.stream_req.context == ApiStreamContext::Movie
                    && work.req_virtual_id >= shared::model::xtream_const::RECORDING_VOD_ID_BASE
                    && recording_vod_applies(req.app_state, &work.user, &work.target)
                {
                    if let Some(response) = serve_recording_vod(
                        req.fingerprint,
                        req.req_headers,
                        req.app_state,
                        &work.user,
                        &work.target,
                        work.req_virtual_id,
                        req.is_head,
                    )
                    .await
                    {
                        return Err(Box::new(response));
                    }
                }
                error!("Failed to read xtream item for stream id {}: {err}", work.req_virtual_id);
                if work.is_hls_manifest_request {
                    return Err(Box::new(
                        hls_channel_unavailable_response(req.app_state, &work.user, axum::http::StatusCode::NOT_FOUND)
                            .await,
                    ));
                }
                Err(Box::new(channel_unavailable_response(req.app_state, req.fingerprint)))
            }
        },
    }
}

async fn resolve_timeshift(
    work: &mut StreamEntryWork<'_>,
    pli: &mut XtreamPlaylistItem,
    published_live: bool,
) -> Result<(), Box<axum::response::Response>> {
    let req = work.req;
    // A switched-off channel stays off: no EPG replay movie may resurrect its catch-up.
    if work.stream_req.context == ApiStreamContext::Timeshift
        && timeshift_target_switched_off(&work.resolved_target, pli)
    {
        return Err(Box::new(
            timeshift_unavailable_response(req.app_state, &work.user, work.is_hls_manifest_request).await,
        ));
    }
    if work.stream_req.context != ApiStreamContext::Timeshift {
        return Ok(());
    }
    let movie = super::super::vod_catchup::resolve_timeshift_movie(
        req.app_state,
        &work.target,
        &work.user,
        published_live.then_some(pli),
        &work.resolved_target,
        work.stream_req.action_path,
        work.stream_req.own_archive,
    )
    .await;
    // What a configured replay refuses stays refused, but its movie is nothing the player could show here.
    match movie.map(|movie| movie.filter(|_| work.stream_req.own_archive.is_none())) {
        Ok(Some(movie)) => {
            // Continue through normal movie admission and playback, without the live URL or suffix.
            *pli = movie;
            work.req_virtual_id = pli.virtual_id.get();
            work.resolved_target =
                classify_virtual_id(&req.app_state.app_config, &req.app_state.playlists, &work.target, pli.virtual_id)
                    .await;
            work.stream_req.context = ApiStreamContext::Movie;
            work.stream_req.action_path = "";
            work.stream_ext = None;
            Ok(())
        }
        Ok(None) => {
            if let (Some(shift), Some((duration, start))) =
                (work.user.epg_request_timeshift.as_deref(), work.stream_req.action_path.split_once('/'))
            {
                work.shifted_action_path =
                    Some(format!("{duration}/{}", apply_timeshift(start, &parse_timeshift(Some(shift)))));
            }
            // A single channel has no group selection behind it, so its positive
            // catch-up limit is checked here on the shifted start the provider
            // request uses. Group targets keep their per-member selection below.
            let start_path = work.start_path();
            if work.resolved_target.group().is_none() && timeshift_outside_catchup_limit(pli, start_path) {
                return Err(Box::new(
                    timeshift_unavailable_response(req.app_state, &work.user, work.is_hls_manifest_request).await,
                ));
            }
            Ok(())
        }
        Err(status) => Err(Box::new(status.into_response())),
    }
}

async fn content_filter_allows(work: &StreamEntryWork<'_>, pli: &XtreamPlaylistItem) -> bool {
    if work.user.t_filter.is_none() {
        return true;
    }
    crate::api::api_utils::failover_group::content_filter_item_for_xtream(
        &work.resolved_target,
        pli,
        &work.req.app_state.app_config,
        &work.req.app_state.playlists,
        &work.target,
        None,
    )
    .await
    .is_some_and(|item| user_allows_entry_filter(&work.user, item.as_ref()))
}

async fn build_candidates(
    work: &StreamEntryWork<'_>,
    pli: XtreamPlaylistItem,
) -> Result<Vec<XtreamPlaylistItem>, Box<axum::response::Response>> {
    if work.stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
        if let Some(group) = work.resolved_target.group() {
            let start_ts = work
                .start_path()
                .split_once('/')
                .and_then(|(_, start)| crate::iptv::m3u::parse_xtream_bridge_start(start).ok())
                .unwrap_or_else(|| chrono::Utc::now().timestamp());
            let order = archive_member_order(
                work.req.app_state,
                &work.target,
                group,
                start_ts,
                work.user.is_recording_proxy_user(),
            );
            if order.is_empty() {
                return Err(Box::new(
                    timeshift_unavailable_response(work.req.app_state, &work.user, work.is_hls_manifest_request).await,
                ));
            }
            return Ok(order.into_iter().map(|idx| member_to_xtream_item(group, idx)).collect());
        }
    }
    Ok(vec![pli])
}

/// One candidate with its input, resolved extensions, and M3U timeshift outcome.
struct CandidatePrelude<'a> {
    pli: XtreamPlaylistItem,
    virtual_id: VirtualId,
    input: Arc<ConfigInput>,
    client_stream_ext: Option<&'a str>,
    m3u_timeshift: Option<crate::iptv::m3u::ResolvedM3uCatchup>,
    requested_extension: String,
}

impl CandidatePrelude<'_> {
    fn has_m3u_timeshift(&self) -> bool { self.m3u_timeshift.is_some() }
}

async fn serve_candidate(
    work: &StreamEntryWork<'_>,
    cand_pli: XtreamPlaylistItem,
    is_last: bool,
    content_allowed: bool,
    identity: &ResolvedIdentity,
) -> CandidateOutcome {
    let mut prelude = match prepare_candidate(work, cand_pli, is_last, content_allowed).await {
        Ok(prelude) => prelude,
        Err(outcome) => return outcome,
    };
    if let Some(response) = serve_special_candidate(work, &prelude, identity).await {
        return respond(response);
    }
    let session = match resolve_candidate_session(work, &mut prelude, identity).await {
        Ok(session) => session,
        Err(outcome) => return outcome,
    };
    serve_candidate_playback(work, &prelude, &session, is_last, identity).await
}

/// Refuses a candidate with the answer that fits the request: a manifest for HLS, else the plain failure.
async fn refused_admission_response(
    work: &StreamEntryWork<'_>,
    stream_channel: StreamChannel,
    provider_name: Arc<str>,
    is_hls: bool,
    reason: ConnectFailureReason,
) -> axum::response::Response {
    let req = work.req;
    if is_hls {
        return hls_admission_failure_manifest_response(
            req.app_state,
            req.fingerprint,
            &work.user,
            stream_channel,
            provider_name,
            req.req_headers,
            reason,
        )
        .await;
    }
    admission_failure_response(
        req.app_state,
        req.fingerprint,
        &work.user,
        stream_channel,
        provider_name,
        req.req_headers,
        reason,
    )
}

async fn expired_user_outcome(
    work: &StreamEntryWork<'_>,
    pli: &XtreamPlaylistItem,
    effective_stream_ext: Option<&str>,
) -> Option<CandidateOutcome> {
    let req = work.req;
    if !work.user.permission_denied(&req.app_state.app_config) {
        return None;
    }
    let stream_channel = create_stream_channel_with_type(work.target.id, pli, pli.item_type);
    Some(respond(
        refused_admission_response(
            work,
            stream_channel,
            pli.input_name.clone(),
            is_hls_playback_request(effective_stream_ext, pli),
            ConnectFailureReason::UserAccountExpired,
        )
        .await,
    ))
}

async fn prepare_candidate<'a>(
    work: &StreamEntryWork<'a>,
    cand_pli: XtreamPlaylistItem,
    is_last: bool,
    content_allowed: bool,
) -> CandidateResult<CandidatePrelude<'a>> {
    let req = work.req;
    let mut pli = cand_pli;
    let virtual_id = pli.virtual_id;
    let input_option = if pli.item_type.is_video() {
        let owner =
            req.app_state.app_config.vod_catalogue_sources(&work.target.name).owner_of(&pli.input_name).cloned();
        let Some(owner) = owner else {
            return Err(CandidateOutcome::KeepPrevious);
        };
        Some(owner)
    } else {
        req.app_state.app_config.get_input_by_name(&pli.input_name)
    };
    let client_stream_ext = input_option
        .as_deref()
        .map_or(work.stream_ext, |input| override_live_hls_extension(work.stream_req.context, input, work.stream_ext));
    // Resolve M3U timeshift once before the admission/output gates so HLS-ness checks
    // observe the resolved archive URL extension while preserving error precedence.
    let start_path = work.start_path();
    let m3u_timeshift_result = if work.stream_req.context == ApiStreamContext::Timeshift {
        input_option.as_deref().map_or(Ok(None), |input| resolve_m3u_xtream_timeshift(input, &pli, start_path))
    } else {
        Ok(None)
    };
    let has_m3u_timeshift = matches!(m3u_timeshift_result, Ok(Some(_)));
    if let Ok(Some(resolved)) = m3u_timeshift_result.as_ref() {
        pli.url = resolved.url.as_str().intern();
    }
    let requested_extension =
        resolve_effective_playback_extension(has_m3u_timeshift, client_stream_ext, &pli).unwrap_or_default();
    let effective_stream_ext = (!requested_extension.is_empty()).then_some(requested_extension.as_str());
    let is_hls_manifest_request = effective_stream_ext == Some(HLS_EXT);

    let output_scope =
        if work.stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
            HlsEntryOutputScope::LiveCluster
        } else {
            HlsEntryOutputScope::ItemType(pli.item_type)
        };
    let output_allowed = content_allowed && user_allows_entry_output(&work.user, output_scope);
    if !output_allowed {
        if is_last {
            if is_hls_manifest_request {
                return Err(respond(
                    hls_channel_unavailable_response(req.app_state, &work.user, axum::http::StatusCode::NOT_FOUND)
                        .await,
                ));
            }
            return Err(respond(channel_unavailable_response(req.app_state, req.fingerprint)));
        }
        return Err(CandidateOutcome::KeepPrevious);
    }

    let check_vid = work.resolved_target.group().map_or(virtual_id, |g| g.group_vid);
    if req.app_state.active_users.is_user_blocked_for_stream(&work.user.username, check_vid).await {
        return Err(respond(axum::http::StatusCode::BAD_REQUEST.into_response()));
    }

    let Some(input) = input_option else {
        if is_last {
            return Err(respond(axum::http::StatusCode::BAD_REQUEST.into_response()));
        }
        return Err(CandidateOutcome::KeepPrevious);
    };

    if let Some(outcome) = expired_user_outcome(work, &pli, effective_stream_ext).await {
        return Err(outcome);
    }

    let m3u_timeshift = match m3u_timeshift_result {
        Ok(m) => m,
        Err(err) => {
            if is_last {
                debug!("M3U Xtream timeshift rejected for stream {virtual_id}: {err}");
                return Err(respond(axum::http::StatusCode::BAD_REQUEST.into_response()));
            }
            return Err(CandidateOutcome::KeepPrevious);
        }
    };

    // TV channels and radio stations have no archive source: a
    // timeshift request for them stays unavailable instead of
    // silently serving the live stream.
    if work.stream_req.context == ApiStreamContext::Timeshift
        && (radio_station_id_for(&input, pli.override_source_url()).is_some()
            || tv_channel_id_for(&input, pli.override_source_url()).is_some())
    {
        return Err(respond(timeshift_unavailable_response(req.app_state, &work.user, is_hls_manifest_request).await));
    }

    Ok(CandidatePrelude { pli, virtual_id, input, client_stream_ext, m3u_timeshift, requested_extension })
}

async fn serve_tv_candidate(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    identity: &ResolvedIdentity,
    channel_id: &str,
) -> axum::response::Response {
    let req = work.req;
    let pli = &prelude.pli;
    let input = &prelude.input;
    let virtual_id = prelude.virtual_id;
    if req.is_head {
        return tv_entry_head_response(req.app_state, channel_id, prelude.requested_extension == HLS_EXT)
            .await
            .into_response();
    }
    let guarded = resolve_guarded_admission(
        req.app_state,
        &work.user,
        req.fingerprint,
        identity,
        virtual_id.get(),
        req.req_headers,
    )
    .await;
    if guarded.is_reentry_suppressed() {
        return reentry_suppressed_response();
    }
    let is_hls_request = prelude.requested_extension == HLS_EXT;
    tv_stream_response_guarded(
        req.fingerprint,
        req.app_state,
        pli.to_stream_channel(work.target.id),
        channel_id,
        req.req_headers,
        input,
        &work.target,
        &work.user,
        guarded.admission.permission(),
        guarded.admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal),
        Some(guarded.playback_session_token.as_str()),
        Some(guarded.request_class),
        guarded.grace_mode,
        Some(guarded.transition_guard),
        is_hls_request,
        req.is_head,
    )
    .await
    .into_response()
}

async fn serve_radio_candidate(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    identity: &ResolvedIdentity,
    station_id: &str,
) -> axum::response::Response {
    let req = work.req;
    let pli = &prelude.pli;
    let input = &prelude.input;
    if req.is_head {
        return radio_head_response(req.app_state, station_id, req.req_headers).await.into_response();
    }
    if !crate::api::api_utils::radio_station_request_valid(req.app_state, input, station_id).await {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let guarded = resolve_guarded_admission(
        req.app_state,
        &work.user,
        req.fingerprint,
        identity,
        prelude.virtual_id.get(),
        req.req_headers,
    )
    .await;
    if guarded.is_reentry_suppressed() {
        return reentry_suppressed_response();
    }
    radio_stream_response_guarded(
        req.fingerprint,
        req.app_state,
        pli.to_stream_channel(work.target.id),
        station_id,
        req.req_headers,
        input,
        &work.target,
        &work.user,
        guarded.admission.permission(),
        guarded.admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal),
        Some(guarded.playback_session_token.as_str()),
        Some(guarded.request_class),
        guarded.grace_mode,
        Some(guarded.transition_guard),
        req.is_head,
    )
    .await
    .into_response()
}

/// Answers a radio, TV, or local candidate through its guarded stream response.
/// Returns `None` for a regular candidate that continues to session playback.
async fn serve_special_candidate(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    identity: &ResolvedIdentity,
) -> Option<axum::response::Response> {
    let req = work.req;
    let pli = &prelude.pli;
    let input = &prelude.input;
    let virtual_id = prelude.virtual_id;

    if let Some(station_id) = radio_station_id_for(input, pli.override_source_url()) {
        return Some(serve_radio_candidate(work, prelude, identity, &station_id).await);
    }

    if let Some(channel_id) = tv_channel_id_for(input, pli.override_source_url()) {
        return Some(serve_tv_candidate(work, prelude, identity, &channel_id).await);
    }

    if pli.item_type.is_local() {
        let guarded = resolve_guarded_admission(
            req.app_state,
            &work.user,
            req.fingerprint,
            identity,
            virtual_id.get(),
            req.req_headers,
        )
        .await;
        if guarded.is_reentry_suppressed() {
            return Some(reentry_suppressed_response());
        }
        return Some(
            local_stream_response_guarded(
                req.fingerprint,
                req.app_state,
                pli.to_stream_channel(work.target.id),
                req.req_headers,
                input,
                &work.target,
                &work.user,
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

    None
}

/// Session and extension state of one candidate after the Stalker URL resolution.
struct CandidateSession {
    session_key: String,
    user_session: Option<UserSession>,
    session_url: Arc<str>,
    playback_ext: String,
    requested_extension: String,
    cluster: XtreamCluster,
    item_type: PlaylistItemType,
}

impl CandidateSession {
    fn effective_playback_ext(&self) -> &str {
        if self.playback_ext.is_empty() {
            &self.requested_extension
        } else {
            &self.playback_ext
        }
    }

    fn stream_ext(&self) -> Option<&str> {
        (!self.requested_extension.is_empty()).then_some(self.requested_extension.as_str())
    }
}

async fn resolve_session_url(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    user_session: Option<&UserSession>,
    cluster: XtreamCluster,
    item_type: PlaylistItemType,
    playback_ext: &str,
) -> CandidateResult<Arc<str>> {
    let req = work.req;
    let pli = &prelude.pli;
    let virtual_id = prelude.virtual_id;
    Ok(if let Some(session) = user_session {
        if session.permission == UserConnectionPermission::Exhausted {
            let stream_channel = create_stream_channel_with_type(work.target.id, pli, item_type);
            return Err(respond(
                refused_admission_response(
                    work,
                    stream_channel,
                    session.provider.clone(),
                    playback_ext == HLS_EXT,
                    ConnectFailureReason::UserConnectionsExhausted,
                )
                .await,
            ));
        }

        if req.app_state.active_provider.is_over_limit(&session.provider) {
            let stream_channel = create_stream_channel_with_type(work.target.id, pli, item_type);
            return Err(respond(
                refused_admission_response(
                    work,
                    stream_channel,
                    session.provider.clone(),
                    playback_ext == HLS_EXT,
                    ConnectFailureReason::ProviderConnectionsExhausted,
                )
                .await,
            ));
        }

        let stream_channel = create_stream_channel_with_type(work.target.id, pli, item_type);

        if session.virtual_id == virtual_id.get()
            && is_seekable_media_request(cluster, req.req_headers, Some(playback_ext))
        {
            // partial request means we are in reverse proxy mode, seek happened
            let (input, stream_channel) =
                crate::api::api_utils::sticky_playback_context(req.app_state, session, &prelude.input, stream_channel);
            return Err(respond(
                force_provider_stream_response(
                    req.fingerprint,
                    req.app_state,
                    session,
                    stream_channel,
                    ForceStreamRequestContext {
                        is_head: req.is_head,
                        req_headers: req.req_headers,
                        input: &input,
                        user: &work.user,
                        session_reservation_ttl_secs: get_session_reservation_ttl_secs(req.app_state, item_type),
                        content_representation:
                            crate::api::model::ProviderContentRepresentationMode::for_playback_extension(playback_ext),
                    },
                    None,
                )
                .await
                .into_response(),
            ));
        }

        if prelude.has_m3u_timeshift() {
            pli.url.clone()
        } else {
            session.stream_url.clone()
        }
    } else {
        pli.url.clone()
    })
}

async fn resolve_candidate_session(
    work: &StreamEntryWork<'_>,
    prelude: &mut CandidatePrelude<'_>,
    identity: &ResolvedIdentity,
) -> CandidateResult<CandidateSession> {
    let req = work.req;
    let has_m3u_timeshift = prelude.has_m3u_timeshift();
    let pli = &mut prelude.pli;
    let virtual_id = prelude.virtual_id;
    let is_group = work.is_group();

    let (cluster, item_type) =
        if work.stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
            (XtreamCluster::Video, PlaylistItemType::Catchup)
        } else {
            (pli.xtream_cluster, pli.item_type)
        };

    let url_before_stalker = Arc::clone(&pli.url);
    if !is_group {
        pli.url = match resolve_initial_stalker_playback_url(
            req.app_state,
            &prelude.input,
            &work.user,
            pli.provider_id,
            pli.xtream_cluster,
            item_type,
            &pli.url,
        )
        .await
        {
            Ok(url) => url,
            Err(err) => {
                error!("Failed to resolve initial Stalker playback URL: {}", sanitize_sensitive_info(&err.to_string()));
                return Err(respond(axum::http::StatusCode::BAD_GATEWAY.into_response()));
            }
        };
    }

    let requested_extension = if !has_m3u_timeshift && !is_group && !Arc::ptr_eq(&url_before_stalker, &pli.url) {
        resolve_xtream_playback_extension(prelude.client_stream_ext, pli).unwrap_or_default()
    } else {
        std::mem::take(&mut prelude.requested_extension)
    };

    debug_if_enabled!(
        "ID chain for xtream endpoint: request_stream_id={} -> action_stream_id={} -> req_virtual_id={} -> virtual_id={virtual_id}",
        work.stream_req.stream_id,
        work.action_stream_id,
        work.req_virtual_id
    );
    // Derive the playback extension from get_query_path so session semantics match
    // the actual path it will route. Falls back to requested_extension when empty.
    #[allow(clippy::needless_borrow, clippy::borrow_deref_ref)]
    let (_, playback_ext) = get_query_path(work.action_path(), Some(&requested_extension), pli, req.app_state);

    let session_vid = if is_group { work.req_virtual_id } else { virtual_id.get() };
    let session_key = if let Some(resolved) = prelude.m3u_timeshift.as_ref() {
        create_m3u_catchup_session_key(identity, &work.user.username, session_vid, &resolved.discriminator)
    } else if item_type == PlaylistItemType::Catchup {
        create_catchup_session_key(identity, &work.user.username, session_vid, work.action_path())
    } else {
        create_playback_session_fingerprint_with_identity(
            identity,
            req.fingerprint,
            &work.user.username,
            virtual_id.get(),
            item_type,
            Some(if playback_ext.is_empty() { requested_extension.as_str() } else { playback_ext.as_str() }),
        )
    };
    let playback_ext_ref: &str = if playback_ext.is_empty() { &requested_extension } else { &playback_ext };
    let user_session = req.app_state.active_users.get_and_update_user_session(&work.user.username, &session_key).await;

    let session_url =
        resolve_session_url(work, prelude, user_session.as_ref(), cluster, item_type, playback_ext_ref).await?;

    Ok(CandidateSession {
        session_key,
        user_session,
        session_url,
        playback_ext,
        requested_extension,
        cluster,
        item_type,
    })
}

fn eviction_reentry_guard<'a>(
    item_type: PlaylistItemType,
    playback_ext: &str,
    session_key: &'a str,
    virtual_id: VirtualId,
) -> crate::api::api_utils::EvictionReentryGuard<'a> {
    if item_type == PlaylistItemType::Catchup
        || !crate::api::api_utils::is_socket_bound_playback_session(item_type, Some(playback_ext))
    {
        crate::api::api_utils::EvictionReentryGuard::Session(session_key)
    } else {
        crate::api::api_utils::EvictionReentryGuard::SocketPlayback { virtual_id }
    }
}

/// Admission outcome of one candidate, resolved once for the playback attempt.
struct CandidateAdmission {
    connection_admission: tuliprox_session::ConnectionAdmission,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    grace_mode: Option<tuliprox_session::GraceMode>,
    request_class: PlaybackRequestClass,
    allow_exhausted_shared_reconnect: bool,
    may_free_join: bool,
}

async fn exhausted_admission_outcome(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    session: &CandidateSession,
    playback_ext: &str,
    admission: &tuliprox_session::ConnectionAdmission,
    allow_exhausted_shared_reconnect: bool,
    may_free_join: bool,
) -> Option<CandidateOutcome> {
    let pli = &prelude.pli;
    let item_type = session.item_type;
    if admission.permission() != UserConnectionPermission::Exhausted
        || allow_exhausted_shared_reconnect
        || may_free_join
    {
        return None;
    }
    if admission.is_reentry_suppressed() {
        return Some(respond(reentry_suppressed_response()));
    }
    let stream_channel = create_stream_channel_with_type(work.target.id, pli, item_type);
    Some(respond(
        refused_admission_response(
            work,
            stream_channel,
            prelude.input.name.clone(),
            playback_ext == HLS_EXT,
            ConnectFailureReason::UserConnectionsExhausted,
        )
        .await,
    ))
}

async fn resolve_candidate_admission(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    session: &CandidateSession,
) -> CandidateResult<CandidateAdmission> {
    let req = work.req;
    let pli = &prelude.pli;
    let item_type = session.item_type;
    let playback_ext = session.effective_playback_ext();

    // A group checks maintenance per member during selection; its representative input says nothing.
    if !work.is_group()
        && !is_running_playback(session.user_session.as_ref())
        && blocks_new_playback(req.app_state, &prelude.input, &work.user, false)
    {
        let stream_channel = create_stream_channel_with_type(work.target.id, pli, item_type);
        return Err(respond(
            maintenance_rejection_response(
                req.app_state,
                req.fingerprint,
                &work.user,
                stream_channel,
                &prelude.input,
                req.req_headers,
                playback_ext == HLS_EXT,
                req.is_head,
            )
            .await,
        ));
    }

    let playback_id = if crate::api::api_utils::should_redirect_playback(
        req.app_state,
        &prelude.input,
        &work.target,
        &work.user,
        item_type,
        pli.url.as_ref(),
        session.stream_ext(),
    ) {
        None
    } else {
        crate::api::api_utils::effective_playback_id_for_user(
            &req.app_state.app_config.config.load(),
            &work.user,
            req.req_headers,
        )
    };
    let (connection_admission, grace_mode, request_class) = resolve_playback_request_admission_with_playback_id(
        &req.app_state.admission_ctx(),
        &work.user,
        req.fingerprint,
        session.user_session.as_ref(),
        &session.session_key,
        false,
        eviction_reentry_guard(item_type, playback_ext, &session.session_key, prelude.virtual_id),
        false,
        false,
        playback_id,
    )
    .await;
    let connection_permission = connection_admission.permission();
    let connection_kind = connection_admission
        .kind()
        .or(session.user_session.as_ref().and_then(|session| session.connection_kind))
        .unwrap_or(crate::api::model::ConnectionKind::Normal);
    let allow_exhausted_shared_reconnect = should_allow_exhausted_shared_reconnect(
        is_stream_share_enabled(item_type, &work.target),
        session.user_session.as_ref(),
        prelude.virtual_id.get(),
        session.session_url.as_ref(),
    );
    let may_free_join = evaluate_free_join(
        req.app_state,
        &work.user,
        connection_permission,
        is_stream_share_enabled(item_type, &work.target),
    )
    .await;
    if let Some(outcome) = exhausted_admission_outcome(
        work,
        prelude,
        session,
        playback_ext,
        &connection_admission,
        allow_exhausted_shared_reconnect,
        may_free_join,
    )
    .await
    {
        return Err(outcome);
    }

    Ok(CandidateAdmission {
        connection_admission,
        connection_permission,
        connection_kind,
        grace_mode,
        request_class,
        allow_exhausted_shared_reconnect,
        may_free_join,
    })
}

async fn serve_hls_candidate(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    session: &CandidateSession,
    admission: &CandidateAdmission,
    identity: &ResolvedIdentity,
    stream_url: &Arc<str>,
) -> CandidateOutcome {
    let req = work.req;
    let pli = &prelude.pli;
    let Some(stream_context) = HlsEntryStreamContext::from_playlist_item(pli) else {
        error!("HLS input stream identity missing for virtual_id={}; refresh target playlist", pli.virtual_id);
        return respond(axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response());
    };
    let original_hls_entry_path =
        build_virtual_hls_entry_path(&work.target, &prelude.input, &work.user, pli.virtual_id.get());
    let archive_reference = m3u_archive_epg_reference_ts(stream_url.as_ref())
        .or_else(|| m3u_archive_epg_reference_ts(pli.url.as_ref()))
        .or_else(|| m3u_catchup_epg_reference_from_session_token(&session.session_key));
    return respond(
        handle_hls_stream_request(HlsStreamRequest {
            fingerprint: req.fingerprint,
            app_state: req.app_state,
            user: &work.user,
            target: &work.target,
            user_session: session.user_session.as_ref(),
            session_token_hint: Some(session.session_key.as_str()),
            hls_url: stream_url,
            archive_reference,
            stream_context,
            input: &prelude.input,
            req_headers: req.req_headers,
            connection_permission: admission.connection_permission,
            connection_kind: admission.connection_admission.kind(),
            original_hls_entry_path: &original_hls_entry_path,
            stage: HlsRequestStage::Entry,
            entry_identity: Some(identity),
            is_head: req.is_head,
        })
        .await
        .into_response(),
    );
}

async fn bound_prefer_for(
    work: &StreamEntryWork<'_>,
    req: &StreamEntryRequest<'_>,
    session: &CandidateSession,
    is_live: bool,
) -> Option<usize> {
    let bound = session
        .user_session
        .as_ref()
        .and_then(|session| session.member_binding.as_ref())
        .filter(|b| work.resolved_target.group().is_some_and(|g| b.group_vid == g.group_vid.get()))
        .map(|b| b.member_index);
    if bound.is_some() || !is_live {
        return bound;
    }
    let group = work.resolved_target.group()?;
    let client_ip = effective_client_ip(&req.fingerprint.client_ip, &req.fingerprint.addr);
    let member_vid = req
        .app_state
        .active_users
        .manual_switch_preference(&work.user.username, &client_ip, work.target.id, group.group_vid.get())
        .await?;
    group.members.iter().position(|m| m.member_vid.get() == member_vid)
}

async fn serve_candidate_playback(
    work: &StreamEntryWork<'_>,
    prelude: &CandidatePrelude<'_>,
    session: &CandidateSession,
    is_last: bool,
    identity: &ResolvedIdentity,
) -> CandidateOutcome {
    let req = work.req;
    let pli = &prelude.pli;
    let item_type = session.item_type;
    let playback_ext = session.effective_playback_ext();

    let admission = match resolve_candidate_admission(work, prelude, session).await {
        Ok(admission) => admission,
        Err(outcome) => return outcome,
    };

    let redirect_params = RedirectParams {
        item: pli,
        provider_id: pli.get_provider_id(),
        cluster: session.cluster,
        target_type: TargetType::Xtream,
        target: &work.target,
        input: &prelude.input,
        user: &work.user,
        stream_ext: session.stream_ext(),
        req_context: work.stream_req.context,
        action_path: work.action_path(),
        client_ip: &req.fingerprint.trusted_addr().to_string(),
        provider_allocation_id: None,
    };
    if let Some(response) = redirect_response(req.app_state, &redirect_params).await {
        return respond(response.into_response());
    }

    #[allow(clippy::needless_borrow)]
    let (query_path, _extension) =
        get_query_path(work.action_path(), Some(&session.requested_extension), pli, req.app_state);

    let Some(stream_url) =
        get_xtream_player_api_stream_url(&prelude.input, work.stream_req.context, &query_path, &session.session_url)
    else {
        if is_last {
            return respond(axum::http::StatusCode::BAD_REQUEST.into_response());
        }
        return CandidateOutcome::KeepPrevious;
    };

    let is_session_request = is_session_based_playback(item_type, Some(playback_ext));
    // Reverse proxy mode - only route genuine HLS into the HLS handler, not DASH
    if is_session_request && playback_ext == shared::defaults::HLS_EXT {
        return serve_hls_candidate(work, prelude, session, &admission, identity, &stream_url).await;
    }

    let archive_reference = m3u_archive_epg_reference_ts(stream_url.as_ref())
        .or_else(|| m3u_archive_epg_reference_ts(pli.url.as_ref()))
        .or_else(|| m3u_catchup_epg_reference_from_session_token(&session.session_key));
    let mut stream_channel =
        create_stream_channel_with_type(work.target.id, pli, item_type).with_epg_reference_ts(archive_reference);
    if let Some(group) = work.resolved_target.group() {
        stream_channel.group_virtual_id = Some(group.group_vid.get());
    }

    let pinned_provider = session
        .user_session
        .as_ref()
        .filter(|_| item_type.requires_provider_affinity())
        .map(|session| &session.provider);

    let is_live = work.stream_req.context != ApiStreamContext::Timeshift && pli.item_type != PlaylistItemType::Catchup;
    let bound_prefer = bound_prefer_for(work, req, session, is_live).await;
    let source = resolve_playback_source(&work.resolved_target, is_live, &prelude.input, &stream_url, bound_prefer);

    let dedicated = is_dedicated_requested(req.raw_query);
    let outcome = stream_response(
        req.fingerprint,
        req.app_state,
        session.session_key.as_str(),
        Some(admission.request_class),
        stream_channel,
        source,
        pinned_provider,
        req.req_headers,
        &work.target,
        &work.user,
        admission.connection_permission,
        admission.connection_kind,
        admission.allow_exhausted_shared_reconnect,
        admission.grace_mode,
        admission.may_free_join,
        dedicated,
        req.is_head,
    )
    .await;

    if outcome.is_success() || is_last {
        return respond(outcome.into_response());
    }

    // A failed HEAD probe stays read-only: no binding, no failure handling.
    if !req.is_head {
        handle_stream_failure_for_group(
            req.app_state,
            &work.user.username,
            session.session_key.as_str(),
            outcome.failure_class,
            work.resolved_target.group().map(|g| &**g),
            pli.virtual_id,
        )
        .await;
        req.app_state.active_users.rebind_identity(&work.user.username, req.fingerprint, identity).await;
    }
    CandidateOutcome::Next(Box::new(outcome.into_response()))
}
