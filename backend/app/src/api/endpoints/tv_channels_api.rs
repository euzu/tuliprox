use super::extract_accept_header::ExtractAcceptHeader;
use crate::{
    api::{
        api_utils::{
            get_hls_session_ttl_secs, json_or_bin_response, mark_response_as_uncompressed, playlist_response,
            serve_segment_handle, stream_json_or_bin_response_stream, tv_ts_body_stream_until, unavailable_response,
            watch_failure_response,
        },
        auth_middleware::permission_layer,
        endpoints::mcp_api::encode_path_segment,
        model::{AppState, TV_PLAYLIST_WAIT},
    },
    auth::{access_token_expires_at_unix, create_bound_access_token, scope, verify_bound_access_token},
    model::ConfigInput,
};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, on, post, MethodFilter},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use shared::{
    foundation::get_filter,
    model::{
        permission::Permission, InputType, TvChannelPreviewUrlsDto, TvFilterPreviewRequestDto,
        TvFilterPreviewResponseDto,
    },
    utils::{concat_path_leading_slash, Internable},
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tuliprox_processing::processor::library::{load_tv_catalog, tv_filtered_collection_with_templates};

const DEFAULT_GUIDE_LIMIT: usize = 50;
const MAX_GUIDE_LIMIT: usize = 200;
const DEFAULT_GUIDE_HOURS: u64 = 24;
const MAX_GUIDE_HOURS: u64 = 48;
const DEFAULT_FILTER_SAMPLE_LIMIT: usize = 5;
const MAX_FILTER_SAMPLE_LIMIT: usize = 20;
const ADMIN_TV_PREVIEW_SUBJECT: &str = "admin-tv-preview";
const ADMIN_TV_PREVIEW_TTL_SECS: u16 = 3600;

static ADMIN_TS_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Deserialize)]
pub struct TvGuideQuery {
    pub offset: Option<usize>,
    pub limit: Option<usize>,
    pub hours: Option<u64>,
    pub anchor: Option<u64>,
    pub since: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TvPreviewTokenQuery {
    pub token: Option<String>,
}

fn api_base_path(app_state: &AppState) -> String {
    let config = app_state.app_config.config.load();
    let web_ui_path = config.web_ui.as_ref().and_then(|w| w.path.as_deref()).unwrap_or("");
    concat_path_leading_slash(web_ui_path, "api/v1")
}

fn preview_session_token(token: &str) -> String {
    let digest = blake3::hash(token.as_bytes()).to_hex();
    format!("admin-tv:{}", &digest[..24])
}

/// Returns the trimmed preview token when it verifies. Callers
/// hash and embed the returned value, never the raw query token,
/// so a token padded with whitespace resolves to one session.
fn verify_preview_token<'a>(app_state: &AppState, channel_id: &str, token: Option<&'a str>) -> Option<&'a str> {
    let token = token.map(str::trim).filter(|token| !token.is_empty())?;
    verify_bound_access_token(
        token,
        &app_state.app_config.access_token_secret,
        scope::ADMIN_TV_PREVIEW,
        ADMIN_TV_PREVIEW_SUBJECT,
        channel_id,
    )
    .then_some(token)
}

fn with_private_cache(mut response: Response<Body>, value: &'static str) -> Response<Body> {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    response
}

/// `GET /api/v1/tv-channels/status`: streams live status for every configured TV channel.
async fn get_tv_channels_status(
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
    State(app_state): State<Arc<AppState>>,
) -> Response {
    let statuses = app_state.tv.channel_statuses(&app_state).await;
    let mut response = stream_json_or_bin_response_stream(accept.as_deref(), tokio_stream::iter(statuses));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// `GET /api/v1/tv-channels/{channel_id}/guide`: paged playout timeline for one channel.
async fn get_tv_channel_guide(
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
    State(app_state): State<Arc<AppState>>,
    Path(channel_id): Path<String>,
    Query(query): Query<TvGuideQuery>,
) -> Response {
    let limit = match query.limit {
        Some(0) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_limit" }))).into_response(),
        Some(value) => value.min(MAX_GUIDE_LIMIT),
        None => DEFAULT_GUIDE_LIMIT,
    };
    let hours = match query.hours {
        Some(0) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_hours" }))).into_response(),
        Some(value) => value.min(MAX_GUIDE_HOURS),
        None => DEFAULT_GUIDE_HOURS,
    };
    let offset = query.offset.unwrap_or(0);
    let Some(page) =
        app_state.tv.channel_guide(&app_state, &channel_id, hours, offset, limit, query.anchor, query.since).await
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = json_or_bin_response(accept.as_deref(), &page).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// `POST /api/v1/tv-channels/{channel_id}/restart`: rebuilds playout and restarts pipeline.
async fn post_tv_channel_restart(State(app_state): State<Arc<AppState>>, Path(channel_id): Path<String>) -> Response {
    match app_state.tv.restart_channel(&app_state, &channel_id).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(crate::api::model::TvWatchError::UnknownChannel) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => unavailable_response(err.retry_after_secs()),
    }
}

/// `GET /api/v1/tv-channels/{channel_id}/preview-url`: returns signed HLS and MPEG-TS preview URLs.
async fn get_tv_channel_preview_url(
    State(app_state): State<Arc<AppState>>,
    Path(channel_id): Path<String>,
) -> Response {
    if app_state.tv.channel(&channel_id).await.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let token = create_bound_access_token(
        &app_state.app_config.access_token_secret,
        ADMIN_TV_PREVIEW_TTL_SECS,
        scope::ADMIN_TV_PREVIEW,
        ADMIN_TV_PREVIEW_SUBJECT,
        &channel_id,
    );
    let base = api_base_path(&app_state);
    let encoded_id = encode_path_segment(&channel_id);
    let dto = TvChannelPreviewUrlsDto {
        hls_url: format!("{base}/tv-channels/preview/{encoded_id}/stream.m3u8?token={token}"),
        ts_url: format!("{base}/tv-channels/preview/{encoded_id}/stream.ts?token={token}"),
    };
    let mut response = Json(dto).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// `POST /api/v1/tv-channels/filter/preview`: validates a library filter and counts matches.
async fn post_tv_filter_preview(
    State(app_state): State<Arc<AppState>>,
    Json(req): Json<TvFilterPreviewRequestDto>,
) -> Response {
    let mut response = tv_filter_preview_response(&app_state, req).await;
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

async fn tv_filter_preview_response(app_state: &Arc<AppState>, req: TvFilterPreviewRequestDto) -> Response {
    let normalized_filter = req.filter.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_string);
    let templates = app_state.app_config.sources.load().templates.clone();
    if let Some(filter_text) = normalized_filter.as_deref() {
        if let Err(err) = get_filter(filter_text, templates.as_deref()) {
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": err.to_string() }))).into_response();
        }
    }
    let library_enabled = app_state.app_config.config.load().library.as_ref().is_some_and(|library| library.enabled);
    if !library_enabled {
        return Json(TvFilterPreviewResponseDto {
            library_enabled: false,
            total: 0,
            matched: 0,
            sample_titles: Vec::new(),
        })
        .into_response();
    }
    let probe_input = ConfigInput {
        name: "tv_preview".intern(),
        input_type: InputType::TvChannel,
        directories: req.directories.into_iter().map(Arc::from).collect(),
        ..ConfigInput::default()
    };
    let entries = match load_tv_catalog(&app_state.app_config, &probe_input).await {
        Ok(entries) => entries,
        Err(err) => return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": err }))).into_response(),
    };
    let sample_limit = req.limit.unwrap_or(DEFAULT_FILTER_SAMPLE_LIMIT).min(MAX_FILTER_SAMPLE_LIMIT);
    let matched_candidates =
        match tv_filtered_collection_with_templates(&entries, normalized_filter.as_deref(), templates.as_deref()) {
            Ok(candidates) => candidates,
            Err(err) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": err }))).into_response(),
        };
    let sample_titles = matched_candidates.iter().take(sample_limit).map(|entry| entry.epg.title.clone()).collect();
    Json(TvFilterPreviewResponseDto {
        library_enabled: true,
        total: entries.len(),
        matched: matched_candidates.len(),
        sample_titles,
    })
    .into_response()
}

/// Token-authenticated HLS media playlist for admin channel preview.
async fn preview_stream_playlist(
    State(app_state): State<Arc<AppState>>,
    Path(channel_id): Path<String>,
    Query(query): Query<TvPreviewTokenQuery>,
    method: Method,
) -> Response {
    let Some(token) = verify_preview_token(&app_state, &channel_id, query.token.as_deref()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if app_state.tv.channel(&channel_id).await.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method == Method::HEAD {
        return with_private_cache(
            ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], Body::empty()).into_response(),
            "private, no-store",
        );
    }
    let session_token = preview_session_token(token);
    let base = api_base_path(&app_state);
    let encoded_id = encode_path_segment(&channel_id);
    let segment_base = format!("{base}/tv-channels/preview/{encoded_id}/seg");
    let viewer_ttl = Duration::from_secs(get_hls_session_ttl_secs(&app_state));
    match app_state
        .tv
        .watch_admin_preview(
            &app_state,
            &channel_id,
            &session_token,
            viewer_ttl,
            TV_PLAYLIST_WAIT,
            &segment_base,
            token,
        )
        .await
    {
        Ok(text) => with_private_cache(playlist_response(text), "private, no-cache"),
        Err(err) => watch_failure_response(&err),
    }
}

/// Token-authenticated HLS segment for admin channel preview.
async fn preview_stream_segment(
    State(app_state): State<Arc<AppState>>,
    Path((channel_id, segment_name)): Path<(String, String)>,
    Query(query): Query<TvPreviewTokenQuery>,
    method: Method,
) -> Response {
    let Some(token) = verify_preview_token(&app_state, &channel_id, query.token.as_deref()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(channel) = app_state.tv.channel(&channel_id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(origin) = channel.current_origin().await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(file) = origin.bound_segment_handle(&segment_name).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if method == Method::HEAD {
        return with_private_cache(
            ([(header::CONTENT_TYPE, "video/mp2t")], Body::empty()).into_response(),
            "private, no-store",
        );
    }
    channel.touch_viewer(&preview_session_token(token)).await;
    with_private_cache(serve_segment_handle(file), "private, no-store")
}

/// Token-authenticated MPEG-TS stream for admin channel preview.
async fn preview_stream_ts(
    State(app_state): State<Arc<AppState>>,
    Path(channel_id): Path<String>,
    Query(query): Query<TvPreviewTokenQuery>,
    method: Method,
) -> Response {
    let Some(token) = verify_preview_token(&app_state, &channel_id, query.token.as_deref()) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if app_state.tv.channel(&channel_id).await.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method == Method::HEAD {
        return with_private_cache(
            ([(header::CONTENT_TYPE, "video/mp2t")], Body::empty()).into_response(),
            "private, no-store",
        );
    }
    let session_token = format!("admin-tv-ts:{}", ADMIN_TS_COUNTER.fetch_add(1, Ordering::Relaxed));
    let viewer_ttl = Duration::from_secs(get_hls_session_ttl_secs(&app_state));
    let listener = match app_state.tv.watch_ts(&app_state, &channel_id, &session_token, viewer_ttl).await {
        Ok(listener) => listener,
        Err(err) => return watch_failure_response(&err),
    };
    // The grant bounds this established connection too: delivery
    // stops at the token expiry instead of only refusing new
    // requests after it.
    let deadline = access_token_expires_at_unix(token)
        .and_then(|expires_at| u64::try_from(expires_at.saturating_sub(chrono::Utc::now().timestamp())).ok())
        .map(|remaining| tokio::time::Instant::now() + Duration::from_secs(remaining));
    let stream = tv_ts_body_stream_until(listener, deadline);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    mark_response_as_uncompressed(&mut response);
    response
}

/// Token-authenticated preview routes (not behind JWT layers).
pub fn tv_channel_preview_media_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        .route(
            "/tv-channels/preview/{channel_id}/stream.m3u8",
            on(MethodFilter::GET.or(MethodFilter::HEAD), preview_stream_playlist),
        )
        .route(
            "/tv-channels/preview/{channel_id}/seg/{segment_name}",
            on(MethodFilter::GET.or(MethodFilter::HEAD), preview_stream_segment),
        )
        .route(
            "/tv-channels/preview/{channel_id}/stream.ts",
            on(MethodFilter::GET.or(MethodFilter::HEAD), preview_stream_ts),
        )
}

fn tv_channels_read_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/tv-channels/status", get(get_tv_channels_status))
        .route("/tv-channels/{channel_id}/guide", get(get_tv_channel_guide))
        .route("/tv-channels/{channel_id}/preview-url", get(get_tv_channel_preview_url))
}

fn tv_channels_write_routes() -> Router<Arc<AppState>> {
    Router::new().route("/tv-channels/{channel_id}/restart", post(post_tv_channel_restart))
}

fn tv_channels_source_read_routes() -> Router<Arc<AppState>> {
    Router::new().route("/tv-channels/filter/preview", post(post_tv_filter_preview))
}

/// Registers admin TV channel routes without auth layers.
pub fn tv_channels_api_register_unprotected(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router.merge(tv_channels_read_routes()).merge(tv_channels_write_routes()).merge(tv_channels_source_read_routes())
}

/// Registers admin TV channel routes with RBAC permission layers.
pub fn tv_channels_api_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .merge(tv_channels_read_routes().layer(permission_layer!(app_state, Permission::SystemRead)))
        .merge(tv_channels_write_routes().layer(permission_layer!(app_state, Permission::SystemWrite)))
        .merge(tv_channels_source_read_routes().layer(permission_layer!(app_state, Permission::SourceRead)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{
            endpoints::v1_api::v1_api_register,
            model::{create_test_app_state, FakeTvInstances, TvChannel},
        },
        auth::create_jwt_web_user,
        model::{Config, ConfigInput, TvChannel as TvChannelConfig, TvMode, TvScheduleItem, TvStart},
    };
    use axum::{
        body::Body,
        http::{header, Request},
    };
    use shared::{
        model::{
            PermissionSet, TvChannelGuidePageDto, TvChannelRuntimeState, TvChannelStatusDto,
            TvFilterPreviewResponseDto, TvIdle, TvOrder, WebAuthConfigDto, WebUiConfigDto,
        },
        utils::{bin_deserialize, CONTENT_TYPE_CBOR},
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;
    use tuliprox_core::model::{LibraryConfig, SourcesConfig};
    use tuliprox_library::library::{
        resolve_metadata_storage_path, MediaMetadata, MetadataCacheEntry, MetadataStorage, MovieMetadata,
        TechnicalMetadata,
    };

    fn auth_config(storage_dir: &std::path::Path) -> Config {
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "test-secret".to_string(),
                ..WebAuthConfigDto::default()
            }),
            ..WebUiConfigDto::default()
        };
        Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            backup_dir: Some(storage_dir.join("backup").to_string_lossy().into_owned()),
            web_ui: Some((&web_ui).into()),
            library: Some(LibraryConfig::from(&shared::model::LibraryConfigDto {
                enabled: true,
                scan_directories: vec![shared::model::LibraryScanDirectoryDto {
                    enabled: true,
                    path: storage_dir.to_string_lossy().into_owned(),
                    name: "media".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Config::default()
        }
    }

    fn bearer_token(config: &Config, username: &str, perms: PermissionSet) -> String {
        let auth = config.web_ui.as_ref().and_then(|w| w.auth.as_ref()).expect("auth config");
        create_jwt_web_user(auth, username, perms, 0, shared::model::UserId::web(username)).expect("jwt")
    }

    fn router_for(app_state: &Arc<AppState>, auth_enabled: bool) -> Router {
        // Mount the TV handlers directly: the production mount in
        // `v1_api_register` stays gated off while the handlers keep
        // their direct tests.
        let tv_router = if auth_enabled {
            tv_channels_api_register_with_permissions(app_state)
        } else {
            tv_channels_api_register_unprotected(Router::new())
        };
        Router::new()
            .nest("/api/v1", tv_router.merge(tv_channel_preview_media_register(Router::new())))
            .with_state(Arc::clone(app_state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
    }

    fn production_router_for(app_state: &Arc<AppState>, auth_enabled: bool) -> Router {
        v1_api_register(auth_enabled, app_state, "")
            .with_state(Arc::clone(app_state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
    }

    fn sample_channel(name: &str, number: Option<u32>) -> TvChannelConfig {
        TvChannelConfig {
            name: Arc::from(name),
            number,
            schedule: vec![TvScheduleItem {
                filter: None,
                order: TvOrder::Chronological,
                mode: TvMode::Flood,
                start: TvStart::Dynamic,
                ..Default::default()
            }],
            idle: TvIdle::OnDemand,
            ..TvChannelConfig::default()
        }
    }

    async fn setup_tv_state(temp: &std::path::Path) -> (Arc<AppState>, Arc<FakeTvInstances>, Arc<TvChannel>) {
        let config = auth_config(temp);
        let app_state = create_test_app_state(config);
        let sources = Arc::new(SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("tv"),
                input_type: InputType::TvChannel,
                enabled: true,
                channels: Some(crate::model::TvInputConfig { channels: vec![sample_channel("Prime", Some(101))] }),
                ..ConfigInput::default()
            })],
            ..SourcesConfig::default()
        });
        app_state.app_config.sources.store(sources);
        app_state.tv.sync(&app_state).await;

        let storage_root = resolve_metadata_storage_path(
            app_state.app_config.config.load().metadata_update.as_ref(),
            &app_state.app_config.config.load().storage_dir,
        );
        let storage = MetadataStorage::new(storage_root);
        storage.initialize().await.unwrap();
        let drama = temp.join("drama.mkv");
        let comedy = temp.join("comedy.mkv");
        tokio::fs::write(&drama, b"drama").await.unwrap();
        tokio::fs::write(&comedy, b"comedy").await.unwrap();
        for (uuid, path, title, genre) in
            [("uuid-drama", &drama, "The Drama", "Drama"), ("uuid-comedy", &comedy, "The Comedy", "Comedy")]
        {
            storage
                .store(&MetadataCacheEntry::new(
                    path.to_string_lossy().into_owned(),
                    10,
                    0,
                    MediaMetadata::Movie(MovieMetadata {
                        title: title.to_string(),
                        genres: Some(vec![genre.to_string()]),
                        runtime: Some(90),
                        technical: Some(TechnicalMetadata { duration_secs: Some(3600), ..Default::default() }),
                        ..Default::default()
                    }),
                ))
                .await
                .unwrap();
            let _ = uuid;
        }

        let instances = FakeTvInstances::new(temp.join("fake-origin"), 2);
        let channel = app_state.tv.channel("tv::Prime").await.expect("channel registered");
        channel.install_builder_for_test(instances.builder()).await;
        (app_state, instances, channel)
    }

    #[tokio::test]
    async fn status_and_guide_are_permission_gated_and_return_cbor_and_paged_items() {
        let temp = tempfile::tempdir().unwrap();
        let (app_state, instances, _channel) = setup_tv_state(temp.path()).await;
        let config = app_state.app_config.config.load();
        let no_perms = bearer_token(&config, "viewer", PermissionSet::new());
        let sys_read = bearer_token(&config, "reader", Permission::SystemRead.into());

        // Missing permission is rejected.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv-channels/status")
                    .header(header::AUTHORIZATION, format!("Bearer {no_perms}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // CBOR status works with SystemRead.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv-channels/status")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_read}"))
                    .header(header::ACCEPT, CONTENT_TYPE_CBOR)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let statuses: Vec<TvChannelStatusDto> = bin_deserialize(&bytes).unwrap();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].name, "Prime");
        assert_eq!(statuses[0].number, Some(101));
        assert_eq!(statuses[0].state, TvChannelRuntimeState::Idle);
        assert_eq!(statuses[0].viewers, 0);
        assert!(statuses[0].now_playing.is_some());
        assert_eq!(instances.count(), 0, "status poll must not start encoder");

        // Paged guide returns exact window items.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv-channels/tv%3A%3APrime/guide?offset=0&limit=2&hours=12")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_read}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let guide: TvChannelGuidePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(guide.channel_id, "tv::Prime");
        assert_eq!(guide.channel_name, "Prime");
        assert_eq!(guide.window_hours, 12);
        assert_eq!(guide.limit, 2);
        assert_eq!(guide.items.len(), 2);
        assert!(guide.items[0].is_current);
        assert!(guide.total >= 2);
    }

    #[tokio::test]
    async fn filter_preview_validates_dsl_and_counts_exact_matches() {
        let temp = tempfile::tempdir().unwrap();
        let (app_state, _instances, _channel) = setup_tv_state(temp.path()).await;
        let config = app_state.app_config.config.load();
        let sys_read = bearer_token(&config, "reader", Permission::SystemRead.into());
        let src_read = bearer_token(&config, "editor", Permission::SourceRead.into());

        // Wrong permission is rejected.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-channels/filter/preview")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_read}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"filter":"Genre = \"Drama\""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        // Invalid DSL answers 422.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-channels/filter/preview")
                    .header(header::AUTHORIZATION, format!("Bearer {src_read}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"filter":"Genre == "}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("private, no-store"));

        // Valid filter answers exact match count.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-channels/filter/preview")
                    .header(header::AUTHORIZATION, format!("Bearer {src_read}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"filter":"Genre = \"Drama\""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("private, no-store"));
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let preview: TvFilterPreviewResponseDto = serde_json::from_slice(&bytes).unwrap();
        assert!(preview.library_enabled);
        assert_eq!(preview.total, 2);
        assert_eq!(preview.matched, 1);
        assert_eq!(preview.sample_titles, vec!["The Drama".to_string()]);
    }

    #[tokio::test]
    async fn filter_preview_reports_unavailable_when_catalog_cannot_be_read() {
        let temp = tempfile::tempdir().unwrap();
        let (app_state, _instances, _channel) = setup_tv_state(temp.path()).await;
        let storage_root = resolve_metadata_storage_path(
            app_state.app_config.config.load().metadata_update.as_ref(),
            &app_state.app_config.config.load().storage_dir,
        );
        tokio::fs::remove_dir_all(storage_root.join("library")).await.unwrap();

        let res = tv_filter_preview_response(
            &app_state,
            TvFilterPreviewRequestDto { filter: None, directories: vec![], limit: None },
        )
        .await;
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body.get("error").and_then(|value| value.as_str()).is_some_and(|error| error.contains("Library catalog")),
            "{body}"
        );
    }

    #[tokio::test]
    async fn preview_head_does_not_start_encoder_and_restart_requires_system_write() {
        let temp = tempfile::tempdir().unwrap();
        let (app_state, instances, channel) = setup_tv_state(temp.path()).await;
        let config = app_state.app_config.config.load();
        let sys_read = bearer_token(&config, "reader", Permission::SystemRead.into());
        let sys_write = bearer_token(&config, "writer", Permission::SystemWrite.into());

        // Restart requires SystemWrite.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-channels/tv%3A%3APrime/restart")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_read}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-channels/tv%3A%3APrime/restart")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_write}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Mint preview URLs.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv-channels/tv%3A%3APrime/preview-url")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_read}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let urls: TvChannelPreviewUrlsDto = serde_json::from_slice(&bytes).unwrap();
        assert!(urls.hls_url.contains("/tv-channels/preview/tv%3A%3APrime/stream.m3u8?token="));

        // HEAD on preview playlist answers 200 private without starting the encoder.
        let res = router_for(&app_state, true)
            .oneshot(Request::builder().method("HEAD").uri(&urls.hls_url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("private, no-store"));
        assert_eq!(instances.count(), 0, "HEAD must not start pipeline");

        // GET without token is unauthorized.
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv-channels/preview/tv%3A%3APrime/stream.m3u8")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        // GET with valid token starts pipeline and serves rewritten preview playlist.
        let res = router_for(&app_state, true)
            .oneshot(Request::builder().uri(&urls.hls_url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body =
            String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        let run_id = channel.current_origin().await.expect("origin after preview start").run_id().await;
        assert!(
            body.contains(&format!("/tv-channels/preview/tv%3A%3APrime/seg/r{run_id}-seg-000000.ts?token=")),
            "{body}"
        );
        assert_eq!(instances.count(), 1);
    }

    #[tokio::test]
    async fn preview_token_with_surrounding_whitespace_is_trimmed_everywhere() {
        let temp = tempfile::tempdir().unwrap();
        let (app_state, _instances, _channel) = setup_tv_state(temp.path()).await;
        let config = app_state.app_config.config.load();
        let sys_read = bearer_token(&config, "reader", Permission::SystemRead.into());
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/tv-channels/tv%3A%3APrime/preview-url")
                    .header(header::AUTHORIZATION, format!("Bearer {sys_read}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let urls: TvChannelPreviewUrlsDto = serde_json::from_slice(&bytes).unwrap();
        let base = urls.hls_url.split("?token=").next().expect("preview url carries a token").to_string();
        let token = urls.hls_url.split("?token=").nth(1).expect("preview token present").to_string();

        let res = router_for(&app_state, true)
            .oneshot(Request::builder().uri(format!("{base}?token=%20{token}%20")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body =
            String::from_utf8(axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert!(body.contains(&format!("?token={token}\n")), "segment URIs carry the trimmed token only: {body}");
    }

    #[tokio::test]
    async fn filter_preview_resolves_config_templates() {
        let temp = tempfile::tempdir().unwrap();
        let (app_state, _instances, _channel) = setup_tv_state(temp.path()).await;
        let mut templates = vec![shared::model::PatternTemplate {
            name: "DRAMA".to_string(),
            value: shared::model::TemplateValue::Single(r#"Genre = "Drama""#.to_string()),
            placeholder: String::new(),
        }];
        let prepared = shared::foundation::prepare_templates(&mut templates).expect("templates prepare");
        let mut sources = (**app_state.app_config.sources.load()).clone();
        sources.templates = Some(prepared);
        app_state.app_config.sources.store(Arc::new(sources));

        let config = app_state.app_config.config.load();
        let src_read = bearer_token(&config, "editor", Permission::SourceRead.into());
        let res = router_for(&app_state, true)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/tv-channels/filter/preview")
                    .header(header::AUTHORIZATION, format!("Bearer {src_read}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"filter":"!DRAMA!"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let preview: TvFilterPreviewResponseDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(preview.matched, 1);
        assert_eq!(preview.sample_titles, vec!["The Drama".to_string()]);
    }

    #[tokio::test]
    async fn production_router_returns_404_for_tv_routes_while_disabled() {
        const { assert!(!tuliprox_core::model::TV_CHANNELS_ENABLED) }
        let temp = tempfile::tempdir().unwrap();
        let (app_state, _instances, _channel) = setup_tv_state(temp.path()).await;
        for uri in [
            "/api/v1/tv-channels/status",
            "/api/v1/tv-channels/tv%3A%3APrime/guide",
            "/api/v1/tv-channels/preview/tv%3A%3APrime/stream.m3u8",
            "/api/v1/tv-channels/preview/tv%3A%3APrime/stream.ts",
        ] {
            let res = production_router_for(&app_state, true)
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }
}
