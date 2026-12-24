//! Playback of the web player: `POST /api/v1/me/player/sessions` picks a way the browser can play the title and
//! takes one of the places of the server, the page keeps it alive and gives it back.

use crate::{
    api::{
        api_utils::{failover_group::content_filter_item_for_resolved_target, kick_stream, terminate_session_token},
        auth_middleware::ApiUserContext,
        endpoints::{
            hls_api::user_allows_playlist_filter,
            m3u_api::m3u_api_stream,
            xtream_api::{xtream_player_api_stream, ApiStreamContext, ApiStreamRequest},
        },
        model::{AppState, PlayerSession, UserApiRequest, PLAYER_HEARTBEAT_SECS},
    },
    auth::Fingerprint,
    model::{ConfigInputFlags, ConfigTarget, ProxyUserCredentials},
};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use log::debug;
use shared::{
    defaults::HLS_EXT,
    model::{
        PlaylistItem, PlaylistItemType, ProxyType, StreamEndedReason, StreamProperties, TargetType, VirtualId,
        WebPlayerClientDto, WebPlayerErrorDto, WebPlayerModeDto, WebPlayerRefusalDto, WebPlayerSessionDto,
        WebPlayerStartDto, XtreamCluster,
    },
    utils::{concat_path_leading_slash, extract_extension_from_url},
};
use std::sync::Arc;
use tuliprox_repository::{load_target_playlist_item, target_stream_item::classify_virtual_id};

const PLAYER_STREAM_PATH: &str = "/api/v1/player/stream";
const RETRY_AFTER_SECS: HeaderValue = HeaderValue::from_static("30");

/// Registers the session routes below `/api/v1/me`.
pub(super) fn me_playback_api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/player/sessions", post(start_session))
        .route("/player/sessions/{id}", delete(stop_session))
        .route("/player/sessions/{id}/heartbeat", post(keep_session))
}

/// The media route. A video element cannot send the sign-in token, so the random session id is the key.
pub fn player_stream_api_register(web_ui_path: &str) -> Router<Arc<AppState>> {
    Router::new()
        .route(&concat_path_leading_slash(web_ui_path, &format!("{PLAYER_STREAM_PATH}/{{id}}/{{file}}")), get(play))
}

fn refuse(refusal: WebPlayerRefusalDto) -> Response {
    let status = match refusal {
        WebPlayerRefusalDto::FeatureDisabled => StatusCode::FORBIDDEN,
        WebPlayerRefusalDto::NotFound => StatusCode::NOT_FOUND,
        WebPlayerRefusalDto::PlacesTaken => StatusCode::SERVICE_UNAVAILABLE,
        WebPlayerRefusalDto::UnsupportedContainer
        | WebPlayerRefusalDto::UnsupportedVideo
        | WebPlayerRefusalDto::UnsupportedAudio => StatusCode::UNPROCESSABLE_ENTITY,
    };
    let mut response = (status, Json(WebPlayerErrorDto { error: refusal })).into_response();
    if refusal == WebPlayerRefusalDto::PlacesTaken {
        response.headers_mut().insert(header::RETRY_AFTER, RETRY_AFTER_SECS);
    }
    response
}

/// What is known about a title without asking the provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TitleFacts {
    is_live: bool,
    /// The source can deliver HLS itself.
    has_hls: bool,
    container: Option<String>,
    video: Option<String>,
    audio: Option<String>,
}

fn codec_name(probed: Option<&Arc<str>>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(probed?).ok()?;
    value.get("codec_name")?.as_str().filter(|name| !name.is_empty()).map(str::to_ascii_lowercase)
}

fn probed_codecs(properties: Option<&StreamProperties>) -> (Option<String>, Option<String>) {
    let (video, audio) = match properties {
        Some(StreamProperties::Live(live)) => (live.video.as_ref(), live.audio.as_ref()),
        Some(StreamProperties::Video(video)) => {
            video.details.as_ref().map_or((None, None), |details| (details.video.as_ref(), details.audio.as_ref()))
        }
        Some(StreamProperties::Episode(episode)) => (episode.video.as_ref(), episode.audio.as_ref()),
        Some(StreamProperties::Series(_)) | None => (None, None),
    };
    (codec_name(video), codec_name(audio))
}

fn title_facts(app_state: &AppState, item: &PlaylistItem) -> TitleFacts {
    let header = &item.header;
    let from_url = extract_extension_from_url(&header.url).map(|ext| ext.trim_start_matches('.').to_ascii_lowercase());
    let is_live = header.item_type.is_live();
    let (video, audio) = probed_codecs(header.additional_properties.as_ref());
    let has_hls = header.item_type == PlaylistItemType::LiveHls
        || from_url.as_deref() == Some("m3u8")
        || (is_live
            && app_state.app_config.get_input_by_name(&header.input_name).is_some_and(|input| {
                crate::api::api_utils::tv_channel_id_for(&input, &header.url).is_some()
                    || (input.input_type.is_xtream() && !input.has_flag(ConfigInputFlags::DisableHlsStreaming))
            }));
    let container = header
        .additional_properties
        .as_ref()
        .and_then(StreamProperties::get_container_extension)
        .map(|ext| ext.trim_start_matches('.').to_ascii_lowercase())
        .or(from_url);
    TitleFacts { is_live, has_hls, container, video, audio }
}

fn supports(list: &[String], name: Option<&str>) -> bool {
    // An unknown codec is tried: the browser says itself when it cannot decode it.
    name.is_none_or(|name| list.iter().any(|entry| entry.eq_ignore_ascii_case(name)))
}

/// The container family a browser reports for a file extension.
fn container_family(extension: &str) -> &str {
    match extension {
        "m4v" | "mov" => "mp4",
        other => other,
    }
}

fn decide(facts: &TitleFacts, client: &WebPlayerClientDto) -> Result<WebPlayerModeDto, WebPlayerRefusalDto> {
    let mode = if facts.has_hls {
        if !client.hls {
            return Err(WebPlayerRefusalDto::UnsupportedContainer);
        }
        WebPlayerModeDto::Hls
    } else {
        let playable = !facts.is_live
            && facts.container.as_deref().is_some_and(|ext| supports(&client.containers, Some(container_family(ext))));
        if !playable {
            return Err(WebPlayerRefusalDto::UnsupportedContainer);
        }
        WebPlayerModeDto::Direct
    };
    if !supports(&client.video, facts.video.as_deref()) {
        return Err(WebPlayerRefusalDto::UnsupportedVideo);
    }
    if !supports(&client.audio, facts.audio.as_deref()) {
        return Err(WebPlayerRefusalDto::UnsupportedAudio);
    }
    Ok(mode)
}

/// The playlist entry behind `virtual_id` when the user may play it.
async fn visible_title(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    virtual_id: u32,
) -> Option<PlaylistItem> {
    let load = |vid: u32| async move {
        load_target_playlist_item(vid, &app_state.app_config, &app_state.playlists, target, None)
            .await
            .map(|item| item.to_playlist_item())
    };
    let item = load(virtual_id).await?;
    if matches!(item.header.item_type, PlaylistItemType::SeriesInfo | PlaylistItemType::LocalSeriesInfo)
        || !user.allows_item_type(item.header.item_type)
    {
        return None;
    }
    let resolved =
        classify_virtual_id(&app_state.app_config, &app_state.playlists, target, VirtualId::new(virtual_id)).await;
    let filter_item = content_filter_item_for_resolved_target(&resolved, &item, |group_vid| async move {
        load(group_vid).await.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
    })
    .await?;
    user_allows_playlist_filter(user, &filter_item).then_some(())?;
    Some(item)
}

fn max_streams(app_state: &AppState) -> usize {
    usize::from(
        app_state
            .app_config
            .config
            .load()
            .web_player
            .as_ref()
            .map_or_else(shared::model::default_web_player_max_streams, |web_player| web_player.max_streams),
    )
}

async fn start_session(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Json(request): Json<WebPlayerStartDto>,
) -> Response {
    let user = &api_user.user;
    if !user.player_features.web_player {
        return refuse(WebPlayerRefusalDto::FeatureDisabled);
    }
    let Some(item) = visible_title(&app_state, user, &api_user.target, request.virtual_id).await else {
        return refuse(WebPlayerRefusalDto::NotFound);
    };
    let facts = title_facts(&app_state, &item);
    let mode = match decide(&facts, &request.client) {
        Ok(mode) => mode,
        Err(refusal) => return refuse(refusal),
    };
    let extension = match mode {
        WebPlayerModeDto::Hls => HLS_EXT.trim_start_matches('.').to_string(),
        WebPlayerModeDto::Direct => facts.container.unwrap_or_default(),
    };
    let session = PlayerSession {
        username: user.username.clone(),
        target_id: api_user.target.id,
        virtual_id: request.virtual_id,
        item_type: item.header.item_type,
        extension,
    };
    let file = format!("{}.{}", session.virtual_id, session.extension);
    let replaces = request.replaces.as_deref();
    let Ok(session_id) = app_state.player_sessions.start(session, replaces, max_streams(&app_state)) else {
        return refuse(WebPlayerRefusalDto::PlacesTaken);
    };
    if let Some(previous) = replaces.filter(|id| app_state.player_sessions.get(id).is_none()) {
        close_streams(&app_state, &user.username, previous).await;
    }
    watch_session(&app_state, session_id.clone());

    let config = app_state.app_config.config.load();
    let web_ui_path = config.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_deref()).unwrap_or_default();
    let mut response = Json(WebPlayerSessionDto {
        url: concat_path_leading_slash(web_ui_path, &format!("{PLAYER_STREAM_PATH}/{session_id}/{file}")),
        session_id,
        mode,
        title: item.header.title.to_string(),
        is_live: facts.is_live,
        heartbeat_secs: PLAYER_HEARTBEAT_SECS,
    })
    .into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// Frees the place and the provider connection of a page that vanished without a stop.
fn watch_session(app_state: &Arc<AppState>, session_id: String) {
    let app_state = Arc::clone(app_state);
    tokio::spawn(async move {
        let sessions = Arc::clone(&app_state.player_sessions);
        if let Some(session) = sessions.wait_until_abandoned(session_id.clone()).await {
            debug!("Web player of {} stopped reporting, its stream ends", session.username);
            close_streams(&app_state, &session.username, &session_id).await;
        }
    });
}

/// Ends every stream and playback session opened under the session id, which is the identity of its connections.
async fn close_streams(app_state: &AppState, username: &str, session_id: &str) {
    let identity = format!("tp:{session_id}");
    for stream in app_state.active_users.user_streams(username).await {
        if stream.session_token.as_deref().is_some_and(|token| token.starts_with(&identity)) {
            kick_stream(app_state, &stream, 0, StreamEndedReason::Stopped).await;
        }
    }
    for token in app_state.active_users.session_tokens_with_prefix(username, &identity).await {
        terminate_session_token(app_state, username, &token).await;
    }
}

async fn keep_session(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
) -> StatusCode {
    if app_state.player_sessions.touch(&id, &api_user.user.username) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

async fn stop_session(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
) -> StatusCode {
    let username = &api_user.user.username;
    if app_state.player_sessions.stop(&id, username).is_some() {
        close_streams(&app_state, username, &id).await;
    }
    StatusCode::NO_CONTENT
}

/// The user and target of a session as they are configured now.
fn session_owner(
    app_state: &AppState,
    session: &PlayerSession,
) -> Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)> {
    let (user, target) = app_state.app_config.get_target_for_username(&session.username)?;
    if target.id != session.target_id || !user.player_features.web_player {
        return None;
    }
    // The browser cannot follow a redirect to the provider, whatever the playlist address of the user does.
    let mut player_user = ProxyUserCredentials::clone(&user);
    player_user.proxy = ProxyType::Reverse(None);
    player_user.proxy_by_network.clear();
    Some((Arc::new(player_user), target))
}

fn stream_context(item_type: PlaylistItemType) -> ApiStreamContext {
    match XtreamCluster::try_from(item_type) {
        Ok(XtreamCluster::Video) => ApiStreamContext::Movie,
        Ok(XtreamCluster::Series) => ApiStreamContext::Series,
        _ => ApiStreamContext::Live,
    }
}

async fn play(
    fingerprint: Fingerprint,
    method: Method,
    State(app_state): State<Arc<AppState>>,
    Path((id, _file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let Some(session) = app_state.player_sessions.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some((user, target)) = session_owner(&app_state, &session) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Ok(user) = app_state.check_network_access(&user, &fingerprint) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let fingerprint = fingerprint.with_tp_session_id(Some(Arc::from(id)));
    let is_head = method == Method::HEAD;
    let stream_id = format!("{}.{}", session.virtual_id, session.extension);
    let request = ApiStreamRequest::from(stream_context(session.item_type), "", "", &stream_id, "");
    let mut response = if target.has_output(TargetType::Xtream) {
        xtream_player_api_stream(
            &fingerprint,
            &headers,
            &app_state,
            &UserApiRequest::default(),
            request,
            Some((user, target)),
            is_head,
        )
        .await
        .into_response()
    } else {
        m3u_api_stream(user, target, &fingerprint, &headers, &app_state, request, None, is_head).await.into_response()
    };
    response.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> WebPlayerClientDto {
        let list = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        WebPlayerClientDto {
            hls: true,
            containers: list(&["mp4", "webm"]),
            video: list(&["h264"]),
            audio: list(&["aac"]),
        }
    }

    fn movie(container: &str, video: Option<&str>, audio: Option<&str>) -> TitleFacts {
        TitleFacts {
            container: Some(container.to_string()),
            video: video.map(str::to_string),
            audio: audio.map(str::to_string),
            ..TitleFacts::default()
        }
    }

    #[test]
    fn a_file_plays_directly_when_container_and_codecs_fit() {
        for container in ["mp4", "m4v", "mov", "webm"] {
            assert_eq!(decide(&movie(container, None, None), &client()), Ok(WebPlayerModeDto::Direct), "{container}");
        }
        assert_eq!(decide(&movie("mp4", Some("h264"), Some("aac")), &client()), Ok(WebPlayerModeDto::Direct));
        let refused = |facts| decide(&facts, &client()).expect_err("refused");
        assert_eq!(refused(movie("mkv", None, None)), WebPlayerRefusalDto::UnsupportedContainer);
        assert_eq!(refused(movie("mp4", Some("hevc"), None)), WebPlayerRefusalDto::UnsupportedVideo);
        assert_eq!(refused(movie("mp4", Some("h264"), Some("eac3"))), WebPlayerRefusalDto::UnsupportedAudio);
        assert_eq!(refused(TitleFacts::default()), WebPlayerRefusalDto::UnsupportedContainer);
    }

    #[test]
    fn a_channel_needs_hls_on_both_sides() {
        let channel = TitleFacts { is_live: true, has_hls: true, ..TitleFacts::default() };
        assert_eq!(decide(&channel, &client()), Ok(WebPlayerModeDto::Hls));
        let without = WebPlayerClientDto { hls: false, ..client() };
        assert_eq!(decide(&channel, &without), Err(WebPlayerRefusalDto::UnsupportedContainer));
        let transport_stream =
            TitleFacts { is_live: true, container: Some("mp4".to_string()), ..TitleFacts::default() };
        assert_eq!(decide(&transport_stream, &client()), Err(WebPlayerRefusalDto::UnsupportedContainer));
    }

    #[test]
    fn codec_names_come_from_the_stored_probe() {
        let probed: Arc<str> = Arc::from(r#"{"codec_name":"H264","width":1280}"#);
        assert_eq!(codec_name(Some(&probed)), Some("h264".to_string()));
        for unusable in ["", "[]", r#"{"codec_name":""}"#, "h264"] {
            assert_eq!(codec_name(Some(&Arc::from(unusable))), None, "{unusable}");
        }
        assert_eq!(codec_name(None), None);
    }
}
