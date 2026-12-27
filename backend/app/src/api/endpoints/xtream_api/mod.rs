// https://github.com/tellytv/go.xtream-codes/blob/master/structs.go
// Xtream api -> https://9tzx6f0ozj.apidog.io/
use super::m3u_api::{apply_generated_archive_provider_template, resolve_effective_source_url};
use crate::{
    api::{
        api_utils,
        api_utils::{
            admission_failure_response, blocks_new_playback, coalesce_byte_stream, create_api_proxy_user,
            create_catchup_session_key, create_m3u_catchup_session_key,
            create_playback_session_fingerprint_with_identity, create_session_fingerprint_with_identity,
            empty_json_response_as_array, empty_json_response_as_object, evaluate_free_join,
            failover_group::{archive_member_order, handle_stream_failure_for_group, resolve_playback_source},
            force_provider_stream_response, get_session_reservation_ttl_secs, get_user_target,
            get_user_target_by_credentials, internal_server_error, is_dedicated_requested, is_running_playback,
            is_seekable_media_request, is_session_based_playback, is_stream_share_enabled, local_stream_response,
            local_stream_response_guarded, maintenance_rejection_response, radio_head_response, radio_station_id_for,
            radio_stream_response_guarded, recording_vod_applies, recording_vod_documents, recording_vod_info,
            redirect, redirect_response, reentry_suppressed_response, resolve_initial_stalker_playback_url,
            resource_proxy_response, resource_redirect_or_proxy, separate_number_and_remainder, serve_recording_vod,
            should_allow_exhausted_shared_reconnect, stream_response, stream_response_with_provider_handle,
            try_option_bad_request, try_result_bad_request, try_unwrap_body, tv_channel_id_for, tv_entry_head_response,
            tv_stream_response_guarded, visible_recording_by_vod_id, AppendRecordingVod, ProviderStreamRequest,
            RedirectParams, RedirectSigningItem,
        },
        endpoints::{
            hls_api::{
                build_virtual_hls_entry_path, handle_hls_stream_request, hls_admission_failure_manifest_response,
                hls_custom_video_manifest_response, m3u_archive_epg_reference_ts,
                m3u_catchup_epg_reference_from_session_token, user_allows_entry_filter, user_allows_entry_output,
                HlsEntryOutputScope, HlsEntryStreamContext, HlsRequestStage, HlsStreamRequest,
            },
            list_etag::{self, ListRequest},
            recording_api::AppRecordingVisibility,
            xmltv_api::{get_empty_epg_response, get_epg_path_for_target_by_type, serve_local_epg, LocalGuideArchive},
        },
        model::{
            create_custom_video_stream_response, AppState, CustomVideoStreamType, UserApiRequest,
            UserApiRequestQueryOrBody, XtreamAuthorizationResponse,
        },
    },
    auth::{verify_access_token, Fingerprint},
    iptv::{
        m3u::{is_xtream_m3u_catchup_supported, resolve_xtream_m3u_catchup_url, ResolvedM3uCatchup},
        xtream::{self, create_vod_info_from_item},
    },
    model::{
        xtream_mapping_option_from_target_options, AppConfig, ConfigInput, ConfigInputFlags, ConfigTarget, InputSource,
        ProxyUserCredentials,
    },
    repository::{
        get_collection_path, get_target_id_mapping, get_target_id_mapping_file, get_target_storage_path,
        user_get_bouquet_filter, user_get_category_order, xtream_cluster_category_collection, xtream_get_file_path,
        xtream_get_item_for_stream_id, xtream_get_storage_path, xtream_load_rewrite_playlist,
        xtream_read_playlist_categories, BPlusTreeQuery, GroupMember, ListDelta, VirtualIdRecord,
    },
    utils::{
        apply_timeshift, debug_if_enabled, file_exists_async, parse_timeshift, prepare_xtream_resource_hosts, request,
        trace_if_enabled,
    },
};
use axum::{http::HeaderMap, response::IntoResponse};
use bytes::Bytes;
use futures::{
    stream::{self, StreamExt},
    Stream,
};
use log::{debug, error, warn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use shared::{
    concat_string,
    defaults::{HLS_EXT, TS_EXT},
    error::TuliproxError,
    model::{
        archive_info, create_stream_channel_with_type,
        xtream_const::{RECORDINGS_VOD_CATEGORY_ID, RECORDING_VOD_ID_BASE},
        ClusterFlags, ConnectFailureReason, PlaylistEntry, PlaylistItemType, ProxyType, ShortEpgResultDto,
        StreamProperties, TargetType, UiPlaylistItem, UserConnectionPermission, VirtualId, XtreamCluster,
        XtreamPlaylistItem,
    },
    utils::{
        deserialize_as_string, extract_extension_from_url, generate_provider_playlist_uuid, sanitize_sensitive_info,
        trim_slash, Internable,
    },
};
use std::{
    borrow::Cow,
    fmt::{Display, Formatter, Write},
    str::FromStr,
    sync::Arc,
};
use tuliprox_repository::target_stream_item::{classify_virtual_id, member_to_xtream_item, ResolvedStreamTarget};
// https://github.com/tellytv/go.xtream-codes/blob/master/structs.go
// Xtream api -> https://9tzx6f0ozj.apidog.io/

#[derive(Serialize, Deserialize, Debug, Copy, Clone, Eq, PartialEq)]
pub enum ApiStreamContext {
    LiveAlt,
    Live,
    Movie,
    Series,
    Timeshift,
}

impl ApiStreamContext {
    const LIVE: &'static str = "live";
    const MOVIE: &'static str = "movie";
    const SERIES: &'static str = "series";
    const TIMESHIFT: &'static str = "timeshift";

    pub(in crate::api) const fn cluster(self) -> XtreamCluster {
        match self {
            Self::LiveAlt | Self::Live | Self::Timeshift => XtreamCluster::Live,
            Self::Movie => XtreamCluster::Video,
            Self::Series => XtreamCluster::Series,
        }
    }
}

impl Display for ApiStreamContext {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Live | Self::LiveAlt => Self::LIVE,
                Self::Movie => Self::MOVIE,
                Self::Series => Self::SERIES,
                Self::Timeshift => Self::TIMESHIFT,
            }
        )
    }
}

impl TryFrom<XtreamCluster> for ApiStreamContext {
    type Error = String;
    fn try_from(cluster: XtreamCluster) -> Result<Self, Self::Error> {
        match cluster {
            XtreamCluster::Live => Ok(Self::Live),
            XtreamCluster::Video => Ok(Self::Movie),
            XtreamCluster::Series => Ok(Self::Series),
        }
    }
}

impl FromStr for ApiStreamContext {
    type Err = TuliproxError;

    fn from_str(s: &str) -> Result<Self, TuliproxError> {
        match s.to_lowercase().as_str() {
            Self::LIVE => Ok(Self::Live),
            Self::MOVIE => Ok(Self::Movie),
            Self::SERIES => Ok(Self::Series),
            Self::TIMESHIFT => Ok(Self::Timeshift),
            _ => Err(TuliproxError::ApiXtream(format!("Unknown ApiStreamContext: {s}"))),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
pub struct ApiStreamRequest<'a> {
    pub context: ApiStreamContext,
    pub access_token: bool,
    pub username: &'a str,
    pub password: &'a str,
    pub stream_id: &'a str,
    pub action_path: &'a str,
    /// The action path with its start in UTC, for a player that shows the archive of the channel itself. The start in
    /// `action_path` follows the clock of the guide, and the movie of a configured replay does not take over.
    pub own_archive: Option<&'a str>,
}

impl<'a> ApiStreamRequest<'a> {
    pub const fn from(
        context: ApiStreamContext,
        username: &'a str,
        password: &'a str,
        stream_id: &'a str,
        action_path: &'a str,
    ) -> Self {
        Self { context, access_token: false, username, password, stream_id, action_path, own_archive: None }
    }
    pub const fn from_access_token(
        context: ApiStreamContext,
        password: &'a str,
        stream_id: &'a str,
        action_path: &'a str,
    ) -> Self {
        Self { context, access_token: true, username: "", password, stream_id, action_path, own_archive: None }
    }
}

#[derive(Serialize, Deserialize)]
struct XtreamCategoryEntry {
    #[serde(deserialize_with = "deserialize_as_string")]
    category_id: String,
    category_name: String,
    #[serde(default)]
    parent_id: u32,
}

pub(in crate::api) fn get_xtream_player_api_stream_url(
    input: &ConfigInput,
    context: ApiStreamContext,
    action_path: &str,
    fallback_url: &Arc<str>,
) -> Option<Arc<str>> {
    // The resolved M3U archive URL is authoritative for timeshift requests.
    if context == ApiStreamContext::Timeshift && input.input_type.is_m3u() && !fallback_url.is_empty() {
        return Some(fallback_url.clone());
    }

    if input.input_type.is_media_server() || fallback_url.starts_with("media-server://") {
        return (!fallback_url.is_empty()).then(|| fallback_url.clone());
    }

    if let Some(input_user_info) = input.get_user_info() {
        let ctx = match context {
            ApiStreamContext::LiveAlt | ApiStreamContext::Live => {
                let use_prefix = input.has_flag(ConfigInputFlags::XtreamLiveStreamUsePrefix);
                String::from(if use_prefix { "live" } else { "" })
            }
            ApiStreamContext::Movie | ApiStreamContext::Series | ApiStreamContext::Timeshift => context.to_string(),
        };
        let mut parts = vec![
            trim_slash(&input_user_info.base_url),
            trim_slash(&ctx),
            trim_slash(&input_user_info.username),
            trim_slash(&input_user_info.password),
            trim_slash(action_path),
        ];
        parts.retain(|s| !s.is_empty());
        Some(parts.join("/").into())
    } else if !fallback_url.is_empty() {
        Some(fallback_url.clone())
    } else {
        None
    }
}

async fn get_user_info(
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    app_state: &AppState,
) -> Option<XtreamAuthorizationResponse> {
    let server_info = app_state.app_config.get_user_server_info(user)?;
    let active_connections = app_state.active_users.user_connections(&user.username).await;

    let config = app_state.app_config.config.load();
    let inputs_exp_date =
        user.exp_date_from_inputs.then(|| app_state.app_config.target_inputs_exp_date(&target.name)).flatten();

    Some(XtreamAuthorizationResponse::new(
        &server_info,
        user,
        active_connections,
        config.user_access_control,
        inputs_exp_date,
    ))
}

async fn account_info_response(
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    app_state: &AppState,
) -> axum::response::Response {
    let Some(info) = get_user_info(user, target, app_state).await else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let player_api_path = crate::api::auth_middleware::player_api_path(&app_state.app_config.config.load(), user);
    let mut response = axum::response::Json(info).into_response();
    if let Some(path) = player_api_path {
        if let Ok(value) = axum::http::HeaderValue::from_str(&path) {
            response
                .headers_mut()
                .insert(axum::http::HeaderName::from_static(shared::model::HEADER_TULIPROX_PLAYER_API_PATH), value);
        }
    }
    response
}

async fn lookup_catchup_parent_virtual_id(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    req_virtual_id: u32,
) -> Option<VirtualId> {
    if target.use_memory_cache {
        let playlists = app_state.playlists.data.read().await;
        if let Some(storage) = playlists.get(&target.name) {
            if let Some(id_mapping) = &storage.id_mapping {
                if let Some(record) = id_mapping.query(&VirtualId::new(req_virtual_id)) {
                    if record.item_type == PlaylistItemType::Catchup {
                        return Some(record.parent_virtual_id);
                    }
                }
            }
        }
    }
    let config = app_state.app_config.config.load();
    let target_path = get_target_storage_path(&config, target.name.as_str())?;
    let target_id_mapping_file = get_target_id_mapping_file(&target_path);
    if !target_id_mapping_file.exists() {
        return None;
    }
    let file_lock = app_state.app_config.file_locks.read_lock(&target_id_mapping_file).await;
    tokio::task::spawn_blocking(move || {
        let _guard = file_lock;
        let mut query = BPlusTreeQuery::<u32, VirtualIdRecord>::try_new(&target_id_mapping_file).ok()?;
        let record = query.query_zero_copy(&req_virtual_id).ok()??;
        if record.item_type == PlaylistItemType::Catchup {
            Some(record.parent_virtual_id)
        } else {
            None
        }
    })
    .await
    .ok()?
}

pub(in crate::api) async fn xtream_player_api_stream(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    app_state: &Arc<AppState>,
    api_req: &UserApiRequest,
    stream_req: ApiStreamRequest<'_>,
    user_target: Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)>,
    is_head: bool,
) -> impl IntoResponse + Send {
    xtream_player_api_stream_with_query(
        fingerprint,
        req_headers,
        app_state,
        api_req,
        stream_req,
        user_target,
        None,
        is_head,
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn xtream_player_api_stream_with_query(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    app_state: &Arc<AppState>,
    api_req: &UserApiRequest,
    stream_req: ApiStreamRequest<'_>,
    user_target: Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)>,
    raw_query: Option<&str>,
    is_head: bool,
) -> impl IntoResponse + Send {
    // if log::log_enabled!(log::Level::Debug) {
    //     debug!(
    //         "Stream request ctx={} user={} stream_id={} action_path={}",
    //         stream_req.context,
    //         sanitize_sensitive_info(stream_req.username),
    //         sanitize_sensitive_info(stream_req.stream_id),
    //         sanitize_sensitive_info(stream_req.action_path),
    //     );
    //     let message = format!("Client Request headers {req_headers:?}");
    //     debug!("{}", sanitize_sensitive_info(&message));
    //     let message = format!("Client Request headers {req_headers:?}");
    //     debug!("{}", sanitize_sensitive_info(&message));
    // }

    let auth_status = app_state.app_config.get_auth_error_status();
    let (user, target) = match user_target {
        None => {
            let Some((user, target)) =
                get_user_target_by_credentials(stream_req.username, stream_req.password, api_req, app_state)
            else {
                return auth_status.into_response();
            };
            (user, target)
        }
        Some((user, target)) => (user, target),
    };
    // Network access check only - permission check is done later with full stream info
    let user = match app_state.check_network_access(&user, fingerprint) {
        Ok(user) => user,
        Err(e) => return e.into_player_response(auth_status),
    };

    let _guard = app_state.app_config.file_locks.write_lock_str(&user.username).await;
    let mut stream_req = stream_req;
    let (action_stream_id, mut stream_ext) = separate_number_and_remainder(stream_req.stream_id);
    let is_hls_manifest_request = stream_ext == Some(HLS_EXT);

    let target_name = &target.name;
    if !target.has_output(TargetType::Xtream) {
        debug!("Target has no xtream codes playlist {target_name}");
        if is_hls_manifest_request {
            // Preserve plain auth-status behaviour for HLS manifest probes —
            // returning an HLS manifest body (even with 404) breaks auth-probes
            // and monitoring/observability that assert on the original 401/403.
            return auth_status.into_response();
        }
        return create_custom_video_stream_response(
            &app_state.provider_stream_ctx(),
            &fingerprint.addr,
            CustomVideoStreamType::ChannelUnavailable,
        )
        .into_response();
    }

    let mut req_virtual_id: u32 = try_result_bad_request!(action_stream_id.trim().parse());
    let mut resolved_target =
        classify_virtual_id(&app_state.app_config, &app_state.playlists, &target, VirtualId::new(req_virtual_id)).await;

    if resolved_target.group().is_none() {
        if let Some(parent_vid) = lookup_catchup_parent_virtual_id(app_state, &target, req_virtual_id).await {
            let parent_target =
                classify_virtual_id(&app_state.app_config, &app_state.playlists, &target, parent_vid).await;
            if parent_target.group().is_some() {
                resolved_target = parent_target;
            }
        }
    }

    let pli_res =
        xtream_get_item_for_stream_id(req_virtual_id, &app_state.app_config, &app_state.playlists, &target, None).await;
    let published_live = pli_res.as_ref().is_ok_and(|item| item.item_type.is_live());
    let mut pli = match pli_res {
        Ok(pli) => pli,
        Err(err) => match &resolved_target {
            ResolvedStreamTarget::Group(group) => member_to_xtream_item(group, 0),
            ResolvedStreamTarget::Member { group, index } => member_to_xtream_item(group, *index),
            ResolvedStreamTarget::Item => {
                // The id belongs to no playlist entry. A recording id may still answer;
                // `None` means no recording to serve, so the regular fallback below runs.
                if stream_req.context == ApiStreamContext::Movie
                    && req_virtual_id >= RECORDING_VOD_ID_BASE
                    && recording_vod_applies(app_state, &user, &target)
                {
                    if let Some(response) = serve_recording_vod(
                        fingerprint,
                        req_headers,
                        app_state,
                        &user,
                        &target,
                        req_virtual_id,
                        is_head,
                    )
                    .await
                    {
                        return response;
                    }
                }
                error!("Failed to read xtream item for stream id {req_virtual_id}: {err}");
                if is_hls_manifest_request {
                    return hls_custom_video_manifest_response(
                        app_state,
                        &user,
                        CustomVideoStreamType::ChannelUnavailable,
                        axum::http::StatusCode::NOT_FOUND,
                    )
                    .await;
                }
                return create_custom_video_stream_response(
                    &app_state.provider_stream_ctx(),
                    &fingerprint.addr,
                    CustomVideoStreamType::ChannelUnavailable,
                )
                .into_response();
            }
        },
    };

    // A switched-off channel stays off: no EPG replay movie may resurrect its catch-up.
    if stream_req.context == ApiStreamContext::Timeshift && timeshift_target_switched_off(&resolved_target, &pli) {
        return timeshift_unavailable_response(app_state, &user, is_hls_manifest_request).await;
    }

    let provider_action_path;
    if stream_req.context == ApiStreamContext::Timeshift {
        let movie = super::vod_catchup::resolve_timeshift_movie(
            app_state,
            &target,
            &user,
            published_live.then_some(&pli),
            &resolved_target,
            stream_req.action_path,
            stream_req.own_archive,
        )
        .await;
        // What a configured replay refuses stays refused, but its movie is nothing the player could show here.
        match movie.map(|movie| movie.filter(|_| stream_req.own_archive.is_none())) {
            Ok(Some(movie)) => {
                // Continue through normal movie admission and playback, without the live URL or suffix.
                pli = movie;
                req_virtual_id = pli.virtual_id.get();
                resolved_target =
                    classify_virtual_id(&app_state.app_config, &app_state.playlists, &target, pli.virtual_id).await;
                stream_req.context = ApiStreamContext::Movie;
                stream_req.action_path = "";
                stream_ext = None;
            }
            Ok(None) => {
                if let (Some(shift), Some((duration, start))) =
                    (user.epg_request_timeshift.as_deref(), stream_req.action_path.split_once('/'))
                {
                    provider_action_path =
                        format!("{duration}/{}", apply_timeshift(start, &parse_timeshift(Some(shift))));
                    stream_req.action_path = &provider_action_path;
                }
                // A single channel has no group selection behind it, so its positive
                // catch-up limit is checked here on the shifted start the provider
                // request uses. Group targets keep their per-member selection below.
                let start_path = stream_req.own_archive.unwrap_or(stream_req.action_path);
                if resolved_target.group().is_none() && timeshift_outside_catchup_limit(&pli, start_path) {
                    return timeshift_unavailable_response(app_state, &user, is_hls_manifest_request).await;
                }
            }
            Err(status) => return status.into_response(),
        }
    }
    let is_group = resolved_target.group().is_some();

    // The content filter judges the requested entry once: for a member VID the group's playlist entry, never the
    // member rows that timeshift candidates or member playback are built from.
    let content_allowed = if user.t_filter.is_none() {
        true
    } else {
        crate::api::api_utils::failover_group::content_filter_item_for_xtream(
            &resolved_target,
            &pli,
            &app_state.app_config,
            &app_state.playlists,
            &target,
            None,
        )
        .await
        .is_some_and(|item| user_allows_entry_filter(&user, item.as_ref()))
    };

    let candidates: Vec<XtreamPlaylistItem> =
        if stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
            if let Some(group) = resolved_target.group() {
                let start_ts = stream_req
                    .own_archive
                    .unwrap_or(stream_req.action_path)
                    .split_once('/')
                    .and_then(|(_, start)| crate::iptv::m3u::parse_xtream_bridge_start(start).ok())
                    .unwrap_or_else(|| chrono::Utc::now().timestamp());
                let order = archive_member_order(app_state, &target, group, start_ts, user.is_recording_proxy_user());
                if order.is_empty() {
                    return timeshift_unavailable_response(app_state, &user, is_hls_manifest_request).await;
                }
                order.into_iter().map(|idx| member_to_xtream_item(group, idx)).collect()
            } else {
                vec![pli]
            }
        } else {
            vec![pli]
        };

    let num_candidates = candidates.len();
    // Resolved once here: every candidate attempt and its failure cleanup use this identity.
    let identity = app_state.active_users.request_identity(&user.username, fingerprint, is_head).await;
    let mut last_response = None;
    for (cand_idx, cand_pli) in candidates.into_iter().enumerate() {
        let is_last = cand_idx + 1 == num_candidates;
        let mut pli = cand_pli;
        let virtual_id = pli.virtual_id;
        let input_option = if pli.item_type.is_video() {
            let owner = app_state.app_config.vod_catalogue_sources(&target.name).owner_of(&pli.input_name).cloned();
            let Some(owner) = owner else {
                if is_last {
                    return last_response.unwrap_or_else(|| axum::http::StatusCode::NOT_FOUND.into_response());
                }
                continue;
            };
            Some(owner)
        } else {
            app_state.app_config.get_input_by_name(&pli.input_name)
        };
        let client_stream_ext = input_option
            .as_deref()
            .map_or(stream_ext, |input| override_live_hls_extension(stream_req.context, input, stream_ext));
        // Resolve M3U timeshift once before the admission/output gates so HLS-ness checks
        // observe the resolved archive URL extension while preserving error precedence.
        let start_path = stream_req.own_archive.unwrap_or(stream_req.action_path);
        let m3u_timeshift_result = if stream_req.context == ApiStreamContext::Timeshift {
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
            if stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
                HlsEntryOutputScope::LiveCluster
            } else {
                HlsEntryOutputScope::ItemType(pli.item_type)
            };
        let output_allowed = content_allowed && user_allows_entry_output(&user, output_scope);
        if !output_allowed {
            if is_last {
                if is_hls_manifest_request {
                    return hls_custom_video_manifest_response(
                        app_state,
                        &user,
                        CustomVideoStreamType::ChannelUnavailable,
                        axum::http::StatusCode::NOT_FOUND,
                    )
                    .await;
                }
                return create_custom_video_stream_response(
                    &app_state.provider_stream_ctx(),
                    &fingerprint.addr,
                    CustomVideoStreamType::ChannelUnavailable,
                )
                .into_response();
            }
            continue;
        }

        let check_vid = resolved_target.group().map_or(virtual_id, |g| g.group_vid);
        if app_state.active_users.is_user_blocked_for_stream(&user.username, check_vid).await {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }

        let Some(input) = input_option else {
            if is_last {
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }
            continue;
        };

        if user.permission_denied(&app_state.app_config) {
            let stream_channel = create_stream_channel_with_type(target.id, &pli, pli.item_type);
            if is_hls_playback_request(effective_stream_ext, &pli) {
                return hls_admission_failure_manifest_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel,
                    pli.input_name.clone(),
                    req_headers,
                    ConnectFailureReason::UserAccountExpired,
                )
                .await;
            }
            return admission_failure_response(
                app_state,
                fingerprint,
                &user,
                stream_channel,
                pli.input_name.clone(),
                req_headers,
                ConnectFailureReason::UserAccountExpired,
            );
        }

        let m3u_timeshift = match m3u_timeshift_result {
            Ok(m) => m,
            Err(err) => {
                if is_last {
                    debug!("M3U Xtream timeshift rejected for stream {virtual_id}: {err}");
                    return axum::http::StatusCode::BAD_REQUEST.into_response();
                }
                continue;
            }
        };

        // TV channels and radio stations have no archive source: a
        // timeshift request for them stays unavailable instead of
        // silently serving the live stream.
        if stream_req.context == ApiStreamContext::Timeshift
            && (radio_station_id_for(&input, pli.override_source_url()).is_some()
                || tv_channel_id_for(&input, pli.override_source_url()).is_some())
        {
            return timeshift_unavailable_response(app_state, &user, is_hls_manifest_request).await;
        }

        if let Some(station_id) = radio_station_id_for(&input, pli.override_source_url()) {
            if is_head {
                return radio_head_response(app_state, &station_id, req_headers).await.into_response();
            }
            if !crate::api::api_utils::radio_station_request_valid(app_state, &input, &station_id).await {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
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
                return reentry_suppressed_response();
            }
            return radio_stream_response_guarded(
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
            .into_response();
        }

        if let Some(channel_id) = tv_channel_id_for(&input, pli.override_source_url()) {
            if is_head {
                return tv_entry_head_response(app_state, &channel_id, requested_extension == HLS_EXT)
                    .await
                    .into_response();
            }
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
                return reentry_suppressed_response();
            }
            let is_hls_request = requested_extension == HLS_EXT;
            return tv_stream_response_guarded(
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
            .into_response();
        }

        if pli.item_type.is_local() {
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
                return reentry_suppressed_response();
            }
            return local_stream_response_guarded(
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
            .into_response();
        }

        let (cluster, item_type) =
            if stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
                (XtreamCluster::Video, PlaylistItemType::Catchup)
            } else {
                (pli.xtream_cluster, pli.item_type)
            };

        let url_before_stalker = Arc::clone(&pli.url);
        if !is_group {
            pli.url = match resolve_initial_stalker_playback_url(
                app_state,
                &input,
                &user,
                pli.provider_id,
                pli.xtream_cluster,
                item_type,
                &pli.url,
            )
            .await
            {
                Ok(url) => url,
                Err(err) => {
                    error!(
                        "Failed to resolve initial Stalker playback URL: {}",
                        sanitize_sensitive_info(&err.to_string())
                    );
                    return axum::http::StatusCode::BAD_GATEWAY.into_response();
                }
            };
        }

        let requested_extension = if !has_m3u_timeshift && !is_group && !Arc::ptr_eq(&url_before_stalker, &pli.url) {
            resolve_xtream_playback_extension(client_stream_ext, &pli).unwrap_or_default()
        } else {
            requested_extension
        };
        let stream_ext = (!requested_extension.is_empty()).then_some(requested_extension.as_str());

        debug_if_enabled!(
            "ID chain for xtream endpoint: request_stream_id={} -> action_stream_id={action_stream_id} -> req_virtual_id={req_virtual_id} -> virtual_id={virtual_id}",
            stream_req.stream_id);
        // Derive the playback extension from get_query_path so session semantics match
        // the actual path it will route. Falls back to requested_extension when empty.
        #[allow(clippy::needless_borrow, clippy::borrow_deref_ref)]
        let (_, playback_ext) = get_query_path(stream_req.action_path, Some(&requested_extension), &pli, app_state);
        #[allow(clippy::needless_borrow, clippy::borrow_deref_ref)]
        let playback_ext: &str = if playback_ext.is_empty() { &requested_extension } else { &playback_ext };

        let session_vid = if is_group { req_virtual_id } else { virtual_id.get() };
        let session_key = if let Some(resolved) = m3u_timeshift.as_ref() {
            create_m3u_catchup_session_key(&identity, &user.username, session_vid, &resolved.discriminator)
        } else if item_type == PlaylistItemType::Catchup {
            create_catchup_session_key(&identity, &user.username, session_vid, stream_req.action_path)
        } else {
            create_playback_session_fingerprint_with_identity(
                &identity,
                fingerprint,
                &user.username,
                virtual_id.get(),
                item_type,
                Some(playback_ext),
            )
        };
        let eviction_reentry_guard = if item_type == PlaylistItemType::Catchup
            || !crate::api::api_utils::is_socket_bound_playback_session(item_type, Some(playback_ext))
        {
            crate::api::api_utils::EvictionReentryGuard::Session(&session_key)
        } else {
            crate::api::api_utils::EvictionReentryGuard::SocketPlayback { virtual_id }
        };
        let user_session = app_state.active_users.get_and_update_user_session(&user.username, &session_key).await;

        let session_url = if let Some(session) = &user_session {
            if session.permission == UserConnectionPermission::Exhausted {
                let stream_channel = create_stream_channel_with_type(target.id, &pli, item_type);
                if playback_ext == HLS_EXT {
                    return hls_admission_failure_manifest_response(
                        app_state,
                        fingerprint,
                        &user,
                        stream_channel,
                        session.provider.clone(),
                        req_headers,
                        ConnectFailureReason::UserConnectionsExhausted,
                    )
                    .await;
                }
                return admission_failure_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel,
                    session.provider.clone(),
                    req_headers,
                    ConnectFailureReason::UserConnectionsExhausted,
                );
            }

            if app_state.active_provider.is_over_limit(&session.provider) {
                let stream_channel = create_stream_channel_with_type(target.id, &pli, item_type);
                if playback_ext == HLS_EXT {
                    return hls_admission_failure_manifest_response(
                        app_state,
                        fingerprint,
                        &user,
                        stream_channel,
                        session.provider.clone(),
                        req_headers,
                        ConnectFailureReason::ProviderConnectionsExhausted,
                    )
                    .await;
                }
                return admission_failure_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel,
                    session.provider.clone(),
                    req_headers,
                    ConnectFailureReason::ProviderConnectionsExhausted,
                );
            }

            let stream_channel = create_stream_channel_with_type(target.id, &pli, item_type);

            if session.virtual_id == virtual_id.get()
                && is_seekable_media_request(cluster, req_headers, Some(playback_ext))
            {
                // partial request means we are in reverse proxy mode, seek happened
                let (input, stream_channel) =
                    crate::api::api_utils::sticky_playback_context(app_state, session, &input, stream_channel);
                return force_provider_stream_response(
                    fingerprint,
                    app_state,
                    session,
                    stream_channel,
                    api_utils::ForceStreamRequestContext {
                        is_head,
                        req_headers,
                        input: &input,
                        user: &user,
                        session_reservation_ttl_secs: get_session_reservation_ttl_secs(app_state, item_type),
                        content_representation:
                            crate::api::model::ProviderContentRepresentationMode::for_playback_extension(playback_ext),
                    },
                    None,
                )
                .await
                .into_response();
            }

            if m3u_timeshift.is_some() {
                pli.url.clone()
            } else {
                session.stream_url.clone()
            }
        } else {
            pli.url.clone()
        };

        // A group checks maintenance per member during selection; its representative input says nothing.
        if !is_group
            && !is_running_playback(user_session.as_ref())
            && blocks_new_playback(app_state, &input, &user, false)
        {
            let stream_channel = create_stream_channel_with_type(target.id, &pli, item_type);
            return maintenance_rejection_response(
                app_state,
                fingerprint,
                &user,
                stream_channel,
                &input,
                req_headers,
                playback_ext == HLS_EXT,
                is_head,
            )
            .await;
        }

        let playback_id = if crate::api::api_utils::should_redirect_playback(
            app_state,
            &input,
            &target,
            &user,
            item_type,
            pli.url.as_ref(),
            stream_ext,
        ) {
            None
        } else {
            crate::api::api_utils::effective_playback_id_for_user(
                &app_state.app_config.config.load(),
                &user,
                req_headers,
            )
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
            is_stream_share_enabled(item_type, &target),
            user_session.as_ref(),
            virtual_id.get(),
            session_url.as_ref(),
        );
        let may_free_join =
            evaluate_free_join(app_state, &user, connection_permission, is_stream_share_enabled(item_type, &target))
                .await;
        if connection_permission == UserConnectionPermission::Exhausted
            && !allow_exhausted_shared_reconnect
            && !may_free_join
        {
            if connection_admission.is_reentry_suppressed() {
                return reentry_suppressed_response();
            }
            let stream_channel = create_stream_channel_with_type(target.id, &pli, item_type);
            if playback_ext == HLS_EXT {
                return hls_admission_failure_manifest_response(
                    app_state,
                    fingerprint,
                    &user,
                    stream_channel,
                    input.name.clone(),
                    req_headers,
                    ConnectFailureReason::UserConnectionsExhausted,
                )
                .await;
            }
            return admission_failure_response(
                app_state,
                fingerprint,
                &user,
                stream_channel,
                input.name.clone(),
                req_headers,
                ConnectFailureReason::UserConnectionsExhausted,
            );
        }

        let context = stream_req.context;

        let redirect_params = RedirectParams {
            item: &pli,
            provider_id: pli.get_provider_id(),
            cluster,
            target_type: TargetType::Xtream,
            target: &target,
            input: &input,
            user: &user,
            stream_ext,
            req_context: context,
            action_path: stream_req.action_path,
            client_ip: &fingerprint.client_ip,
            provider_allocation_id: None,
        };
        if let Some(response) = redirect_response(app_state, &redirect_params).await {
            return response.into_response();
        }

        #[allow(clippy::needless_borrow)]
        let (query_path, _extension) =
            get_query_path(stream_req.action_path, Some(&requested_extension), &pli, app_state);

        let Some(stream_url) = get_xtream_player_api_stream_url(&input, stream_req.context, &query_path, &session_url)
        else {
            if is_last {
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }
            continue;
        };

        let is_session_request = is_session_based_playback(item_type, Some(playback_ext));
        // Reverse proxy mode — only route genuine HLS into the HLS handler, not DASH
        if is_session_request && playback_ext == shared::defaults::HLS_EXT {
            let Some(stream_context) = HlsEntryStreamContext::from_playlist_item(&pli) else {
                error!("HLS input stream identity missing for virtual_id={}; refresh target playlist", pli.virtual_id);
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            let original_hls_entry_path = build_virtual_hls_entry_path(&target, &input, &user, pli.virtual_id.get());
            let archive_reference = m3u_archive_epg_reference_ts(stream_url.as_ref())
                .or_else(|| m3u_archive_epg_reference_ts(pli.url.as_ref()))
                .or_else(|| m3u_catchup_epg_reference_from_session_token(&session_key));
            return handle_hls_stream_request(HlsStreamRequest {
                fingerprint,
                app_state,
                user: &user,
                target: &target,
                user_session: user_session.as_ref(),
                session_token_hint: Some(session_key.as_str()),
                hls_url: &stream_url,
                archive_reference,
                stream_context,
                input: &input,
                req_headers,
                connection_permission,
                connection_kind: connection_admission.kind(),
                original_hls_entry_path: &original_hls_entry_path,
                stage: HlsRequestStage::Entry,
                entry_identity: Some(&identity),
                is_head,
            })
            .await
            .into_response();
        }

        let archive_reference = m3u_archive_epg_reference_ts(stream_url.as_ref())
            .or_else(|| m3u_archive_epg_reference_ts(pli.url.as_ref()))
            .or_else(|| m3u_catchup_epg_reference_from_session_token(&session_key));
        let mut stream_channel =
            create_stream_channel_with_type(target.id, &pli, item_type).with_epg_reference_ts(archive_reference);
        if let Some(group) = resolved_target.group() {
            stream_channel.group_virtual_id = Some(group.group_vid.get());
        }

        let pinned_provider =
            user_session.as_ref().filter(|_| item_type.requires_provider_affinity()).map(|session| &session.provider);

        let is_live = stream_req.context != ApiStreamContext::Timeshift && pli.item_type != PlaylistItemType::Catchup;
        let bound_prefer = user_session
            .as_ref()
            .and_then(|session| session.member_binding.as_ref())
            .filter(|b| resolved_target.group().is_some_and(|g| b.group_vid == g.group_vid.get()))
            .map(|b| b.member_index);
        let source = resolve_playback_source(&resolved_target, is_live, &input, &stream_url, bound_prefer);

        let dedicated = is_dedicated_requested(raw_query);
        let outcome = stream_response(
            fingerprint,
            app_state,
            session_key.as_str(),
            Some(request_class),
            stream_channel,
            source,
            pinned_provider,
            req_headers,
            &target,
            &user,
            connection_permission,
            connection_kind,
            allow_exhausted_shared_reconnect,
            grace_mode,
            may_free_join,
            dedicated,
            is_head,
        )
        .await;

        if outcome.is_success() || is_last {
            return outcome.into_response();
        }

        // A failed HEAD probe stays read-only: no binding, no failure handling.
        if !is_head {
            handle_stream_failure_for_group(
                app_state,
                &user.username,
                session_key.as_str(),
                outcome.failure_class,
                resolved_target.group().map(|g| &**g),
                pli.virtual_id,
            )
            .await;
            app_state.active_users.rebind_identity(&user.username, fingerprint, &identity).await;
        }
        last_response = Some(outcome.into_response());
    }

    last_response.unwrap_or_else(|| axum::http::StatusCode::BAD_REQUEST.into_response())
}

pub(crate) fn get_query_path_with_sources(
    action_path: &str,
    stream_ext: Option<&str>,
    pli: &XtreamPlaylistItem,
    sources: &tuliprox_core::model::SourcesConfig,
) -> (String, String) {
    let discard_extension = pli.item_type.is_live()
        && sources
            .get_input_by_name(&pli.input_name)
            .as_ref()
            .is_some_and(|i| i.has_flag(ConfigInputFlags::XtreamLiveStreamWithoutExtension));

    let extension: String = if discard_extension {
        String::new()
    } else if let Some(ext) = stream_ext {
        ext.into()
    } else {
        extract_extension_from_url(&pli.url).map_or_else(String::new, ToString::to_string)
    };

    let provider_id = pli.provider_id.to_string();

    let query_path = if action_path.is_empty() {
        concat_string!(&provider_id, &extension)
    } else {
        let path = trim_slash(action_path);
        concat_string!(path.as_ref(), "/", &provider_id, &extension)
    };
    (query_path, extension)
}

pub(crate) fn get_query_path(
    action_path: &str,
    stream_ext: Option<&str>,
    pli: &XtreamPlaylistItem,
    app_state: &Arc<AppState>,
) -> (String, String) {
    let sources = app_state.app_config.sources.load();
    get_query_path_with_sources(action_path, stream_ext, pli, sources.as_ref())
}

fn resolve_effective_playback_extension(
    has_m3u_timeshift: bool,
    stream_ext: Option<&str>,
    pli: &XtreamPlaylistItem,
) -> Option<String> {
    if has_m3u_timeshift {
        extract_extension_from_url(&pli.url).map(ToString::to_string)
    } else {
        resolve_xtream_playback_extension(stream_ext, pli)
    }
}

// Catalogue defaults are for clients, not upstream paths. Keep the provider's spelling
// and leave a bare request bare when the movie has no known suffix.
fn resolve_xtream_playback_extension(stream_ext: Option<&str>, pli: &XtreamPlaylistItem) -> Option<String> {
    let requested_extension = stream_ext.filter(|ext| !ext.is_empty()).map(ToString::to_string);
    let canonical_extension = pli
        .get_container_extension()
        .filter(|ext| !ext.is_empty())
        .map(|ext| concat_string!(".", ext.as_ref()))
        .or_else(|| extract_extension_from_url(&pli.url).map(ToString::to_string));

    if pli.item_type.is_live() {
        requested_extension.or(canonical_extension)
    } else {
        canonical_extension.or(requested_extension)
    }
}

// M3U timeshift must use the resolved archive URL instead of reconstructing an Xtream URL.
fn resolve_m3u_xtream_timeshift(
    input: &ConfigInput,
    item: &XtreamPlaylistItem,
    action_path: &str,
) -> Result<Option<ResolvedM3uCatchup>, TuliproxError> {
    if !input.input_type.is_m3u() {
        return Ok(None);
    }
    let (duration, start) = action_path.split_once('/').ok_or_else(|| {
        TuliproxError::ApiXtream("M3U Xtream timeshift requires action_path in 'duration/start' form".to_string())
    })?;
    let props = item
        .additional_properties
        .as_ref()
        .ok_or_else(|| TuliproxError::ApiXtream("M3U Xtream timeshift item has no stream properties".to_string()))?;
    let StreamProperties::Live(live) = props else {
        return Err(TuliproxError::ApiXtream("M3U Xtream timeshift requires a live stream".to_string()));
    };
    let catchup = live
        .catchup
        .as_ref()
        .ok_or_else(|| TuliproxError::ApiXtream("M3U Xtream timeshift item has no catch-up metadata".to_string()))?;
    let resolved_source = resolve_effective_source_url(&item.url, input)?;
    let mut effective_catchup = Cow::Borrowed(catchup);
    apply_generated_archive_provider_template(input, resolved_source.as_ref(), &mut effective_catchup);
    let resolved =
        resolve_xtream_m3u_catchup_url(resolved_source.as_ref(), effective_catchup.as_ref(), start, duration)?;
    Ok(Some(resolved))
}

/// Whether the resolved M3U archive address is an HLS playlist. The template renders
/// from stored data alone, so this needs no request to the provider.
pub(crate) fn m3u_timeshift_resolves_to_hls(input: &ConfigInput, item: &XtreamPlaylistItem, action_path: &str) -> bool {
    matches!(resolve_m3u_xtream_timeshift(input, item, action_path), Ok(Some(resolved))
        if extract_extension_from_url(&resolved.url).is_some_and(|ext| ext.eq_ignore_ascii_case(".m3u8")))
}

// Advertise M3U archives only when the timeshift bridge supports their template.
pub(crate) fn props_support_archive(
    app_state: &Arc<AppState>,
    input_name: &Arc<str>,
    url: &str,
    props: Option<&StreamProperties>,
) -> bool {
    let Some(StreamProperties::Live(live)) = props else {
        return false;
    };
    if live.tv_archive.unwrap_or(0) <= 0 && live.catchup.is_none() {
        return false;
    }
    let Some(input) = app_state.app_config.get_input_by_name(input_name) else {
        return false;
    };
    if input.input_type.is_m3u() {
        let Some(catchup) = live.catchup.as_ref() else {
            return false;
        };
        match input.resolve_url(url) {
            Ok(resolved) => is_xtream_m3u_catchup_supported(resolved.as_ref(), catchup),
            Err(_) => false,
        }
    } else {
        true
    }
}

fn single_item_supports_archive(app_state: &Arc<AppState>, pli: &XtreamPlaylistItem) -> bool {
    props_support_archive(app_state, &pli.input_name, &pli.url, pli.additional_properties.as_ref())
}

fn member_supports_archive(app_state: &Arc<AppState>, member: &GroupMember) -> bool {
    props_support_archive(app_state, &member.input_name, &member.url, member.additional_properties.as_ref())
}

pub(crate) fn clear_explorer_catchup(item: &mut UiPlaylistItem) {
    if let Some(meta) = item.explorer_meta.as_mut() {
        meta.has_catchup = false;
        meta.catchup_days = None;
    }
}

/// Explorer row of the Xtream target listing. Catch-up shows only when the Xtream output
/// can serve the archive, like in the catch-up table. A failover group shows the archive
/// of its playable members, as the catch-up table advertises it.
pub(crate) fn target_explorer_item(
    app_state: &Arc<AppState>,
    classified: &ResolvedStreamTarget,
    item: XtreamPlaylistItem,
) -> UiPlaylistItem {
    let group_days = classified.group().map(|_| catchup_archive_days(app_state, classified, &item));
    let supported = group_days.is_none() && single_item_supports_archive(app_state, &item);
    let mut ui_item = UiPlaylistItem::from_xtream(item, true);
    match group_days {
        Some(Some(days)) => {
            if let Some(meta) = ui_item.explorer_meta.as_mut() {
                meta.has_catchup = true;
                meta.catchup_days = Some(days);
            }
        }
        Some(None) => clear_explorer_catchup(&mut ui_item),
        None if !supported => clear_explorer_catchup(&mut ui_item),
        None => {}
    }
    ui_item
}

/// Archive window, in days, that the catch-up table advertises for a channel
/// whose archive has no known duration. Advertisement only: playback of such
/// a channel is not capped at this window.
const DEFAULT_CATCHUP_ARCHIVE_DAYS: u32 = 1;

/// Archive duration in days that the catch-up table advertises for a channel.
///
/// `None` when no member can play the archive. A failover group advertises the longest
/// archive among its playable members, as recorded in the group member records.
fn catchup_archive_days(
    app_state: &Arc<AppState>,
    classified: &ResolvedStreamTarget,
    pli: &XtreamPlaylistItem,
) -> Option<u32> {
    if let Some(group) = classified.group() {
        group
            .members
            .iter()
            .filter(|member| member_supports_archive(app_state, member))
            .filter_map(|member| member.archive.as_ref())
            .map(
                |archive| {
                    if archive.duration_days == 0 {
                        DEFAULT_CATCHUP_ARCHIVE_DAYS
                    } else {
                        archive.duration_days
                    }
                },
            )
            .max()
    } else if single_item_supports_archive(app_state, pli) {
        Some(archive_info(pli.additional_properties.as_ref(), "").1.unwrap_or(DEFAULT_CATCHUP_ARCHIVE_DAYS))
    } else {
        None
    }
}

async fn pli_supports_archive(app_state: &Arc<AppState>, target: &ConfigTarget, pli: &XtreamPlaylistItem) -> bool {
    let classified = classify_virtual_id(&app_state.app_config, &app_state.playlists, target, pli.virtual_id).await;
    if let Some(group) = classified.group() {
        group.members.iter().any(|m| member_supports_archive(app_state, m))
    } else {
        single_item_supports_archive(app_state, pli)
    }
}

/// Whether the resolved item carries an explicit catch-up switch-off.
fn timeshift_target_switched_off(classified: &ResolvedStreamTarget, pli: &XtreamPlaylistItem) -> bool {
    let switched_off =
        matches!(&pli.additional_properties, Some(StreamProperties::Live(live)) if live.is_catchup_switched_off());
    if !switched_off {
        return false;
    }
    match classified.group() {
        Some(group) => group.members.iter().all(|member| {
            member.archive.is_none()
                && !matches!(&member.additional_properties, Some(StreamProperties::Live(live)) if live.has_catchup())
        }),
        None => true,
    }
}

/// Whether a single-channel timeshift start is older than the item's positive
/// catch-up limit. Without a limit the provider stays authoritative, as before.
fn timeshift_outside_catchup_limit(item: &XtreamPlaylistItem, action_path: &str) -> bool {
    let Some(StreamProperties::Live(live)) = &item.additional_properties else {
        return false;
    };
    let Some(limit) = live.catchup_limit.filter(|limit| *limit > 0) else {
        return false;
    };
    let Some(start_ts) =
        action_path.split_once('/').and_then(|(_, start)| crate::iptv::m3u::parse_xtream_bridge_start(start).ok())
    else {
        return false;
    };
    let earliest = chrono::Utc::now().timestamp().saturating_sub(i64::from(limit).saturating_mul(86_400));
    start_ts < earliest
}

async fn timeshift_unavailable_response(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    is_hls_manifest_request: bool,
) -> axum::response::Response {
    if is_hls_manifest_request {
        return crate::api::model::hls_switched_off_manifest_response(app_state, user).await;
    }
    axum::http::StatusCode::NOT_FOUND.into_response()
}

fn is_hls_playback_request(stream_ext: Option<&str>, pli: &XtreamPlaylistItem) -> bool {
    resolve_xtream_playback_extension(stream_ext, pli).as_deref() == Some(HLS_EXT)
}

/// Rewrites a live Xtream `.m3u8` request to `.ts` when the input has the
/// `disable_hls_streaming` option enabled. Returns the borrowed/static
/// extension string and performs no allocation.
fn override_live_hls_extension<'a>(
    context: ApiStreamContext,
    input: &ConfigInput,
    stream_ext: Option<&'a str>,
) -> Option<&'a str> {
    if input.has_flag(ConfigInputFlags::DisableHlsStreaming)
        && input.input_type.is_xtream()
        && matches!(context, ApiStreamContext::Live | ApiStreamContext::LiveAlt)
        && stream_ext == Some(HLS_EXT)
    {
        Some(TS_EXT)
    } else {
        stream_ext
    }
}

fn recording_input_matches(expected_input: Option<&ConfigInput>, actual_input_name: &str) -> bool {
    expected_input.is_none_or(|input| input.name.as_ref() == actual_input_name)
}

#[allow(clippy::too_many_lines)]
// Used by webui
pub(in crate::api) async fn xtream_player_api_stream_with_token(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    app_state: &Arc<AppState>,
    target_id: u16,
    stream_req: ApiStreamRequest<'_>,
    is_head: bool,
) -> impl IntoResponse + Send {
    let Some(target) = app_state.app_config.get_target_by_id(target_id) else {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    };
    xtream_player_api_stream_with_resolved_target(
        fingerprint,
        req_headers,
        app_state,
        target,
        InternalPlaybackSource::WebUi,
        stream_req,
        None,
        false,
        None,
        is_head,
    )
    .await
    .into_response()
}

pub(in crate::api) enum InternalPlaybackSource {
    WebUi,
    Recording(Arc<ConfigInput>),
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(in crate::api) async fn xtream_player_api_stream_with_resolved_target(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    app_state: &Arc<AppState>,
    target: Arc<ConfigTarget>,
    source: InternalPlaybackSource,
    stream_req: ApiStreamRequest<'_>,
    provider_allocation_id: Option<u64>,
    join_shared: bool,
    priority: Option<i8>,
    is_head: bool,
) -> impl IntoResponse + Send {
    if stream_req.access_token
        && !verify_access_token(
            stream_req.password,
            &app_state.app_config.access_token_secret,
            crate::auth::scope::INTERNAL_PLAYER,
        )
    {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }

    {
        let target_name = &target.name;
        if !target.has_output(TargetType::Xtream) {
            debug!("Target has no xtream output {target_name}");
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }
        let (action_stream_id, stream_ext) = separate_number_and_remainder(stream_req.stream_id);
        let req_virtual_id: u32 = try_result_bad_request!(action_stream_id.trim().parse());
        let resolved_target =
            classify_virtual_id(&app_state.app_config, &app_state.playlists, &target, VirtualId::new(req_virtual_id))
                .await;
        let is_group = resolved_target.group().is_some();

        let pli_res = xtream_get_item_for_stream_id(
            req_virtual_id,
            &app_state.app_config,
            &app_state.playlists,
            &target,
            Some(stream_req.context.cluster()),
        )
        .await;
        let mut pli = match pli_res {
            Ok(pli) => pli,
            Err(err) => match &resolved_target {
                ResolvedStreamTarget::Group(group) => member_to_xtream_item(group, 0),
                ResolvedStreamTarget::Member { group, index } => member_to_xtream_item(group, *index),
                ResolvedStreamTarget::Item => {
                    debug!("Failed to read xtream item for stream id {req_virtual_id}: {err}");
                    return axum::http::StatusCode::BAD_REQUEST.into_response();
                }
            },
        };
        let virtual_id = pli.virtual_id;
        let (is_recording, expected_input) = match source {
            InternalPlaybackSource::WebUi => (false, None),
            InternalPlaybackSource::Recording(input) => (true, Some(input)),
        };
        if !recording_input_matches(expected_input.as_deref(), pli.input_name.as_ref()) {
            // A recording of a group channel may have reserved the slot of another member.
            let Some((group, index)) = expected_input.as_deref().and_then(|input| {
                resolved_target.group().and_then(|group| Some((group, group.member_on(&input.name)?)))
            }) else {
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            };
            pli = member_to_xtream_item(group, index);
        }
        let input_option = expected_input.or_else(|| app_state.app_config.get_input_by_name(&pli.input_name));
        let stream_ext = input_option
            .as_deref()
            .map_or(stream_ext, |input| override_live_hls_extension(stream_req.context, input, stream_ext));
        let input = try_option_bad_request!(
            input_option,
            true,
            format!(
                "Can't find input {} for target {target_name}, context {}, stream_id {}",
                pli.input_name, stream_req.context, pli.virtual_id
            )
        );

        // The token stream route has no action path from which to resolve an M3U archive.
        if stream_req.context == ApiStreamContext::Timeshift && input.input_type.is_m3u() {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }

        // TV channels and radio stations have no archive source: a
        // timeshift request for them stays unavailable instead of
        // silently serving the live stream.
        if stream_req.context == ApiStreamContext::Timeshift
            && (radio_station_id_for(&input, pli.override_source_url()).is_some()
                || tv_channel_id_for(&input, pli.override_source_url()).is_some())
        {
            return axum::http::StatusCode::BAD_REQUEST.into_response();
        }

        let mut user = if is_recording {
            crate::api::api_utils::create_recording_proxy_user(app_state)
        } else {
            create_api_proxy_user(app_state)
        };
        if let Some(p) = priority {
            user.priority = p;
        }

        if let Some(station_id) = radio_station_id_for(&input, pli.override_source_url()) {
            // A HEAD probe answers from the registry only; resolving here
            // would record a binding for a request that takes no slot.
            let playback_session_token = if is_head {
                None
            } else {
                let identity = app_state.active_users.resolve_identity(&user.username, fingerprint).await;
                Some(create_session_fingerprint_with_identity(
                    &identity,
                    fingerprint,
                    &user.username,
                    virtual_id.get(),
                    false,
                ))
            };
            return radio_stream_response_guarded(
                fingerprint,
                app_state,
                pli.to_stream_channel(target.id),
                &station_id,
                req_headers,
                &input,
                &target,
                &user,
                shared::model::UserConnectionPermission::Allowed,
                crate::api::model::ConnectionKind::Normal,
                playback_session_token.as_deref(),
                None,
                None,
                None,
                is_head,
            )
            .await
            .into_response();
        }

        if let Some(channel_id) = tv_channel_id_for(&input, pli.override_source_url()) {
            // A HEAD probe answers with headers only; resolving here would
            // record a binding for a request that activates no viewer.
            let playback_session_token = if is_head {
                None
            } else {
                let identity = app_state.active_users.resolve_identity(&user.username, fingerprint).await;
                Some(create_session_fingerprint_with_identity(
                    &identity,
                    fingerprint,
                    &user.username,
                    virtual_id.get(),
                    false,
                ))
            };
            let is_hls_request = stream_ext == Some(HLS_EXT);
            return tv_stream_response_guarded(
                fingerprint,
                app_state,
                pli.to_stream_channel(target.id),
                &channel_id,
                req_headers,
                &input,
                &target,
                &user,
                shared::model::UserConnectionPermission::Allowed,
                crate::api::model::ConnectionKind::Normal,
                playback_session_token.as_deref(),
                None,
                None,
                None,
                is_hls_request,
                is_head,
            )
            .await
            .into_response();
        }

        if pli.item_type.is_local() {
            let identity = app_state.active_users.request_identity(&user.username, fingerprint, is_head).await;
            let playback_session_token = create_session_fingerprint_with_identity(
                &identity,
                fingerprint,
                &user.username,
                virtual_id.get(),
                false,
            );
            return local_stream_response(
                fingerprint,
                app_state,
                pli.to_stream_channel(target.id),
                req_headers,
                &input,
                &target,
                &user,
                UserConnectionPermission::Allowed,
                crate::api::model::ConnectionKind::Normal,
                Some(playback_session_token.as_str()),
                None,
                true,
            )
            .await
            .into_response();
        }

        // Timeshift playback counts as catch-up, like the public route: the
        // channel and session keep the catch-up type instead of the live item.
        let effective_item_type =
            if stream_req.context == ApiStreamContext::Timeshift || pli.item_type == PlaylistItemType::Catchup {
                PlaylistItemType::Catchup
            } else {
                pli.item_type
            };

        if !is_group {
            let resolution_item_type = effective_item_type;
            pli.url = match resolve_initial_stalker_playback_url(
                app_state,
                &input,
                &user,
                pli.provider_id,
                pli.xtream_cluster,
                resolution_item_type,
                &pli.url,
            )
            .await
            {
                Ok(url) => url,
                Err(err) => {
                    error!(
                        "Failed to resolve initial Stalker playback URL: {}",
                        sanitize_sensitive_info(&err.to_string())
                    );
                    return axum::http::StatusCode::BAD_GATEWAY.into_response();
                }
            };
        }

        let requested_extension = resolve_xtream_playback_extension(stream_ext, &pli);

        let (query_path, playback_ext) =
            get_query_path(stream_req.action_path, requested_extension.as_deref(), &pli, app_state);
        let playback_ext: Option<&str> =
            if playback_ext.is_empty() { requested_extension.as_deref() } else { Some(&*playback_ext) };

        let is_session_request = is_session_based_playback(pli.item_type, playback_ext);
        let session_vid = if is_group { req_virtual_id } else { virtual_id.get() };
        let identity = app_state.active_users.request_identity(&user.username, fingerprint, is_head).await;
        let session_key = if effective_item_type == PlaylistItemType::Catchup {
            create_catchup_session_key(&identity, &user.username, session_vid, stream_req.action_path)
        } else {
            create_playback_session_fingerprint_with_identity(
                &identity,
                fingerprint,
                &user.username,
                session_vid,
                effective_item_type,
                playback_ext,
            )
        };

        // TODO how should we use fixed provider for hls in multi provider config?

        // Reverse proxy mode — only route genuine HLS into the HLS handler, not DASH
        if is_session_request && playback_ext == Some(shared::defaults::HLS_EXT) {
            if let Some(allocation_id) = provider_allocation_id {
                app_state.active_provider.complete_release(allocation_id);
            }
            let Some(stream_context) = HlsEntryStreamContext::from_playlist_item(&pli) else {
                error!("HLS input stream identity missing for virtual_id={virtual_id}; refresh target playlist");
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            let original_hls_entry_path = build_virtual_hls_entry_path(&target, &input, &user, virtual_id.get());
            return handle_hls_stream_request(HlsStreamRequest {
                fingerprint,
                app_state,
                user: &user,
                target: &target,
                user_session: None,
                session_token_hint: Some(session_key.as_str()),
                hls_url: &pli.url,
                archive_reference: m3u_archive_epg_reference_ts(pli.url.as_ref()),
                stream_context,
                input: &input,
                req_headers,
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                original_hls_entry_path: &original_hls_entry_path,
                stage: HlsRequestStage::Entry,
                entry_identity: Some(&identity),
                is_head,
            })
            .await
            .into_response();
        }

        let stream_url = try_option_bad_request!(
            get_xtream_player_api_stream_url(&input, stream_req.context, &query_path, &pli.url),
            true,
            format!(
                "Can't find stream url for target {target_name}, context {}, stream_id {}",
                stream_req.context, virtual_id
            )
        );

        trace_if_enabled!("Streaming stream request from {}", sanitize_sensitive_info(&stream_url));
        let preacquired_provider_handle = if let Some(allocation_id) = provider_allocation_id {
            let Some(handle) = app_state.active_provider.claim_download_connection(allocation_id, &input.name) else {
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            Some(tuliprox_session::ManagedProviderHandle::new(Arc::clone(&app_state.active_provider), handle))
        } else {
            None
        };
        let mut stream_channel = create_stream_channel_with_type(target.id, &pli, effective_item_type);
        if let Some(group) = resolved_target.group() {
            stream_channel.group_virtual_id = Some(group.group_vid.get());
        }
        let is_live = stream_req.context != ApiStreamContext::Timeshift && pli.item_type != PlaylistItemType::Catchup;
        let source = resolve_playback_source(&resolved_target, is_live, &input, &stream_url, None);

        let outcome = stream_response_with_provider_handle(ProviderStreamRequest {
            fingerprint,
            app_state,
            session_token: session_key.as_str(),
            request_class: None,
            stream_channel,
            source,
            pinned_provider: None,
            req_headers,
            target: &target,
            user: &user,
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: crate::api::model::ConnectionKind::Normal,
            allow_exhausted_shared_reconnect: false,
            grace_mode: None,
            preacquired_provider_handle,
            join_shared,
            is_free_join: false,
            dedicated: false,
            is_head,
        })
        .await;

        // A failed HEAD probe stays read-only: no binding, no failure handling.
        if !outcome.is_success() && !is_head {
            handle_stream_failure_for_group(
                app_state,
                &user.username,
                session_key.as_str(),
                outcome.failure_class,
                resolved_target.group().map(|g| &**g),
                pli.virtual_id,
            )
            .await;
        }

        outcome.into_response()
    }
}

async fn xtream_player_api_resource(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    api_req: &UserApiRequest,
    app_state: &Arc<AppState>,
    resource_req: ApiStreamRequest<'_>,
) -> impl IntoResponse {
    let auth_status = app_state.app_config.get_auth_error_status();
    let Some((user, target)) =
        get_user_target_by_credentials(resource_req.username, resource_req.password, api_req, app_state)
    else {
        return auth_status.into_response();
    };
    let user = match app_state.check_permission_and_network_access(&user, fingerprint) {
        Ok(user) => user,
        Err(e) => return e.into_player_response(auth_status),
    };
    let target_name = &target.name;
    if !target.has_output(TargetType::Xtream) {
        debug!("Target has no xtream output {target_name}");
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    let req_virtual_id: u32 = try_result_bad_request!(resource_req.stream_id.trim().parse());
    let resource = resource_req.action_path.trim();
    let pli = try_result_bad_request!(
        xtream_get_item_for_stream_id(req_virtual_id, &app_state.app_config, &app_state.playlists, &target, None).await,
        true,
        format!("Failed to read xtream item for stream id {req_virtual_id}")
    );

    if !user.allows_item_type(pli.item_type)
        || !(user.t_filter.is_none() || user.allows_content(&shared::model::PlaylistItem::from(&pli)))
    {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    if !shared::model::is_resource_field_name(resource) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    let stream_url = pli.resolve_resource_url(resource);

    match stream_url {
        None => axum::http::StatusCode::NOT_FOUND.into_response(),
        Some(url) => {
            if user.proxy.is_redirect(pli.item_type) || target.is_force_redirect(pli.item_type) {
                let input = app_state.app_config.get_input_by_member_name(&pli.input_name);
                let redirect_url = api_utils::resolve_redirect_location(input.as_deref(), &url);
                match redirect_url {
                    Ok(redirect_url) => {
                        let item = RedirectSigningItem {
                            input_name: &pli.input_name,
                            provider_id: pli.get_provider_id(),
                            virtual_id: pli.virtual_id.get(),
                            username: &user.username,
                            client_ip: &fingerprint.client_ip,
                        };
                        resource_redirect_or_proxy(
                            app_state,
                            redirect_url.as_ref(),
                            req_headers,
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
                trace_if_enabled!("Resource request to {}", sanitize_sensitive_info(&url));
                // The response narrows the input to the resource origin itself; passing the input of
                // the item keeps that decision in one place.
                let input = app_state.app_config.get_input_by_name(&pli.input_name);
                resource_proxy_response(app_state, &url, req_headers, input.as_deref()).await
            }
        }
    }
}

macro_rules! create_xtream_player_api_stream {
    ($fn_name:ident, $context:expr) => {
        async fn $fn_name(
            fingerprint: Fingerprint,
            req_headers: HeaderMap,
            axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
            axum::extract::Path((username, password, stream_id)): axum::extract::Path<(String, String, String)>,
            axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
            axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
            method: axum::http::Method,
        ) -> impl IntoResponse + Send {
            xtream_player_api_stream_with_query(
                &fingerprint,
                &req_headers,
                &app_state,
                &api_req,
                ApiStreamRequest::from($context, &username, &password, &stream_id, ""),
                None,
                raw_query.as_deref(),
                method == axum::http::Method::HEAD,
            )
            .await
            .into_response()
        }
    };
}

macro_rules! create_xtream_player_api_resource {
    ($fn_name:ident, $context:expr) => {
        async fn $fn_name(
            fingerprint: Fingerprint,
            axum::extract::Path((username, password, stream_id, resource)): axum::extract::Path<(
                String,
                String,
                String,
                String,
            )>,
            axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
            axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
            req_headers: HeaderMap,
        ) -> impl IntoResponse {
            xtream_player_api_resource(
                &fingerprint,
                &req_headers,
                &api_req,
                &app_state,
                ApiStreamRequest::from($context, &username, &password, &stream_id, &resource),
            )
            .await
            .into_response()
        }
    };
}

create_xtream_player_api_stream!(xtream_player_api_live_stream, ApiStreamContext::Live);
create_xtream_player_api_stream!(xtream_player_api_live_stream_alt, ApiStreamContext::LiveAlt);
create_xtream_player_api_stream!(xtream_player_api_series_stream, ApiStreamContext::Series);
create_xtream_player_api_stream!(xtream_player_api_movie_stream, ApiStreamContext::Movie);

create_xtream_player_api_resource!(xtream_player_api_live_resource, ApiStreamContext::Live);
create_xtream_player_api_resource!(xtream_player_api_series_resource, ApiStreamContext::Series);
create_xtream_player_api_resource!(xtream_player_api_movie_resource, ApiStreamContext::Movie);

fn empty_stream_info_response(cluster: XtreamCluster) -> axum::response::Response {
    match cluster {
        XtreamCluster::Video => try_unwrap_body!(empty_json_response_as_object()),
        XtreamCluster::Live | XtreamCluster::Series => try_unwrap_body!(empty_json_response_as_array()),
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
struct XtreamApiTimeShiftRequest {
    username: String,
    password: String,
    duration: String,
    start: String,
    stream_id: String,
}

async fn xtream_player_api_timeshift_stream(
    fingerprint: Fingerprint,
    method: axum::http::Method,
    req_headers: HeaderMap,
    axum::extract::Path(timeshift_request): axum::extract::Path<XtreamApiTimeShiftRequest>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    UserApiRequestQueryOrBody(query_req): UserApiRequestQueryOrBody,
) -> impl IntoResponse + Send {
    let path_req = UserApiRequest {
        username: timeshift_request.username,
        password: timeshift_request.password,
        duration: timeshift_request.duration,
        start: timeshift_request.start,
        stream_id: timeshift_request.stream_id,
        ..UserApiRequest::default()
    };
    let api_req = UserApiRequest::merge_prefer_primary(&path_req, &query_req);
    let action_path = format!("{}/{}", api_req.duration, api_req.start);

    xtream_player_api_stream(
        &fingerprint,
        &req_headers,
        &app_state,
        &api_req,
        ApiStreamRequest::from(
            ApiStreamContext::Timeshift,
            &api_req.username,
            &api_req.password,
            &api_req.stream_id,
            &action_path,
        ),
        None,
        method == axum::http::Method::HEAD,
    )
    .await
    .into_response()
}

async fn xtream_player_api_timeshift_query_stream(
    fingerprint: Fingerprint,
    method: axum::http::Method,
    req_headers: HeaderMap,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    UserApiRequestQueryOrBody(api_req): UserApiRequestQueryOrBody,
) -> impl IntoResponse + Send {
    if api_req.username.is_empty()
        || api_req.password.is_empty()
        || api_req.stream.is_empty()
        || api_req.duration.is_empty()
        || api_req.start.is_empty()
    {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    let action_path = format!("{}/{}", api_req.duration, api_req.start);

    xtream_player_api_stream(
        &fingerprint,
        &req_headers,
        &app_state,
        &api_req,
        ApiStreamRequest::from(
            ApiStreamContext::Timeshift,
            &api_req.username,
            &api_req.password,
            &api_req.stream,
            &action_path,
        ),
        None,
        method == axum::http::Method::HEAD,
    )
    .await
    .into_response()
}

/// The input to ask for the details of `pli` and the address, or `None` when it must not be asked.
fn provider_info_source(
    app_state: &AppState,
    target: &ConfigTarget,
    pli: &XtreamPlaylistItem,
    cluster: XtreamCluster,
) -> Option<(Arc<ConfigInput>, String)> {
    if pli.provider_id == 0 {
        return None;
    }
    if cluster == XtreamCluster::Video
        && app_state.app_config.vod_catalogue_sources(&target.name).owner_of(&pli.input_name).is_none()
    {
        return None;
    }
    let input = app_state.app_config.get_input_by_name(&pli.input_name)?;
    if app_state.maintenance.is_in_maintenance(&input.name) {
        return None;
    }
    let info_url = xtream::get_xtream_player_api_info_url(&input, cluster, pli.provider_id)?;
    Some((input, info_url))
}

/// Loads missing movie details into the M3U playlist of a target. A failure keeps the stored movie.
pub(in crate::api) async fn load_m3u_vod_info_from_provider(
    app_state: &AppState,
    target: &ConfigTarget,
    pli: &XtreamPlaylistItem,
) {
    let Some((input, info_url)) = provider_info_source(app_state, target, pli, XtreamCluster::Video) else { return };
    let snapshot = app_state.http_clients.proxy_manager.snapshot();
    let Ok(route) = snapshot.route_for_account(&input, None) else { return };
    if let Err(err) = xtream::load_m3u_vod_info(
        route.client(),
        &snapshot,
        &app_state.app_config,
        &app_state.playlists,
        &input,
        target,
        pli,
        &info_url,
    )
    .await
    {
        debug!("Failed to load movie details: {}", sanitize_sensitive_info(&err.to_string()));
    }
}

/// Fetches stream info from the provider and answers it like the stream-info response.
/// `None` means no provider fetch applies (no provider id, no or maintained input, no info
/// URL, or a failed fetch); the caller then answers from the stored item. Visibility is
/// checked by the caller before this is called.
pub(in crate::api) async fn load_stream_info_from_provider(
    app_state: &AppState,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    pli: &XtreamPlaylistItem,
    cluster: XtreamCluster,
    client_ip: &str,
) -> Option<axum::response::Response> {
    let (input, info_url) = provider_info_source(app_state, target, pli, cluster)?;
    // redirect is only possible for live streams
    if user.proxy == ProxyType::Redirect && cluster == XtreamCluster::Live {
        return Some(match api_utils::resolve_redirect_location(Some(&input), &info_url) {
            Ok(redirect_url) => {
                let item = RedirectSigningItem {
                    input_name: &pli.input_name,
                    provider_id: pli.get_provider_id(),
                    virtual_id: pli.virtual_id.get(),
                    username: &user.username,
                    client_ip,
                };
                match item.sign_without_template(&input, redirect_url.as_ref()) {
                    Ok(signed_url) => redirect(signed_url.as_str()).into_response(),
                    Err(status) => status.into_response(),
                }
            }
            Err(err) => {
                error!("Failed to resolve redirect url: {}", sanitize_sensitive_info(&err.to_string()));
                axum::http::StatusCode::BAD_REQUEST.into_response()
            }
        });
    }
    // fetch info from the upstream provider
    let snapshot = app_state.http_clients.proxy_manager.snapshot();
    let Ok(route) = snapshot.route_for_account(&input, None) else {
        return Some(axum::http::StatusCode::BAD_GATEWAY.into_response());
    };
    let content = xtream::get_xtream_stream_info(
        route.client(),
        Some(&snapshot),
        &app_state.app_config,
        &app_state.playlists,
        user,
        &input,
        target,
        pli,
        info_url.as_str(),
        cluster,
    )
    .await
    .ok()?;
    Some(try_unwrap_body!(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
        .body(axum::body::Body::from(content))))
}

#[allow(clippy::too_many_lines)]
pub async fn xtream_get_stream_info_response(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    stream_id: &str,
    cluster: XtreamCluster,
    client_ip: &str,
) -> impl IntoResponse + Send {
    if !user.allows_cluster(cluster) {
        return match cluster {
            XtreamCluster::Video => try_unwrap_body!(empty_json_response_as_object()),
            XtreamCluster::Live | XtreamCluster::Series => try_unwrap_body!(empty_json_response_as_array()),
        };
    }

    let virtual_id: u32 = match FromStr::from_str(stream_id) {
        Ok(id) => id,
        Err(_) => return try_unwrap_body!(empty_json_response_as_object()),
    };

    let Ok(pli) =
        xtream_get_item_for_stream_id(virtual_id, &app_state.app_config, &app_state.playlists, target, Some(cluster))
            .await
    else {
        // A recording published under this id answers when no playlist item does. Only
        // the reserved id range is consulted, so provider movie ids keep their path.
        if cluster == XtreamCluster::Video
            && virtual_id >= RECORDING_VOD_ID_BASE
            && recording_vod_applies(app_state, user, target)
        {
            let visibility = AppRecordingVisibility::new(app_state);
            if let Some(entry) = visible_recording_by_vod_id(app_state, user, virtual_id, &visibility).await {
                match target.get_xtream_output() {
                    Some(xtream_output) => {
                        let options = xtream_mapping_option_from_target_options(
                            target,
                            xtream_output,
                            &app_state.app_config,
                            user,
                            app_state.get_encrypt_secret(),
                        );
                        match options.and_then(|options| recording_vod_info(&entry, &options)) {
                            Ok(content) => {
                                return try_unwrap_body!(axum::response::Response::builder()
                                    .status(axum::http::StatusCode::OK)
                                    .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
                                    .body(axum::body::Body::from(content)));
                            }
                            Err(err) => error!("Failed to build recording VOD info for {}: {err}", entry.uuid),
                        }
                    }
                    None => error!("Target {} has no xtream output for recording VOD info", target.name),
                }
            }
        }
        return empty_stream_info_response(cluster);
    };

    // Content filter: hidden items expose no metadata either
    if !(user.t_filter.is_none() || user.allows_content(&shared::model::PlaylistItem::from(&pli))) {
        return empty_stream_info_response(cluster);
    }

    let input = app_state.app_config.get_input_by_name(&pli.input_name);
    let member_input = if cluster == XtreamCluster::Video {
        let owner = app_state.app_config.vod_catalogue_sources(&target.name).owner_of(&pli.input_name).cloned();
        let Some(owner) = owner else { return empty_stream_info_response(cluster) };
        Some(owner)
    } else {
        app_state.app_config.get_input_by_member_name(&pli.input_name)
    };
    let configured_container_extension = member_input.as_deref().and_then(ConfigInput::default_container_extension);
    let is_media_server = input.as_ref().is_some_and(|i| i.is_media_server_with_plugins(&app_state.plugins));
    // handle local items, media server, and items with embedded details
    // (e.g. M3U-synthesized SeriesInfo carrying seasons/episodes).
    if pli.item_type.is_local() || is_media_server || pli.has_details() {
        let Some(xtream_output) = target.get_xtream_output() else {
            return empty_stream_info_response(cluster);
        };

        let encrypt_secret = app_state.get_encrypt_secret();
        let options = match xtream_mapping_option_from_target_options(
            target,
            xtream_output,
            &app_state.app_config,
            user,
            encrypt_secret,
        ) {
            Ok(options) => options,
            Err(err) => {
                error!("{err}");
                return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        prepare_xtream_resource_hosts(&pli, &options).await;
        return axum::Json(pli.to_info_document(&options)).into_response();
    }

    // handle upstream provider; an input in maintenance answers from the fallback below
    if let Some(response) = load_stream_info_from_provider(app_state, user, target, &pli, cluster, client_ip).await {
        return response;
    }

    // fallback with basic info
    match cluster {
        XtreamCluster::Video => {
            let content = create_vod_info_from_item(&pli, configured_container_extension);
            try_unwrap_body!(axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
                .body(axum::body::Body::from(content)))
        }
        XtreamCluster::Live | XtreamCluster::Series => {
            try_unwrap_body!(empty_json_response_as_array())
        }
    }
}

async fn xtream_get_short_epg(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    stream_id: &str,
    limit: u32,
    client_ip: &str,
) -> impl IntoResponse + Send {
    if !user.allows_cluster(XtreamCluster::Live) {
        return axum::Json(json!(ShortEpgResultDto::default())).into_response();
    }

    let target_name = &target.name;
    if target.has_output(TargetType::Xtream) {
        let virtual_id: u32 = match FromStr::from_str(stream_id.trim()) {
            Ok(id) => id,
            Err(_) => return get_empty_epg_response().into_response(),
        };

        if let Ok(pli) =
            xtream_get_item_for_stream_id(virtual_id, &app_state.app_config, &app_state.playlists, target, None).await
        {
            // Content filter: hidden items expose no EPG either
            if !(user.t_filter.is_none() || user.allows_content(&shared::model::PlaylistItem::from(&pli))) {
                return axum::Json(json!(ShortEpgResultDto::default())).into_response();
            }
            if let Some(response) =
                try_serve_local_epg(app_state, user, target, &pli, virtual_id, stream_id, limit, None).await
            {
                return response;
            }
            if pli.provider_id > 0 {
                if let Some(input) = app_state.contactable_input(&pli.input_name) {
                    if let Some(action_url) =
                        xtream::get_xtream_player_api_action_url(&input, crate::model::XC_ACTION_GET_SHORT_EPG)
                    {
                        let mut info_url =
                            format!("{action_url}&{}={}", crate::model::XC_TAG_STREAM_ID, pli.provider_id);
                        if limit > 0 {
                            info_url = format!("{info_url}&limit={limit}");
                        }
                        if user.proxy.is_redirect(pli.item_type) || target.is_force_redirect(pli.item_type) {
                            return match api_utils::resolve_redirect_location(Some(&input), &info_url) {
                                Ok(redirect_url) => {
                                    let item = RedirectSigningItem {
                                        input_name: &pli.input_name,
                                        provider_id: pli.get_provider_id(),
                                        virtual_id: pli.virtual_id.get(),
                                        username: &user.username,
                                        client_ip,
                                    };
                                    match item.sign_without_template(&input, redirect_url.as_ref()) {
                                        Ok(signed_url) => redirect(signed_url.as_str()).into_response(),
                                        Err(status) => status.into_response(),
                                    }
                                }
                                Err(err) => {
                                    error!(
                                        "Failed to resolve redirect url: {}",
                                        sanitize_sensitive_info(&err.to_string())
                                    );
                                    axum::http::StatusCode::BAD_REQUEST.into_response()
                                }
                            };
                        }

                        let snapshot = app_state.http_clients.proxy_manager.snapshot();
                        let Ok(input_source) = InputSource::for_request_url_in(&input, info_url, Some(&snapshot))
                        else {
                            return axum::http::StatusCode::BAD_GATEWAY.into_response();
                        };
                        let Some(route) = input_source.proxy_route() else {
                            return axum::http::StatusCode::BAD_GATEWAY.into_response();
                        };
                        return match request::download_text_content(
                            &app_state.app_config,
                            &route.clients.default,
                            &input_source,
                            None,
                            None,
                            false,
                        )
                        .await
                        {
                            Ok((content, _)) => (
                                axum::http::StatusCode::OK,
                                [(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())],
                                content,
                            )
                                .into_response(),
                            Err(err) => {
                                error!("Failed to download epg {}", sanitize_sensitive_info(&err.to_string()));
                                axum::Json(json!(ShortEpgResultDto::default())).into_response()
                            }
                        };
                    }
                }
            }
        }
    }
    warn!("Can't find short epg with id: {target_name}/{stream_id}");
    axum::Json(json!(ShortEpgResultDto::default())).into_response()
}

pub(super) fn should_check_category_streams(
    app_config: &AppConfig,
    target_name: &str,
    cluster: XtreamCluster,
    user: &ProxyUserCredentials,
) -> bool {
    user.t_filter.is_some()
        || (cluster == XtreamCluster::Video && app_config.vod_catalogue_sources(target_name).hides_any())
}

/// The tag of one category list. Take it before the first read of the category file or the streams.
///
/// The video categories with an appended recording entry depend on recording state outside these files and get
/// no tag.
async fn category_list_etag(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    request: &ListRequest<'_>,
    (action, cluster): (&str, XtreamCluster),
    category_id: Option<u32>,
    check_streams: bool,
) -> Option<String> {
    if cluster == XtreamCluster::Video && recording_vod_applies(app_state, user, target) {
        return None;
    }
    let storage = xtream_get_storage_path(&app_state.app_config.config.load(), &target.name)?;
    let category_file = get_collection_path(&storage, xtream_cluster_category_collection(cluster));
    let mut files = vec![category_file.clone()];
    files.extend(list_etag::bouquet_files(&app_state.app_config, &user.username, TargetType::Xtream, cluster));
    files.extend(list_etag::category_order_file(&app_state.app_config, &user.username, TargetType::Xtream));
    if check_streams {
        files.extend(list_etag::database_files(&xtream_get_file_path(&storage, cluster)));
    }
    let proxy = user.proxy.to_string();
    let ctx = list_etag::ListFingerprint {
        proxy: &proxy,
        endpoint: "xtream-categories",
        action,
        target: &target.name,
        username: &user.username,
        password: &user.password,
        category_id: category_id.filter(|id| *id > 0),
        content_type: "",
        output: "",
        sampled_extensions: 0,
    };
    list_etag::fingerprint(request, &ctx, &files, &category_file).await
}

fn category_action_cluster(action: &str) -> Option<XtreamCluster> {
    match action {
        crate::model::XC_ACTION_GET_LIVE_CATEGORIES => Some(XtreamCluster::Live),
        crate::model::XC_ACTION_GET_VOD_CATEGORIES => Some(XtreamCluster::Video),
        crate::model::XC_ACTION_GET_SERIES_CATEGORIES => Some(XtreamCluster::Series),
        _ => None,
    }
}

async fn xtream_player_api_handle_content_action(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    action: &str,
    category_id: Option<u32>,
    user: &ProxyUserCredentials,
    request: &ListRequest<'_>,
) -> Option<impl IntoResponse> {
    // we dont handle other actions
    let cluster = category_action_cluster(action)?;
    if !user.allows_cluster(cluster) {
        return Some(api_utils::empty_json_list_response().into_response());
    }
    let config = app_state.app_config.config.load();
    let target_name = target.name.as_str();
    let check_streams = should_check_category_streams(&app_state.app_config, target_name, cluster, user);
    let etag =
        category_list_etag(app_state, target, user, request, (action, cluster), category_id, check_streams).await;
    if let Some(etag) = etag.as_deref().filter(|etag| request.is_unchanged(etag)) {
        return Some(list_etag::not_modified_response(etag, Some("application/json"), None).into_response());
    }
    let _category_view = if check_streams {
        let Some(storage) = crate::repository::xtream_get_storage_path(&config, target_name) else {
            return Some(api_utils::empty_json_list_response().into_response());
        };
        let path = crate::repository::xtream_category_view_lock_path(&storage);
        Some(app_state.app_config.file_locks.read_lock(&path).await)
    } else {
        None
    };
    // The collision check reads the provider categories before any user filter:
    // whether the provider owns the reserved recording id must not depend on which
    // categories this particular user is allowed to see.
    let (mut categories, provider_owns_recording_category) =
        match xtream_read_playlist_categories(&app_state.app_config, target_name, cluster).await {
            Ok(content) => {
                let bouquet_filter =
                    user_get_bouquet_filter(&app_state.app_config, &user.username, TargetType::Xtream, cluster).await;
                let requested_category_id = category_id.filter(|&cid| cid > 0);
                match serde_json::from_str::<Vec<XtreamCategoryEntry>>(&content) {
                    Ok(mut categories) => {
                        let provider_owns_recording_category = provider_publishes_reserved_vod_category(&categories);
                        if requested_category_id.is_some() || bouquet_filter.is_some() {
                            categories.retain(|category| {
                                requested_category_id.is_none_or(|cid| category.category_id.parse::<u32>() == Ok(cid))
                                    && bouquet_filter
                                        .as_ref()
                                        .is_none_or(|filter| filter.allows(&category.category_name))
                            });
                        }
                        if check_streams && !categories.is_empty() {
                            let ids = categories
                                .iter()
                                .filter_map(|c| c.category_id.parse().ok())
                                .collect::<std::collections::HashSet<_>>();
                            if let Some(visible) = crate::repository::xtream_visible_category_ids(
                                &app_state.app_config,
                                target,
                                cluster,
                                user,
                                ids,
                            )
                            .await
                            {
                                categories
                                    .retain(|c| c.category_id.parse::<u32>().is_ok_and(|id| visible.contains(&id)));
                            } else if cluster == XtreamCluster::Video {
                                categories.clear(); // No published movie database.
                            }
                        }
                        (categories, provider_owns_recording_category)
                    }
                    Err(err) => {
                        error!("Failed to parse {cluster} categories for target '{target_name}': {err}");
                        (Vec::new(), false)
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), false),
            Err(err) => {
                error!("Failed to read {cluster} categories for target '{target_name}': {err}");
                (Vec::new(), false)
            }
        };

    if categories.len() > 1 {
        if let Some(order) =
            user_get_category_order(&app_state.app_config, &user.username, TargetType::Xtream, cluster).await
        {
            order.sort_by_name(&mut categories, |category| category.category_name.as_str());
        }
    }

    // Appended after the filters and the user order: the recording category is reserved
    // for the synthetic entries, and a provider category carrying the same id wins.
    if cluster == XtreamCluster::Video
        && !provider_owns_recording_category
        && recording_vod_applies(app_state, user, target)
    {
        categories.push(XtreamCategoryEntry {
            category_id: RECORDINGS_VOD_CATEGORY_ID.to_string(),
            category_name: shared::model::xtream_const::RECORDINGS_VOD_CATEGORY_NAME.to_string(),
            parent_id: 0,
        });
    }
    if categories.is_empty() {
        return Some(api_utils::empty_json_list_response().into_response());
    }
    let mut response = axum::Json(categories).into_response();
    if let Some(current) = etag.as_deref() {
        list_etag::insert_list_headers(response.headers_mut(), current);
    }
    Some(response)
}

/// Whether a provider category list contains the reserved recording category ID.
///
/// Invariant: the provider always wins. If the provider already publishes a
/// category with the reserved id, synthetic recordings yield to it — in the
/// category list and in the stream listing alike, judged on the same unfiltered
/// list.
fn provider_publishes_reserved_vod_category(categories: &[XtreamCategoryEntry]) -> bool {
    categories.iter().any(|category| category.category_id.parse::<u32>() == Ok(RECORDINGS_VOD_CATEGORY_ID))
}

/// The same collision check for a caller that has not read the categories yet.
///
/// A category file that cannot be read or parsed answers `false`: without a
/// provider category the reserved id is free.
async fn target_vod_categories_contain_reserved_id(app_config: &AppConfig, target_name: &str) -> bool {
    let Ok(content) = xtream_read_playlist_categories(app_config, target_name, XtreamCluster::Video).await else {
        return false;
    };
    let Ok(categories) = serde_json::from_str::<Vec<XtreamCategoryEntry>>(&content) else {
        return false;
    };
    provider_publishes_reserved_vod_category(&categories)
}

#[allow(clippy::too_many_arguments)]
async fn try_serve_local_epg(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    pli: &XtreamPlaylistItem,
    requested_vid: u32,
    stream_id: &str,
    limit: u32,
    classified: Option<&ResolvedStreamTarget>,
) -> Option<axum::response::Response> {
    let vod_channel = pli.epg_channel_id.as_ref().and_then(|id| target.vod_catchup_channel(id));
    if let Some(channel_id) = pli.epg_channel_id.as_ref() {
        let config = app_state.app_config.config.load();
        if let Some(epg_path) = get_epg_path_for_target_by_type(&config, target, TargetType::Xtream) {
            if file_exists_async(&epg_path).await {
                let switched_off = match classified {
                    Some(resolved) => timeshift_target_switched_off(resolved, pli),
                    None => matches!(
                        &pli.additional_properties,
                        Some(StreamProperties::Live(live)) if live.is_catchup_switched_off()
                    ),
                };
                let archive = match vod_channel {
                    Some(mut channel) if !switched_off => {
                        if let Some(StreamProperties::Live(live)) = &pli.additional_properties {
                            channel.days = live.effective_replay_days(channel.days);
                        }
                        LocalGuideArchive::Vod { channel, requested_vid, short: classified.is_none() }
                    }
                    _ => match classified {
                        Some(resolved) => {
                            LocalGuideArchive::ProviderTable(catchup_archive_days(app_state, resolved, pli))
                        }
                        None => LocalGuideArchive::ProviderShort(pli_supports_archive(app_state, target, pli).await),
                    },
                };
                return Some(
                    serve_local_epg(
                        app_state,
                        &epg_path,
                        user,
                        target,
                        channel_id,
                        &stream_id.intern(),
                        limit,
                        archive,
                    )
                    .await,
                );
            }
        }
    }
    vod_channel.map(|_| axum::Json(json!(ShortEpgResultDto::default())).into_response())
}

#[allow(clippy::too_many_lines)]
async fn xtream_get_catchup_response(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    stream_id: &str,
    start_time: &str,
    end_time: &str,
    limit: u32,
) -> impl IntoResponse + Send {
    if !user.allows_cluster(XtreamCluster::Live) {
        return axum::Json(json!(ShortEpgResultDto::default())).into_response();
    }

    let req_virtual_id: u32 = if let Ok(id) = stream_id.parse::<u32>() {
        id
    } else {
        return axum::Json(json!(ShortEpgResultDto::default())).into_response();
    };

    let mut pli = try_result_bad_request!(
        xtream_get_item_for_stream_id(
            req_virtual_id,
            &app_state.app_config,
            &app_state.playlists,
            target,
            Some(XtreamCluster::Live)
        )
        .await
    );

    let classified = classify_virtual_id(&app_state.app_config, &app_state.playlists, target, pli.virtual_id).await;
    let group_parent_vid = classified.group().map(|g| g.group_vid);
    // Content filter: hidden items expose no catch-up table either, so a
    // plan-tier-restricted user cannot probe hidden channels via catchup.
    let content_allowed = if user.t_filter.is_none() {
        true
    } else {
        crate::api::api_utils::failover_group::content_filter_item_for_xtream(
            &classified,
            &pli,
            &app_state.app_config,
            &app_state.playlists,
            target,
            None,
        )
        .await
        .is_some_and(|item| user_allows_entry_filter(user, item.as_ref()))
    };

    if !content_allowed {
        return axum::Json(json!(ShortEpgResultDto::default())).into_response();
    }

    if timeshift_target_switched_off(&classified, &pli) {
        return axum::Json(json!(ShortEpgResultDto::default())).into_response();
    }

    // Prefer the local EPG. Only channels without VOD catchup may ask the provider when it is absent.
    if let Some(response) =
        try_serve_local_epg(app_state, user, target, &pli, req_virtual_id, stream_id, limit, Some(&classified)).await
    {
        return response;
    }
    if let Some(group) = classified.group() {
        let start_ts = if start_time.is_empty() {
            chrono::Utc::now().timestamp()
        } else {
            crate::iptv::m3u::parse_xtream_bridge_start(start_time).unwrap_or_else(|_| chrono::Utc::now().timestamp())
        };
        let order = archive_member_order(app_state, target, group, start_ts, user.is_recording_proxy_user());
        if let Some(&best_idx) = order.first() {
            pli = member_to_xtream_item(group, best_idx);
        }
    }

    let input = try_option_bad_request!(app_state.app_config.get_input_by_name(&pli.input_name));

    let mut info_url = try_option_bad_request!(xtream::get_xtream_player_api_action_url(
        &input,
        crate::model::XC_ACTION_GET_CATCHUP_TABLE
    )
    .map(|action_url| format!("{action_url}&{}={}", crate::model::XC_TAG_STREAM_ID, pli.provider_id)));

    if !start_time.is_empty() && !end_time.is_empty() {
        let epg_timeshift = parse_timeshift(user.epg_request_timeshift.as_deref());
        let start = apply_timeshift(start_time, &epg_timeshift);
        let end = apply_timeshift(end_time, &epg_timeshift);
        if !start.is_empty() && !end.is_empty() {
            let _ = write!(info_url, "&start={start}&end={end}");
        }
    }

    let snapshot = app_state.http_clients.proxy_manager.snapshot();
    let input_source = try_result_bad_request!(InputSource::for_request_url_in(&input, info_url, Some(&snapshot)));
    let Some(route) = input_source.proxy_route() else {
        return axum::http::StatusCode::BAD_GATEWAY.into_response();
    };
    let content = try_result_bad_request!(
        xtream::get_xtream_stream_info_content(&app_state.app_config, &route.clients.default, &input_source, false,)
            .await
    );

    let mut doc: Map<String, Value> = try_result_bad_request!(serde_json::from_str(&content));
    let epg_listings =
        try_option_bad_request!(doc.get_mut(crate::model::XC_TAG_EPG_LISTINGS).and_then(Value::as_array_mut));

    // Collect data and generate UUIDs without holding the lock.
    let mut tasks = Vec::new();
    let pli_uuid_str = pli.get_uuid().to_string();

    for (idx, epg_list_item) in epg_listings.iter().enumerate() {
        if let Some(cp_id) =
            epg_list_item.get(crate::model::XC_TAG_ID).and_then(Value::as_str).and_then(|id| id.parse::<u32>().ok())
        {
            let uuid = generate_provider_playlist_uuid(&pli_uuid_str, &cp_id.to_string(), pli.item_type);
            tasks.push((idx, uuid, cp_id));
        }
    }

    let config = &app_state.app_config.config.load();
    let target_path = try_option_bad_request!(get_target_storage_path(config, target.name.as_str()));

    let mut mapping_results = Vec::with_capacity(tasks.len());
    let mut in_memory_updates = Vec::new();

    if !tasks.is_empty() {
        {
            let Ok((mut target_id_mapping, file_lock)) =
                get_target_id_mapping(&app_state.app_config, &target_path, target.use_memory_cache).await
            else {
                return internal_server_error!();
            };

            let parent_vid = group_parent_vid.unwrap_or_else(|| VirtualId::new(pli.provider_id));

            for (idx, uuid, cp_id) in tasks {
                let virtual_id =
                    target_id_mapping.get_and_update_virtual_id(&uuid, cp_id, PlaylistItemType::Catchup, parent_vid);

                mapping_results.push((idx, virtual_id));

                if target.use_memory_cache {
                    in_memory_updates.push(VirtualIdRecord::new(
                        cp_id,
                        virtual_id,
                        PlaylistItemType::Catchup,
                        parent_vid,
                        uuid,
                    ));
                }
            }

            if let Err(err) = target_id_mapping.persist() {
                error!("Failed to write catchup id mapping {err}");
                return axum::http::StatusCode::BAD_REQUEST.into_response();
            }

            // Lock is released here immediately after persist()
            drop(file_lock);
        }
    }

    // Apply the new virtual IDs back to the JSON document
    for (idx, v_id) in mapping_results {
        if let Some(item) = epg_listings.get_mut(idx).and_then(Value::as_object_mut) {
            item.insert(crate::model::XC_TAG_ID.to_string(), Value::String(v_id.to_string()));
        }
    }

    if target.use_memory_cache && !in_memory_updates.is_empty() {
        app_state.playlists.update_target_id_mapping(target, in_memory_updates).await;
    }

    serde_json::to_string(&doc).map_or_else(
        |_| axum::http::StatusCode::BAD_REQUEST.into_response(),
        |result| {
            try_unwrap_body!(axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
                .body(result))
        },
    )
}

macro_rules! skip_json_response_if_flag_set {
    ($flag:expr, $stmt:expr) => {
        if $flag {
            return api_utils::empty_json_list_response().into_response();
        }
        return $stmt.into_response();
    };
}

macro_rules! skip_flag_optional {
    ($flag:expr, $stmt:expr) => {
        if $flag {
            None
        } else {
            Some($stmt)
        }
    };
}

#[cfg(test)]
async fn xtream_player_api(
    fingerprint: &Fingerprint,
    api_req: UserApiRequest,
    app_state: &Arc<AppState>,
) -> impl IntoResponse + Send {
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, None);
    xtream_player_api_inner(fingerprint, api_req, app_state, &request).await
}

#[allow(clippy::too_many_lines)]
async fn xtream_player_api_inner(
    fingerprint: &Fingerprint,
    api_req: UserApiRequest,
    app_state: &Arc<AppState>,
    request: &ListRequest<'_>,
) -> impl IntoResponse + Send {
    api_req.log_sanitized("xtream_player_api");
    let auth_status = app_state.app_config.get_auth_error_status();
    let Some((user, target)) = get_user_target(&api_req, app_state) else {
        return auth_status.into_response();
    };
    let user = match app_state.check_network_access(&user, fingerprint) {
        Ok(user) => user,
        Err(e) => return e.into_player_response(auth_status),
    };
    if !target.has_output(TargetType::Xtream) {
        return account_info_response(&user, &target, app_state).await;
    }

    let action = api_req.action.trim();
    if action.is_empty() {
        return account_info_response(&user, &target, app_state).await;
    }

    if user.permission_denied(&app_state.app_config) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }

    // Process specific playlist actions
    let skipped = app_state.app_config.skipped_playlist_clusters(&target.name);
    let skip_vod_input = skipped.contains(ClusterFlags::Vod);
    let vod_cluster_blocked = !user.allows_cluster(XtreamCluster::Video);
    let skip_live = skipped.contains(ClusterFlags::Live) || !user.allows_cluster(XtreamCluster::Live);
    let skip_vod = skip_vod_input || vod_cluster_blocked;
    let skip_series = skipped.contains(ClusterFlags::Series) || !user.allows_cluster(XtreamCluster::Series);

    match action {
        crate::model::XC_ACTION_GET_ACCOUNT_INFO => {
            return account_info_response(&user, &target, app_state).await;
        }
        crate::model::XC_ACTION_GET_SERIES_INFO => {
            skip_json_response_if_flag_set!(
                skip_series,
                xtream_get_stream_info_response(
                    app_state,
                    &user,
                    &target,
                    api_req.series_id.trim(),
                    XtreamCluster::Series,
                    &fingerprint.client_ip
                )
                .await
            );
        }
        crate::model::XC_ACTION_GET_VOD_INFO => {
            let is_recording_vod = api_req.vod_id.trim().parse::<u32>().is_ok_and(|id| id >= RECORDING_VOD_ID_BASE)
                && recording_vod_applies(app_state, &user, &target);
            let skip_vod_info = vod_cluster_blocked || (skip_vod_input && !is_recording_vod);
            skip_json_response_if_flag_set!(
                skip_vod_info,
                xtream_get_stream_info_response(
                    app_state,
                    &user,
                    &target,
                    api_req.vod_id.trim(),
                    XtreamCluster::Video,
                    &fingerprint.client_ip,
                )
                .await
            );
        }
        crate::model::XC_ACTION_GET_EPG | crate::model::XC_ACTION_GET_SHORT_EPG => {
            return xtream_get_short_epg(
                app_state,
                &user,
                &target,
                api_req.stream_id.trim(),
                api_req.get_limit(),
                &fingerprint.client_ip,
            )
            .await
            .into_response();
        }
        crate::model::XC_ACTION_GET_CATCHUP_TABLE => {
            skip_json_response_if_flag_set!(
                skip_live,
                xtream_get_catchup_response(
                    app_state,
                    &user,
                    &target,
                    api_req.stream_id.trim(),
                    api_req.start.trim(),
                    api_req.end.trim(),
                    api_req.get_limit()
                )
                .await
            );
        }
        _ => {}
    }

    let category_id = api_req.category_id.trim().parse::<u32>().ok();
    // Handle general content actions
    if let Some(response) =
        xtream_player_api_handle_content_action(app_state, &target, action, category_id, &user, request).await
    {
        return response.into_response();
    }

    // Recordings are only gathered for the VOD listing, and only behind the gate. The
    // gate is cheap; it compares fields and reads no recording state.
    let recordings_listed = action == crate::model::XC_ACTION_GET_VOD_STREAMS
        && (category_id.is_none() || category_id == Some(RECORDINGS_VOD_CATEGORY_ID))
        && recording_vod_applies(app_state, &user, &target);
    let mut recording_vod_documents = if recordings_listed {
        let documents = recording_vod_documents(app_state, &user, &target).await.unwrap_or_else(|err| {
            error!("Failed to build recording VOD entries for target {}: {err}", target.name);
            Vec::new()
        });
        if !documents.is_empty() && target_vod_categories_contain_reserved_id(&app_state.app_config, &target.name).await
        {
            None
        } else {
            Some(documents)
        }
    } else {
        None
    };

    // A category that only holds recordings is answered without scanning the playlist.
    if category_id == Some(RECORDINGS_VOD_CATEGORY_ID) {
        if let Some(documents) = recording_vod_documents.take() {
            let empty_base = stream::empty::<Result<(String, bool), TuliproxError>>();
            return xtream_json_entries_response(xtream_create_content_stream(AppendRecordingVod::new(
                empty_base, documents,
            )));
        }
    }

    // Fingerprint before the playlist is opened. A live listing with VOD
    // replay depends on the guide and the clock, video and series listings
    // from the memory cache can change through metadata resolve without
    // the publication lock, and a listing with recordings depends on
    // recording state: all three get no tag.
    let stream_cluster = match action {
        crate::model::XC_ACTION_GET_LIVE_STREAMS if !skip_live => Some(XtreamCluster::Live),
        crate::model::XC_ACTION_GET_VOD_STREAMS if !skip_vod => Some(XtreamCluster::Video),
        crate::model::XC_ACTION_GET_SERIES if !skip_series => Some(XtreamCluster::Series),
        _ => None,
    };
    let replay_listing = stream_cluster == Some(XtreamCluster::Live)
        && target.vod_catchup_channels().is_some()
        && user.allows_cluster(XtreamCluster::Video);
    let has_recordings = recording_vod_documents.as_ref().is_some_and(|documents| !documents.is_empty());
    if let (Some(cluster), Some(tags)) = (stream_cluster, request.delta_tags()) {
        // The delta knows no replay flags, and a user without movies gets them cleared.
        let has_replay = cluster == XtreamCluster::Live && target.vod_catchup_channels().is_some();
        if category_id.unwrap_or_default() == 0 && !has_replay && !has_recordings {
            if let Some(response) = xtream_delta_response(app_state, &target, &user, cluster, &tags).await {
                return response;
            }
        }
    }
    let memory_unfenced =
        target.use_memory_cache && matches!(stream_cluster, Some(XtreamCluster::Video | XtreamCluster::Series));
    let stream_etag = match stream_cluster {
        _ if replay_listing || memory_unfenced || recordings_listed => None,
        Some(cluster) => {
            let observe_publication = cluster == XtreamCluster::Live && target.use_memory_cache;
            let publication = if observe_publication {
                tuliprox_repository::observe_guide_publication(&app_state.app_config, &target).await.ok()
            } else {
                None
            };
            if observe_publication && publication.is_none() {
                None
            } else {
                let etag = match xtream_get_storage_path(&app_state.app_config.config.load(), &target.name) {
                    Some(storage) => {
                        let database = xtream_get_file_path(&storage, cluster);
                        let mut files = list_etag::database_files(&database).to_vec();
                        files.extend(list_etag::bouquet_files(
                            &app_state.app_config,
                            &user.username,
                            TargetType::Xtream,
                            cluster,
                        ));
                        let proxy = user.proxy.to_string();
                        let ctx = list_etag::ListFingerprint {
                            proxy: &proxy,
                            endpoint: "xtream-streams",
                            action,
                            target: &target.name,
                            username: &user.username,
                            password: &user.password,
                            category_id: category_id.filter(|id| *id > 0),
                            content_type: &api_req.content_type,
                            output: "",
                            sampled_extensions: if cluster == XtreamCluster::Video {
                                shared::utils::sampled_container_extensions_generation()
                            } else {
                                0
                            },
                        };
                        list_etag::fingerprint(request, &ctx, &files, &database).await
                    }
                    None => None,
                };
                // A publication that started during the fingerprint voids the tag.
                match (etag, publication.as_ref()) {
                    (Some(_), Some(version)) if !version.is_current() => None,
                    (tag, _) => tag,
                }
            }
        }
        None => None,
    };
    if let Some(etag) = stream_etag.as_deref().filter(|etag| request.is_unchanged(etag)) {
        return list_etag::not_modified_response(etag, Some("application/json"), None).into_response();
    }

    let result = match action {
        crate::model::XC_ACTION_GET_LIVE_STREAMS => skip_flag_optional!(
            skip_live,
            xtream_load_rewrite_playlist(
                XtreamCluster::Live,
                &app_state.app_config,
                &app_state.playlists,
                &target,
                category_id,
                &user
            )
            .await
        ),
        crate::model::XC_ACTION_GET_VOD_STREAMS => skip_flag_optional!(
            skip_vod,
            xtream_load_rewrite_playlist(
                XtreamCluster::Video,
                &app_state.app_config,
                &app_state.playlists,
                &target,
                category_id,
                &user
            )
            .await
        ),
        crate::model::XC_ACTION_GET_SERIES => skip_flag_optional!(
            skip_series,
            xtream_load_rewrite_playlist(
                XtreamCluster::Series,
                &app_state.app_config,
                &app_state.playlists,
                &target,
                category_id,
                &user
            )
            .await
        ),
        _ => Some(Err(TuliproxError::ApiXtream(format!("Unknown api call: {action} for target: {}", target.name)))),
    };

    match result {
        Some(result_iter) => match result_iter {
            Ok(xtream_iter) => {
                if let Some(documents) = recording_vod_documents {
                    xtream_json_entries_response(xtream_create_content_stream(AppendRecordingVod::new(
                        xtream_iter,
                        documents,
                    )))
                } else {
                    let mut response = xtream_json_entries_response(xtream_create_content_stream(xtream_iter));
                    if let Some(current) = stream_etag.as_deref() {
                        list_etag::insert_list_headers(response.headers_mut(), current);
                    }
                    response
                }
            }
            Err(err) => {
                error!("Failed response for xtream target: {} action: {} error: {}", target.name, action, err);
                account_info_response(&user, &target, app_state).await
            }
        },
        None => match recording_vod_documents {
            // The playlist part honours `SkipVod`; the recording part does not, so a
            // skipped playlist still answers with the recordings alone.
            Some(documents) => {
                let empty_base = stream::empty::<Result<(String, bool), TuliproxError>>();
                xtream_json_entries_response(xtream_create_content_stream(AppendRecordingVod::new(
                    empty_base, documents,
                )))
            }
            // Some players fail on NoContent, so we return an empty array
            None => api_utils::empty_json_list_response().into_response(),
        },
    }
}

/// The answer to a client that keeps the list and asks for its changes, `None` when this list has no delta.
async fn xtream_delta_response(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    cluster: XtreamCluster,
    tags: &str,
) -> Option<axum::response::Response> {
    let answer = tuliprox_repository::xtream_list_delta(cluster, &app_state.app_config, target, user, Some(tags));
    Some(match answer.await? {
        ListDelta::Unchanged { etag } => list_etag::not_modified_response(&etag, Some("application/json"), None),
        ListDelta::Changes { etag, base, body } => {
            let body = coalesce_byte_stream(body.map(|part| part.map(Bytes::from).map_err(|error| error.to_string())));
            list_etag::delta_response(&etag, &base, axum::body::Body::from_stream(body))
        }
        ListDelta::Full { etag, entries } => {
            let mut response = xtream_json_entries_response(xtream_create_content_stream(entries));
            list_etag::insert_list_headers(response.headers_mut(), &etag);
            response
        }
    })
}

/// The `get_streams` response for a stream of JSON array entries.
fn xtream_json_entries_response<S>(content_stream: S) -> axum::response::Response
where
    S: Stream<Item = Result<Bytes, String>> + Send + 'static,
{
    try_unwrap_body!(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
        .body(axum::body::Body::from_stream(content_stream)))
}

fn xtream_create_content_stream<S>(xtream_iter: S) -> impl Stream<Item = Result<Bytes, String>>
where
    S: Stream<Item = Result<(String, bool), TuliproxError>> + Send + Unpin + 'static,
{
    let mapped = xtream_iter.map(move |entry| {
        entry.map_err(|error| error.to_string()).map(|(mut line, has_next)| {
            if has_next {
                line.push(',');
            }
            Bytes::from(line)
        })
    });
    coalesce_byte_stream(
        stream::once(async { Ok::<Bytes, String>(Bytes::from("[")) })
            .chain(mapped)
            .chain(stream::once(async { Ok::<Bytes, String>(Bytes::from("]")) })),
    )
}

async fn xtream_player_api_get(
    method: axum::http::Method,
    fingerprint: Fingerprint,
    mut headers: HeaderMap,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
) -> impl IntoResponse + Send {
    if method != axum::http::Method::GET {
        headers.remove(list_etag::HEADER_ACCEPT_DELTA);
    }
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&headers));
    xtream_player_api_inner(&fingerprint, api_req, &app_state, &request).await
}

async fn xtream_player_api_post(
    fingerprint: Fingerprint,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    UserApiRequestQueryOrBody(api_req): UserApiRequestQueryOrBody,
) -> impl IntoResponse + Send {
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, None);
    xtream_player_api_inner(&fingerprint, api_req, &app_state, &request).await
}

macro_rules! register_xtream_api {
    ($router:expr, [$($path:expr),*]) => {{
        $router
       $(
          .route($path, axum::routing::get(xtream_player_api_get).post(xtream_player_api_post))
            // $router.service(web::resource($path).route(web::get().to(xtream_player_api_get)).route(web::post().to(xtream_player_api_post)))
        )*
    }};
}

macro_rules! register_xtream_api_stream {
     ($router:expr, [$(($path:expr, $fn_name:ident)),*]) => {{
         $router
       $(
          .route(format!("{}/{{username}}/{{password}}/{{stream_id}}", $path).as_str(), axum::routing::get($fn_name))
            // $cfg.service(web::resource(format!("{}/{{username}}/{{password}}/{{stream_id}}", $path)).route(web::get().to($fn_name)));
        )*
    }};
}

macro_rules! register_xtream_api_resource {
     ($router:expr, [$(($path:expr, $fn_name:ident)),*]) => {{
         $router
       $(
           .route(format!("/resource/{}/{{username}}/{{password}}/{{stream_id}}/{{resource}}", $path).as_str(), axum::routing::get($fn_name))
            // $cfg.service(web::resource(format!("/resource/{}/{{username}}/{{password}}/{{stream_id}}/{{resource}}", $path)).route(web::get().to($fn_name)));
        )*
    }};
}

macro_rules! register_xtream_api_timeshift {
     ($router:expr, [$($path:expr),*]) => {{
         $router
       $(
          .route($path, axum::routing::get(xtream_player_api_timeshift_query_stream).post(xtream_player_api_timeshift_query_stream))
            //$cfg.service(web::resource($path).route(web::get().to(xtream_player_api_timeshift_stream)).route(web::post().to(xtream_player_api_timeshift_stream)));
        )*
    }};
}

async fn xtream_player_token_stream(
    fingerprint: Fingerprint,
    method: axum::http::Method,
    axum::extract::Path((token, target_id, cluster, stream_id)): axum::extract::Path<(String, u16, String, String)>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    req_headers: HeaderMap,
) -> impl IntoResponse + Send {
    let ctxt = try_result_bad_request!(ApiStreamContext::from_str(cluster.as_str()));
    xtream_player_api_stream_with_token(
        &fingerprint,
        &req_headers,
        &app_state,
        target_id,
        ApiStreamRequest::from_access_token(ctxt, &token, &stream_id, ""),
        method == axum::http::Method::HEAD,
    )
    .await
    .into_response()
}

pub fn xtream_api_register() -> axum::Router<Arc<AppState>> {
    let router = axum::Router::new();
    let mut router = register_xtream_api!(router, ["/player_api.php", "/panel_api.php", "/xtream"]);
    router = router
        .route("/token/{token}/{target_id}/{cluster}/{stream_id}", axum::routing::get(xtream_player_token_stream));
    router = register_xtream_api_stream!(
        router,
        [
            ("", xtream_player_api_live_stream_alt),
            ("/live", xtream_player_api_live_stream),
            ("/movie", xtream_player_api_movie_stream),
            ("/series", xtream_player_api_series_stream)
        ]
    );
    router = router.route(
        "/timeshift/{username}/{password}/{duration}/{start}/{stream_id}",
        axum::routing::get(xtream_player_api_timeshift_stream),
    );
    router = register_xtream_api_timeshift!(router, ["/timeshift.php", "/streaming/timeshift.php"]);
    register_xtream_api_resource!(
        router,
        [
            ("live", xtream_player_api_live_resource),
            ("movie", xtream_player_api_movie_resource),
            ("series", xtream_player_api_series_resource)
        ]
    )
}

#[cfg(test)]
mod tests;
